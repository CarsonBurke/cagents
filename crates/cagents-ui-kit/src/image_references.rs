//! The `[Image N]` references in a text being written, each of which names an
//! image that goes with it.
//!
//! A reference is one piece of the text, not nine characters: the caret never
//! stops inside it, a selection that touches it takes all of it, and Backspace
//! or Delete beside it removes it whole. No edit can leave half of one, such
//! as `[Imag`, behind. Only the references of images the text goes with are
//! pieces; other bracketed text is the writer's own.
use crate::editor_history::{TextChange, bookmark::move_to, native};
use cosmic::iced::advanced::text::editor::Direction;
use cosmic::widget::text_editor::{self, Content, Cursor, Motion, Position};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

const IMAGE_PREFIX: &str = "[Image ";
const MAX_TOKEN: usize = "[Image 18446744073709551615]".len();

/// Finds canonical tokens in one pass, retaining their native byte spans.
pub fn numbered_spans(text: &str) -> impl Iterator<Item = (Range<usize>, u64)> + '_ {
    let bytes = text.as_bytes();
    text.match_indices(IMAGE_PREFIX)
        .filter_map(move |(start, _)| {
            let first_digit = start + IMAGE_PREFIX.len();
            let reach = bytes.len().min(start + MAX_TOKEN);
            let end = first_digit + bytes[first_digit..reach].iter().position(|&b| b == b']')?;
            let digits = &text[first_digit..end];
            // ImageReference::token writes an unsigned decimal without padding.
            if (digits.len() > 1 && digits.starts_with('0'))
                || !digits.bytes().all(|byte| byte.is_ascii_digit())
            {
                return None;
            }
            Some((start..end + 1, digits.parse().ok()?))
        })
}

pub fn tokens(text: &str) -> HashSet<u64> {
    numbered_spans(text).map(|(_, number)| number).collect()
}

/// References that can touch this byte column. Keep offsets relative to the
/// native line and inspect only enough text to contain a candidate.
pub fn nearby(line: &str, column: usize) -> impl Iterator<Item = (Range<usize>, u64)> + '_ {
    let start = line.ceil_char_boundary(column.saturating_sub(MAX_TOKEN));
    let end = line.floor_char_boundary(column.saturating_add(MAX_TOKEN).min(line.len()));
    numbered_spans(line.get(start..end).unwrap_or_default())
        .map(move |(span, number)| (start + span.start..start + span.end, number))
}

/// Counts duplicate references so that editing one occurrence does not
/// detach an image still named elsewhere, and keeps the order in which the
/// draft first names each, which the composer numbers its chips by. The
/// draft seeds these once; subsequent edits need only their changed bytes
/// and the two edges, and read the draft again only to reorder when they
/// add, remove or rearrange a reference.
#[derive(Default)]
pub struct ReferenceCounts(HashMap<u64, usize>, Vec<u64>);

impl ReferenceCounts {
    pub fn read(content: &Content) -> Self {
        let mut counts = Self::default();
        for index in 0..content.line_count() {
            content.with_line(index, |line| {
                for (_, number) in numbered_spans(&line.text) {
                    let count = counts.0.entry(number).or_default();
                    if *count == 0 {
                        counts.1.push(number);
                    }
                    *count += 1;
                }
            });
        }
        counts
    }

    /// The numbers the draft names, in the order it first names each.
    pub fn order(&self) -> &[u64] {
        &self.1
    }

    pub fn contains(&self, number: u64) -> bool {
        self.0.contains_key(&number)
    }

    /// How many times the draft names `number`.
    pub fn count(&self, number: u64) -> usize {
        self.0.get(&number).copied().unwrap_or(0)
    }

    /// Returns the previous presence of each number that appeared or
    /// disappeared. Both windows include the same unchanged edges, so
    /// occurrences wholly within those edges cancel.
    pub fn update(&mut self, content: &Content, change: &TextChange) -> HashMap<u64, bool> {
        let start = change.start;
        let end = change.inserted_end();
        let changed = content
            .with_line(start.line, |line| {
                let first = line
                    .text
                    .ceil_char_boundary(start.column.saturating_sub(MAX_TOKEN));
                let left = &line.text[first..start.column];
                content
                    .with_line(end.line, |line| {
                        let last = line
                            .text
                            .floor_char_boundary((end.column + MAX_TOKEN).min(line.text.len()));
                        let right = &line.text[end.column..last];
                        self.replace_window(left, change, right)
                    })
                    .expect("native edit's end line")
            })
            .expect("native edit's start line");
        match changed {
            Some(previous) => {
                self.1 = Self::read(content).1;
                previous
            }
            None => HashMap::new(),
        }
    }

    /// The previous presence of each number whose count changed, or `None`
    /// when the edit added, removed and reordered no reference.
    fn replace_window(
        &mut self,
        left: &str,
        change: &TextChange,
        right: &str,
    ) -> Option<HashMap<u64, bool>> {
        // An ordinary keystroke in prose or JSON usually cannot change an
        // image reference. Check for its opening bracket before allocating
        // either window.
        if ![left, &change.removed, &change.inserted, right]
            .into_iter()
            .any(|part| part.contains('['))
        {
            return None;
        }

        let mut counts: HashMap<u64, (usize, usize)> = HashMap::new();
        // Each window's references in order: an edit that only reorders
        // them, as a paste of the same references swapped over them does,
        // changes no count but still the order the chips count in.
        let mut sequences: [Vec<u64>; 2] = Default::default();
        let mut window = String::new();
        for (text, inserted) in [(&change.removed, false), (&change.inserted, true)] {
            window.clear();
            window.push_str(left);
            window.push_str(text);
            window.push_str(right);
            for (_, number) in numbered_spans(&window) {
                sequences[usize::from(inserted)].push(number);
                let (old, new) = counts.entry(number).or_default();
                if inserted {
                    *new += 1;
                } else {
                    *old += 1;
                }
            }
        }
        if sequences[0] == sequences[1] {
            return None;
        }
        counts.retain(|_, (old, new)| old != new);
        let previous = counts
            .into_iter()
            .filter_map(|(number, (old, new))| {
                let total = self.0.entry(number).or_default();
                let before = *total != 0;
                *total = total
                    .checked_sub(old)
                    .expect("old window is part of the draft")
                    + new;
                let after = *total != 0;
                if !after {
                    self.0.remove(&number);
                }
                (before != after).then_some((number, before))
            })
            .collect();
        Some(previous)
    }
}

/// Which side of a reference a caret that landed inside it goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Toward {
    Start,
    End,
    /// Whichever side is closer, as for a click or a move between lines.
    Nearer,
    /// Away from the selection's other end, so the selection takes the
    /// reference in; a caret with no selection goes to the nearer side.
    Outward,
}

impl Toward {
    /// The side a motion was heading for: across a reference, never back.
    pub fn of(motion: Motion) -> Self {
        match motion {
            Motion::Up | Motion::Down | Motion::PageUp | Motion::PageDown => Self::Nearer,
            _ => match motion.direction() {
                Direction::Left => Self::Start,
                Direction::Right => Self::End,
            },
        }
    }

    /// The side `action` leaves the caret on, `None` for one that moves no
    /// end of the selection.
    pub fn after(action: &text_editor::Action) -> Option<Self> {
        match action {
            text_editor::Action::Move(motion) | text_editor::Action::Select(motion) => {
                Some(Self::of(*motion))
            }
            text_editor::Action::Click(_) | text_editor::Action::Drag(_) => Some(Self::Nearer),
            text_editor::Action::SelectWord
            | text_editor::Action::SelectLine
            | text_editor::Action::SelectAll => Some(Self::Outward),
            // Scrolling and clearing a selection move no end.
            text_editor::Action::Scroll { .. }
            | text_editor::Action::ClearSelection
            | text_editor::Action::Edit(_) => None,
        }
    }
}

/// `column` of `line`, moved out of the reference it falls inside, if any.
fn outside(line: &str, live: &HashSet<u64>, column: usize, toward: Toward) -> usize {
    nearby(line, column)
        .find(|(span, number)| span.start < column && column < span.end && live.contains(number))
        .map(|(span, _)| span)
        .map_or(column, |span| match toward {
            Toward::Start => span.start,
            Toward::End => span.end,
            Toward::Nearer | Toward::Outward if column - span.start <= span.end - column => {
                span.start
            }
            Toward::Nearer | Toward::Outward => span.end,
        })
}

fn moved_out(
    content: &Content<cosmic::Renderer>,
    live: &HashSet<u64>,
    position: Position,
    toward: Toward,
) -> Position {
    Position {
        column: content
            .with_line(position.line, |line| {
                outside(&line.text, live, position.column, toward)
            })
            .unwrap_or(position.column),
        ..position
    }
}

/// The cursor the composer must take so that neither of its ends is inside
/// one of the references `live` names, or `None` when it already is.
///
/// The caret is the end the reader moves, and goes `toward` a side: a
/// selection shrinking back over a reference lets go of all of it, one
/// growing over it takes all of it. The anchor, which the reader isn't
/// moving, only ever grows the selection.
pub fn whole(
    content: &Content<cosmic::Renderer>,
    live: &HashSet<u64>,
    toward: Toward,
) -> Option<Cursor> {
    // A word or line selection's cursor reports where it was made, not the
    // words or lines it covers; its span is what the references must not cut.
    let span = content.selection_span();
    let Some(anchor) = span.selection else {
        let position = moved_out(content, live, span.position, toward);
        return (position != span.position).then_some(Cursor {
            position,
            selection: None,
        });
    };
    let caret = span.position;
    let forward = (anchor.line, anchor.column) <= (caret.line, caret.column);
    let (away, back) = if forward {
        (Toward::End, Toward::Start)
    } else {
        (Toward::Start, Toward::End)
    };
    let moved = Cursor {
        position: moved_out(
            content,
            live,
            caret,
            if toward == Toward::Outward {
                away
            } else {
                toward
            },
        ),
        selection: Some(moved_out(content, live, anchor, back)),
    };
    (moved != span).then_some(moved)
}

/// The selection `edit` must delete instead, when it is Backspace just after
/// a reference or Delete just before one: the whole reference, not its
/// bracket.
pub fn deleted_whole(
    content: &Content<cosmic::Renderer>,
    live: &HashSet<u64>,
    edit: &text_editor::Edit,
) -> Option<Cursor> {
    let backward = match edit {
        text_editor::Edit::Backspace => true,
        text_editor::Edit::Delete => false,
        _ => return None,
    };
    let cursor = content.selection_span();
    if cursor.selection.is_some() {
        return None;
    }
    let caret = cursor.position;
    let span = content.with_line(caret.line, |line| {
        nearby(&line.text, caret.column)
            .find(|(span, number)| {
                live.contains(number)
                    && if backward {
                        span.end == caret.column
                    } else {
                        span.start == caret.column
                    }
            })
            .map(|(span, _)| span)
    })??;
    let at = |column| Position { column, ..caret };
    Some(Cursor {
        position: at(span.end),
        selection: Some(at(span.start)),
    })
}

/// Moves the end of the cursor that is inside a reference `live` names out of
/// it, `toward` one of its sides; see [`whole`].
pub fn keep_whole(content: &mut Content<cosmic::Renderer>, live: &HashSet<u64>, toward: Toward) {
    if let Some(whole) = whole(content, live, toward) {
        move_to(content, whole);
    }
}

/// Does `action` in a text that keeps no history, whose references `live`
/// names, and returns what an edit changed.
pub fn perform(
    content: &mut Content<cosmic::Renderer>,
    live: &HashSet<u64>,
    action: text_editor::Action,
) -> Option<TextChange> {
    match action {
        text_editor::Action::Edit(edit) => {
            keep_whole(content, live, Toward::Outward);
            if let Some(reference) = deleted_whole(content, live, &edit) {
                move_to(content, reference);
            }
            native::edit(content, edit)
        }
        other => {
            let toward = Toward::after(&other);
            content.perform(other);
            if let Some(toward) = toward {
                keep_whole(content, live, toward);
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn reference_windows_preserve_counts_across_unicode_and_line_joins() {
        let number = u64::MAX;
        let token = format!("[Image {number}]");
        let prefix = "🦀".repeat(40_000);
        let draft = format!("{prefix}{token} [Image \r\n{number}] [Image 0001]");
        let mut content = Content::with_text(&draft);
        let mut indexed = ReferenceCounts::read(&content);
        assert_eq!(indexed.0, HashMap::from([(number, 1)]));

        let position = |line, column| Position { line, column };
        for (caret, edit, count) in [
            (position(1, 0), text_editor::Edit::Backspace, 2),
            (position(0, prefix.len()), text_editor::Edit::Insert('x'), 2),
            (
                position(0, prefix.len() + 2),
                text_editor::Edit::Insert('x'),
                1,
            ),
            (position(0, prefix.len() + 2), text_editor::Edit::Delete, 2),
        ] {
            move_to(
                &mut content,
                Cursor {
                    position: caret,
                    selection: None,
                },
            );
            let change = native::edit(&mut content, edit).unwrap();
            assert!(
                indexed.update(&content, &change).is_empty(),
                "the image is still named"
            );
            assert_eq!(indexed.0, HashMap::from([(number, count)]));
            assert_eq!(indexed.0, ReferenceCounts::read(&content).0);
            assert_eq!(indexed.order(), ReferenceCounts::read(&content).order());
        }
    }

    /// The order the draft first names its references follows edits that
    /// move, drop or swap them, with or without changing how many there
    /// are, as a fresh read of the draft does.
    #[test]
    fn the_order_references_are_named_in_follows_edits() {
        // Selects `range` of the single-line draft and applies `edit`.
        fn apply(
            content: &mut Content,
            indexed: &mut ReferenceCounts,
            range: Range<usize>,
            edit: text_editor::Edit,
        ) {
            let position = |column| Position { line: 0, column };
            move_to(
                content,
                Cursor {
                    position: position(range.end),
                    selection: (!range.is_empty()).then(|| position(range.start)),
                },
            );
            let change = native::edit(content, edit).unwrap();
            indexed.update(content, &change);
            assert_eq!(indexed.order(), ReferenceCounts::read(content).order());
        }
        let paste = |text: &str| text_editor::Edit::Paste(Arc::new(text.to_owned()));

        // A reference cut and pasted after another.
        let mut content = Content::with_text("[Image 1] a [Image 2] b");
        let mut indexed = ReferenceCounts::read(&content);
        assert_eq!(indexed.order(), [1, 2]);
        apply(&mut content, &mut indexed, 0..9, text_editor::Edit::Delete);
        assert_eq!(indexed.order(), [2]);
        let end = content.text().len();
        apply(&mut content, &mut indexed, end..end, paste("[Image 1]"));
        assert_eq!(indexed.order(), [2, 1]);

        // The first of a duplicate deleted.
        let mut content = Content::with_text("[Image 1] [Image 2] [Image 1]");
        let mut indexed = ReferenceCounts::read(&content);
        assert_eq!(indexed.order(), [1, 2]);
        apply(&mut content, &mut indexed, 0..9, text_editor::Edit::Delete);
        assert_eq!(indexed.order(), [2, 1]);

        // The same references pasted over themselves, swapped: no count
        // changes, but the order does.
        let mut content = Content::with_text("[Image 1] x [Image 2]");
        let mut indexed = ReferenceCounts::read(&content);
        apply(
            &mut content,
            &mut indexed,
            0..21,
            paste("[Image 2] x [Image 1]"),
        );
        assert_eq!(indexed.order(), [2, 1]);
        assert_eq!(indexed.0, HashMap::from([(1, 1), (2, 1)]));
    }

    #[test]
    fn a_caret_inside_a_reference_goes_to_the_side_it_was_heading_for() {
        let live = HashSet::from([2]);
        let line = "[Image 1] é[Image 2]x";
        let start = line.find("[Image 2]").unwrap();
        let end = start + "[Image 2]".len();
        for column in start + 1..end {
            assert_eq!(outside(line, &live, column, Toward::Start), start);
            assert_eq!(outside(line, &live, column, Toward::End), end);
        }
        assert_eq!(outside(line, &live, start + 2, Toward::Nearer), start);
        assert_eq!(outside(line, &live, end - 2, Toward::Nearer), end);
        // Its edges are outside it, and text no image holds is text.
        for column in [start, end, 3] {
            assert_eq!(outside(line, &live, column, Toward::End), column);
        }
        assert_eq!(Toward::of(Motion::WordLeft), Toward::Start);
        assert_eq!(Toward::of(Motion::End), Toward::End);
        assert_eq!(Toward::of(Motion::Down), Toward::Nearer);
    }

    #[test]
    fn the_token_scan_finds_what_a_search_would() {
        let text = "[[Image 1]] [Image 2 [Image 3]] é[Image 4] [Image 5";
        let found = tokens(text);
        for n in 1..=5 {
            let token = format!("[Image {n}]");
            assert_eq!(found.contains(&n), text.contains(&token), "{token}");
        }
    }
    /// Without a history, as in a form, an edit beside a reference still
    /// takes all of it, and typing never lands inside it.
    #[test]
    fn an_edit_takes_a_reference_whole() {
        let live = HashSet::from([12]);
        let at = |column| Cursor {
            position: Position { line: 0, column },
            selection: None,
        };
        let mut content = Content::<cosmic::Renderer>::with_text("See [Image 12].");
        content.move_to(at(14));
        let change = perform(
            &mut content,
            &live,
            text_editor::Action::Edit(text_editor::Edit::Backspace),
        )
        .unwrap();
        assert_eq!(change.removed, "[Image 12]");
        assert_eq!(content.text().trim_end(), "See .");

        let mut content = Content::<cosmic::Renderer>::with_text("See [Image 12].");
        content.move_to(at(6));
        perform(
            &mut content,
            &live,
            text_editor::Action::Edit(text_editor::Edit::Insert('x')),
        );
        assert_eq!(content.text().trim_end(), "See x[Image 12].");
    }
}

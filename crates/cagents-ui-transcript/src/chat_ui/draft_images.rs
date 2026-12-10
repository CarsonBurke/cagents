//! A draft's inline `[Image N]` reference and its attachment are one object.
//!
//! The text decides. An image whose reference leaves the draft, by any edit,
//! leaves the attachments with it and waits here, so that the edit that
//! brings the reference back (Undo, Redo, or pasting text cut from the
//! draft) brings the same receipt back. A reference typed or pasted back
//! puts its image between the images whose references surround it in the
//! text, and Redo of that paste does the same. Undoing the edit that took
//! it out puts it back beside the attachments it left from.
//! Nothing is renumbered: the label is the receipt's own.
//!
//! A reference is one piece of the draft, not nine characters: the caret
//! never stops inside it, a selection that touches it takes all of it, and
//! Backspace or Delete beside it removes it whole. No edit can leave half of
//! one, such as `[Imag`, behind. Only the references of images the draft
//! holds are pieces; other bracketed text is the reader's own.
//!
//! The composer's own undo history lives here too, since an image's removal
//! and return are text edits it replays. A tile whose image no reference in
//! the text holds, or a file's, goes and returns as a step of its own.
use super::attachment_draft::Bookmark;
use crate::chat::Attachment;
use crate::editor_history::{EditBuffer, EditKind, TextChange};
use cosmic::iced::advanced::text::editor::Direction;
use cosmic::widget::text_editor::{self, Content, Cursor, Motion, Position};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

/// An image whose reference the draft no longer holds.
#[derive(Debug, Clone, PartialEq)]
pub struct Detached {
    /// Where it stood among the attachments the moment it left, after any
    /// image that left before it.
    index: usize,
    /// The attachments beside it then, `None` at either end. It returns
    /// beside them while they remain, since a paste may have reordered the
    /// tray after it left and moved `index`.
    before: Option<Attachment>,
    after: Option<Attachment>,
    attachment: Attachment,
}

impl Detached {
    fn new(attachments: &[Attachment], index: usize, attachment: Attachment) -> Self {
        Self {
            index,
            before: index
                .checked_sub(1)
                .and_then(|before| attachments.get(before))
                .cloned(),
            after: attachments.get(index).cloned(),
            attachment,
        }
    }

    /// Where it goes back: after the attachment that stood before it, at the
    /// start if none did, else before the one that stood after it, else at
    /// its index.
    fn place(&self, attachments: &[Attachment]) -> usize {
        let find = |neighbour: &Attachment| {
            attachments
                .iter()
                .position(|attachment| same(attachment, neighbour))
        };
        match &self.before {
            None => 0,
            Some(before) => find(before)
                .map(|before| before + 1)
                .or_else(|| self.after.as_ref().and_then(find))
                .unwrap_or_else(|| self.index.min(attachments.len())),
        }
    }
}

/// Most detached images one draft remembers: as many as the undo history
/// has steps, since each step can take one reference out and undoing it must
/// find its image. Each is a receipt, not pixels.
const MAX_DETACHED: usize = crate::editor_history::MAX_TRANSACTIONS;

const IMAGE_PREFIX: &str = "[Image ";
const MAX_TOKEN: usize = "[Image 18446744073709551615]".len();

/// Finds canonical tokens in one pass, retaining their native byte spans.
fn numbered_spans(text: &str) -> impl Iterator<Item = (Range<usize>, u64)> + '_ {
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

fn tokens(text: &str) -> HashSet<u64> {
    numbered_spans(text).map(|(_, number)| number).collect()
}

/// References that can touch this byte column. Keep offsets relative to the
/// native line and inspect only enough text to contain a candidate.
fn nearby(line: &str, column: usize) -> impl Iterator<Item = (Range<usize>, u64)> + '_ {
    let start = line.ceil_char_boundary(column.saturating_sub(MAX_TOKEN));
    let end = line.floor_char_boundary(column.saturating_add(MAX_TOKEN).min(line.len()));
    numbered_spans(line.get(start..end).unwrap_or_default())
        .map(move |(span, number)| (start + span.start..start + span.end, number))
}

/// Counts duplicate references so that editing one occurrence does not
/// detach an image still named elsewhere. The draft seeds these counts once;
/// subsequent edits need only their changed bytes and the two edges.
#[derive(Default)]
pub struct ReferenceCounts(HashMap<u64, usize>);

impl ReferenceCounts {
    pub fn read(content: &Content) -> Self {
        let mut counts = Self::default();
        for index in 0..content.line_count() {
            content.with_line(index, |line| {
                for (_, number) in numbered_spans(&line.text) {
                    *counts.0.entry(number).or_default() += 1;
                }
            });
        }
        counts
    }

    pub fn contains(&self, number: u64) -> bool {
        self.0.contains_key(&number)
    }

    /// Returns the previous presence of each number that appeared or
    /// disappeared. Both windows include the same unchanged edges, so
    /// occurrences wholly within those edges cancel.
    pub fn update(&mut self, content: &Content, change: &TextChange) -> HashMap<u64, bool> {
        let start = change.start;
        let end = change.inserted_end();
        content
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
            .expect("native edit's start line")
    }

    fn replace_window(
        &mut self,
        left: &str,
        change: &TextChange,
        right: &str,
    ) -> HashMap<u64, bool> {
        // An ordinary keystroke in prose or JSON usually cannot change an
        // image reference. Check for its opening bracket before allocating
        // either window.
        if ![left, &change.removed, &change.inserted, right]
            .into_iter()
            .any(|part| part.contains('['))
        {
            return HashMap::new();
        }

        let mut counts: HashMap<u64, (usize, usize)> = HashMap::new();
        let mut window = String::new();
        for (text, inserted) in [(&change.removed, false), (&change.inserted, true)] {
            window.clear();
            window.push_str(left);
            window.push_str(text);
            window.push_str(right);
            for (_, number) in numbered_spans(&window) {
                let (old, new) = counts.entry(number).or_default();
                if inserted {
                    *new += 1;
                } else {
                    *old += 1;
                }
            }
        }
        counts
            .into_iter()
            .filter_map(|(number, (old, new))| {
                if old == new {
                    return None;
                }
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
            .collect()
    }
}

/// The references the draft currently treats as indivisible.
pub fn live_numbers(attachments: &[Attachment]) -> HashSet<u64> {
    attachments
        .iter()
        .filter_map(|attachment| {
            attachment
                .reference
                .as_ref()
                .map(|reference| reference.number)
        })
        .collect()
}

pub fn at_caret(content: &Content, attachments: &[Attachment]) -> Option<uuid::Uuid> {
    if !attachments
        .iter()
        .any(|attachment| attachment.reference.is_some())
    {
        return None;
    }
    let caret = content.cursor().position;
    content.with_line(caret.line, |line| {
        let mut numbers = nearby(&line.text, caret.column)
            .filter(|(span, _)| (span.start..=span.end).contains(&caret.column))
            .map(|(_, number)| number);
        let first = numbers.next()?;
        let second = numbers.next();
        attachments.iter().find_map(|attachment| {
            let reference = attachment.reference.as_ref()?;
            (reference.number == first || Some(reference.number) == second).then_some(reference.id)
        })
    })?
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

/// Text the reader copied or cut from a draft, with the images whose
/// references it holds. Pasted into another draft, it brings those images
/// along, so the references there name the same pictures rather than none.
#[derive(Debug, Clone, PartialEq)]
pub struct Copied {
    text: String,
    images: Vec<Attachment>,
}

impl Copied {
    /// What copying `text` out of a draft holding `attachments` takes along;
    /// `None` when it names none of them.
    pub fn of(text: String, attachments: &[Attachment]) -> Option<Self> {
        let present = tokens(&text);
        let images: Vec<_> = attachments
            .iter()
            .filter(|attachment| {
                attachment
                    .reference
                    .as_ref()
                    .is_some_and(|reference| present.contains(&reference.number))
            })
            .cloned()
            .collect();
        (!images.is_empty()).then_some(Self { text, images })
    }

    /// The images a paste of `pasted` brings: this copy's, when the paste is
    /// this copy. The clipboard may since hold text from anywhere else,
    /// whose `[Image N]` names nothing this draft can vouch for.
    pub fn carried(&self, pasted: &str) -> &[Attachment] {
        if pasted == self.text {
            &self.images
        } else {
            &[]
        }
    }
}

/// The ids of `attachments` whose reference `text` holds.
#[cfg(test)]
fn inline<'a>(
    text: &str,
    attachments: impl IntoIterator<Item = &'a Attachment>,
) -> HashSet<uuid::Uuid> {
    let present = tokens(text);
    attachments
        .into_iter()
        .filter_map(|attachment| attachment.reference.as_ref())
        .filter(|reference| present.contains(&reference.number))
        .map(|reference| reference.id)
        .collect()
}

/// The held and detached references this draft can move.
pub fn references<'a>(
    attachments: &'a [Attachment],
    detached: &'a [Detached],
) -> impl Iterator<Item = &'a crate::chat::ImageReference> {
    attachments
        .iter()
        .chain(detached.iter().map(|entry| &entry.attachment))
        .filter_map(|attachment| attachment.reference.as_ref())
}

/// Whether anything can move between `attachments` and `detached`.
pub fn tracked(attachments: &[Attachment], detached: &[Detached]) -> bool {
    !detached.is_empty()
        || attachments
            .iter()
            .any(|attachment| attachment.reference.is_some())
}

/// Brings the attachments in line with `text` after an edit. An image whose
/// reference was in the draft before the edit (`before`) and is not now
/// leaves; a detached image whose reference is back returns. An image whose
/// reference was never in the draft, such as an image-only message brought
/// back from history, stays: no edit removed anything of it. No image comes
/// back past `capacity` attachments; one that would stays detached, and its
/// reference stays text. `before` also holds the detached images whose
/// references the text held, and only an edit that brings a reference back
/// returns its image. So an image refused once is reported once, and does
/// not slip in later through an unrelated edit, such as removing another
/// tile, which an undo of that edit would then fail to reverse.
#[cfg(test)]
pub(crate) fn reconcile(
    text: &str,
    before: &HashSet<uuid::Uuid>,
    attachments: &mut Vec<Attachment>,
    detached: &mut Vec<Detached>,
    capacity: usize,
) -> Reconciled {
    let present = tokens(text);
    reconcile_by(before, attachments, detached, capacity, |reference| {
        present.contains(&reference.number)
    })
}

pub fn reconcile_by(
    before: &HashSet<uuid::Uuid>,
    attachments: &mut Vec<Attachment>,
    detached: &mut Vec<Detached>,
    capacity: usize,
    contains: impl Fn(&crate::chat::ImageReference) -> bool,
) -> Reconciled {
    let holds = |attachment: &Attachment| attachment.reference.as_ref().is_some_and(&contains);
    let mut changed = false;
    let mut index = 0;
    while index < attachments.len() {
        let leaves = attachments[index]
            .reference
            .as_ref()
            .is_some_and(|reference| before.contains(&reference.id))
            && !holds(&attachments[index]);
        if leaves {
            let attachment = attachments.remove(index);
            detached.push(Detached::new(attachments, index, attachment));
            changed = true;
        } else {
            index += 1;
        }
    }
    // Each place was read after the images detached before it had gone, so
    // putting them back newest first undoes the removals exactly, whether
    // they left in one edit or over several an undo step joins.
    let mut returning = Vec::new();
    detached.retain(|entry| {
        let back = holds(&entry.attachment)
            && entry
                .attachment
                .reference
                .as_ref()
                .is_some_and(|reference| !before.contains(&reference.id));
        if back {
            returning.push(entry.clone());
        }
        !back
    });
    let mut refused = Vec::new();
    let mut restored = Vec::new();
    for entry in returning.into_iter().rev() {
        let Some(reference) = entry.attachment.reference.as_ref() else {
            continue;
        };
        let id = reference.id;
        if attachments
            .iter()
            .any(|attachment| attachment.reference.as_ref().is_some_and(|r| r.id == id))
        {
            continue;
        }
        if attachments.len() >= capacity {
            refused.push(entry);
            continue;
        }
        attachments.insert(entry.place(attachments), entry.attachment);
        restored.push(id);
        changed = true;
    }
    let refused = refused
        .into_iter()
        .rev()
        .map(|entry| {
            let label = entry.attachment.label();
            detached.push(entry);
            label
        })
        .collect();
    if detached.len() > MAX_DETACHED {
        detached.drain(..detached.len() - MAX_DETACHED);
    }
    Reconciled {
        changed,
        refused,
        restored,
    }
}

/// Where an image returns to the tray when an edit brings its reference back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayPlace {
    /// Undo of the edit that took it out: beside the attachments it left
    /// from.
    Saved,
    /// Any other edit, Redo included: before the first image whose
    /// reference the text names after its own.
    BesideReferences,
}

/// Places the images an edit just restored, which [`reconcile_by`] put back
/// at their saved places, or just added, as `place` says. The other
/// attachments keep their order.
pub fn place_restored(
    content: &Content,
    attachments: &mut Vec<Attachment>,
    restored: &[uuid::Uuid],
    place: TrayPlace,
) {
    if restored.is_empty() || place == TrayPlace::Saved {
        return;
    }
    let live = live_numbers(attachments);
    let mut positions = HashMap::with_capacity(live.len());
    for line in 0..content.line_count() {
        content.with_line(line, |line| {
            for (_, number) in numbered_spans(&line.text) {
                if live.contains(&number) {
                    let next = positions.len();
                    positions.entry(number).or_insert(next);
                }
            }
        });
        if positions.len() == live.len() {
            break;
        }
    }
    let position = |attachment: &Attachment| {
        positions
            .get(&attachment.reference.as_ref()?.number)
            .copied()
    };
    let mut moving = Vec::with_capacity(restored.len());
    for (original, attachment) in std::mem::take(attachments).into_iter().enumerate() {
        if attachment
            .reference
            .as_ref()
            .is_some_and(|reference| restored.contains(&reference.id))
            && let Some(order) = position(&attachment)
        {
            moving.push((order, original, attachment));
        } else {
            attachments.push(attachment);
        }
    }
    moving.sort_by_key(|(order, _, _)| *order);
    for (order, original, attachment) in moving {
        let index = attachments
            .iter()
            .position(|other| position(other).is_some_and(|later| later > order))
            .or_else(|| {
                attachments
                    .iter()
                    .rposition(|other| position(other).is_some())
                    .map(|earlier| earlier + 1)
            })
            .unwrap_or(original.min(attachments.len()));
        attachments.insert(index, attachment);
    }
}

/// Keeps `refused` images, whose references the draft holds as text, as
/// detached at the end of `attachments`: like an image whose reference was
/// taken out, one returns when an edit brings its reference back with room.
pub fn wait(
    detached: &mut Vec<Detached>,
    attachments: &[Attachment],
    refused: impl IntoIterator<Item = Attachment>,
) {
    let id = |attachment: &Attachment| attachment.reference.as_ref().map(|r| r.id);
    for attachment in refused {
        if !detached
            .iter()
            .any(|entry| id(&entry.attachment) == id(&attachment))
        {
            detached.push(Detached::new(attachments, attachments.len(), attachment));
        }
    }
    if detached.len() > MAX_DETACHED {
        detached.drain(..detached.len() - MAX_DETACHED);
    }
}

/// What [`reconcile`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Reconciled {
    /// Whether the attachments changed.
    pub changed: bool,
    /// The labels of images whose references this edit brought back while
    /// the draft was full, in the order they were detached.
    pub refused: Vec<String>,
    /// The images the edit brought back to the tray.
    pub restored: Vec<uuid::Uuid>,
}

/// Forgets detached copies of images the draft holds again by other means.
pub fn forget(detached: &mut Vec<Detached>, attachments: &[Attachment]) {
    detached.retain(|entry| {
        entry.attachment.reference.as_ref().is_none_or(|detached| {
            !attachments.iter().any(|attachment| {
                attachment
                    .reference
                    .as_ref()
                    .is_some_and(|reference| reference.id == detached.id)
            })
        })
    });
}

/// How an edit coalesces in the composer's undo history.
pub fn kind(edit: &text_editor::Edit, selected: bool) -> EditKind {
    match edit {
        _ if selected => EditKind::Other,
        text_editor::Edit::Insert(_) | text_editor::Edit::Enter => EditKind::Insert,
        text_editor::Edit::Backspace => EditKind::DeleteBackward,
        text_editor::Edit::Delete => EditKind::DeleteForward,
        _ => EditKind::Other,
    }
}

/// A tile the reader took off the draft that no text change brings back: an
/// image whose reference the text does not hold, such as one brought back
/// with an image-only message, or a file. Its removal is an undo step of its
/// own.
#[derive(Debug, Clone, PartialEq)]
pub struct Removed(Detached);

/// The composer's undo history: its text, and the tiles taken off beside it.
pub type History = crate::editor_history::History<Removed>;

/// Takes the `index`th attachment off the draft, as an undo step's effect.
pub fn remove(attachments: &mut Vec<Attachment>, index: usize) -> Option<Removed> {
    (index < attachments.len()).then(|| {
        let attachment = attachments.remove(index);
        Removed(Detached::new(attachments, index, attachment))
    })
}

/// Whether two attachments are the same one: the same receipt, or the same
/// file.
fn same(left: &Attachment, right: &Attachment) -> bool {
    match (&left.reference, &right.reference) {
        (Some(left), Some(right)) => left.id == right.id && left.device == right.device,
        (None, None) => left.path == right.path,
        _ => false,
    }
}

/// The draft as the composer's undo history replays it: its text, the
/// insertions still loading, which follow the text as they follow any edit,
/// and its attachments, for the tiles a step took off.
pub struct Draft<'a> {
    pub text: Buffer<'a>,
    pub observe_edit: Option<&'a mut dyn FnMut(&TextChange)>,
    /// Other places that follow the text, such as where dictation writes
    /// next.
    pub followers: Vec<&'a mut Bookmark>,
    pub attachments: &'a mut Vec<Attachment>,
    /// The most attachments a tile coming back may make.
    pub capacity: usize,
    /// The labels of tiles that could not come back for the limit.
    pub refused: Vec<String>,
    /// Whether the attachments changed.
    pub changed: bool,
}

impl EditBuffer<Removed> for Draft<'_> {
    fn replace(
        &mut self,
        start: Position,
        expected: &str,
        replacement: &str,
        replacement_breaks: &[usize],
    ) -> bool {
        self.text
            .replace(start, expected, replacement, replacement_breaks)
    }

    fn set_cursor(&mut self, cursor: Cursor) {
        self.text.set_cursor(cursor);
    }

    fn replayed(&mut self, change: &TextChange, undone: bool) {
        if self.observe_edit.is_none() && self.followers.is_empty() {
            return;
        }
        let inverse;
        let change = if undone {
            inverse = change.inverse();
            &inverse
        } else {
            change
        };
        if let Some(observe) = &mut self.observe_edit {
            observe(change);
        }
        for bookmark in &mut self.followers {
            bookmark.changed(change);
        }
    }

    fn effect(&mut self, Removed(entry): &Removed, undone: bool) {
        let held = self
            .attachments
            .iter()
            .position(|attachment| same(attachment, &entry.attachment));
        match (undone, held) {
            (true, None) if self.attachments.len() >= self.capacity => {
                self.refused.push(entry.attachment.label());
            }
            (true, None) => {
                let index = entry.place(self.attachments);
                self.attachments.insert(index, entry.attachment.clone());
                self.changed = true;
            }
            (false, Some(index)) => {
                self.attachments.remove(index);
                self.changed = true;
            }
            (true, Some(_)) | (false, None) => {}
        }
    }
}

/// The composer as the undo history rewinds it: each replacement is a native
/// paste over the exact span, verified before it is made.
pub struct Buffer<'a>(pub &'a mut Content<cosmic::Renderer>);

/// Checks the native range byte for byte, without copying any text around it.
fn matching_end(content: &Content, mut at: Position, mut expected: &str) -> Option<Position> {
    loop {
        let (consumed, line_end) = content.with_line(at.line, |line| {
            let rest = line.text.get(at.column..)?;
            if rest.starts_with(expected) {
                return Some((expected.len(), false));
            }
            let ending = match line.ending {
                text_editor::LineEnding::None => text_editor::LineEnding::default(),
                ending => ending,
            };
            expected.strip_prefix(rest)?.strip_prefix(ending.as_str())?;
            Some((rest.len() + ending.as_str().len(), true))
        })??;
        if !line_end {
            return Some(Position {
                column: at.column + consumed,
                ..at
            });
        }
        expected = &expected[consumed..];
        at = Position {
            line: at.line + 1,
            column: 0,
        };
    }
}

impl EditBuffer for Buffer<'_> {
    fn replace(
        &mut self,
        start: Position,
        expected: &str,
        replacement: &str,
        replacement_breaks: &[usize],
    ) -> bool {
        let Some(end) = matching_end(self.0, start, expected) else {
            return false;
        };
        super::attachment_draft::move_to(
            self.0,
            Cursor {
                position: end,
                selection: (!expected.is_empty()).then_some(start),
            },
        );
        let paste = |content: &mut Content<cosmic::Renderer>, text: &str| {
            content.perform(text_editor::Action::Edit(text_editor::Edit::Paste(
                Arc::new(text.to_owned()),
            )));
        };
        if replacement.is_empty() {
            if !expected.is_empty() {
                paste(self.0, "");
            }
        } else if crate::editor_history::canonical_breaks(replacement, replacement_breaks) {
            paste(self.0, replacement);
        } else {
            // One paste of these bytes would read their line endings again
            // and could join a recorded LF and CR into one break; each line's
            // fragment goes in on its own, as the repository editor does.
            super::attachment_draft::paste_chunks(self.0, replacement, replacement_breaks);
        }
        true
    }

    fn set_cursor(&mut self, cursor: Cursor) {
        super::attachment_draft::move_to(self.0, cursor);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::attachment_assets;

    fn ids(attachments: &[Attachment]) -> Vec<u64> {
        attachments
            .iter()
            .map(|attachment| attachment.reference.as_ref().unwrap().number)
            .collect()
    }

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
            super::super::attachment_draft::move_to(
                &mut content,
                Cursor {
                    position: caret,
                    selection: None,
                },
            );
            let change = super::super::attachment_draft::edit(&mut content, edit).unwrap();
            assert!(
                indexed.update(&content, &change).is_empty(),
                "the image is still named"
            );
            assert_eq!(indexed.0, HashMap::from([(number, count)]));
            assert_eq!(indexed.0, ReferenceCounts::read(&content).0);
        }
    }

    #[test]
    fn a_reference_leaving_detaches_its_image_and_returning_restores_its_place() {
        attachment_assets::with_test_image(|first| {
            let second = attachment_assets::test_image("second.png");
            let third = attachment_assets::test_image("third.png");
            let all = vec![first.clone(), second.clone(), third.clone()];
            let token = |a: &Attachment| a.reference.as_ref().unwrap().token();
            let full = format!("{} {} {}", token(&first), token(&second), token(&third));
            let mut attachments = all.clone();
            let mut detached = Vec::new();
            let before = inline(&full, &attachments);
            let without = format!("{} {}", token(&first), token(&third));
            assert!(
                reconcile(
                    &without,
                    &before,
                    &mut attachments,
                    &mut detached,
                    usize::MAX
                )
                .changed
            );
            assert_eq!(attachments, [first.clone(), third.clone()]);
            let before = inline(&without, &attachments);
            assert!(reconcile(&full, &before, &mut attachments, &mut detached, usize::MAX).changed);
            assert_eq!(ids(&attachments), ids(&all), "same receipts, same labels");
            assert!(detached.is_empty());
        });
    }

    #[test]
    fn a_returning_image_follows_its_neighbour_after_the_tray_was_reordered() {
        attachment_assets::with_test_image(|first| {
            let second = attachment_assets::test_image("second.png");
            let third = attachment_assets::test_image("third.png");
            let token = |a: &Attachment| a.reference.as_ref().unwrap().token();
            let full = format!("{} {} {}", token(&first), token(&second), token(&third));
            let without = format!("{} {}", token(&first), token(&third));
            let mut attachments = vec![first.clone(), second.clone(), third.clone()];
            let mut detached = Vec::new();
            let before = inline(&full, &attachments);
            reconcile(
                &without,
                &before,
                &mut attachments,
                &mut detached,
                usize::MAX,
            );
            // Something else reorders the tray while the second image is out.
            attachments.reverse();
            let before = inline(&without, &attachments);
            reconcile(&full, &before, &mut attachments, &mut detached, usize::MAX);
            assert_eq!(ids(&attachments), ids(&[third, first, second]));
        });
    }

    #[test]
    fn a_long_draft_with_many_images_detaches_only_the_reference_it_lost() {
        attachment_assets::with_test_image(|first| {
            let mut all = vec![first];
            all.extend((2..=8).map(|n| attachment_assets::test_image(&format!("{n}.png"))));
            let token = |a: &Attachment| a.reference.as_ref().unwrap().token();
            let paragraph = "A long line of prose that surrounds each image. ".repeat(500);
            let draft = |skip: Option<usize>| {
                all.iter()
                    .enumerate()
                    .filter(|(index, _)| Some(*index) != skip)
                    .map(|(_, image)| format!("{paragraph}{}\n", token(image)))
                    .collect::<String>()
            };
            let full = draft(None);
            assert!(full.len() > 190_000, "the draft is long");
            let mut attachments = all.clone();
            let mut detached = Vec::new();

            let before = inline(&full, &attachments);
            let typed = format!("{full}and one more sentence");
            assert!(
                !reconcile(&typed, &before, &mut attachments, &mut detached, usize::MAX).changed
            );
            assert_eq!(attachments, all, "an edit elsewhere keeps every image");

            let without = draft(Some(4));
            assert!(
                reconcile(
                    &without,
                    &before,
                    &mut attachments,
                    &mut detached,
                    usize::MAX
                )
                .changed
            );
            let mut expected = all.clone();
            let removed = expected.remove(4);
            assert_eq!(attachments, expected);
            assert_eq!(detached.len(), 1);
            assert_eq!(detached[0].attachment, removed);
        });
    }

    #[test]
    fn a_reference_brought_back_to_a_full_draft_stays_text_until_brought_back_with_room() {
        attachment_assets::with_test_image(|first| {
            let second = attachment_assets::test_image("second.png");
            let third = attachment_assets::test_image("third.png");
            let token = |a: &Attachment| a.reference.as_ref().unwrap().token();
            let mut attachments = vec![first.clone(), second.clone()];
            let mut detached = Vec::new();
            let full = format!("{} {}", token(&first), token(&second));
            let cut = token(&first);
            let reconciled =
                |text: &str, before: &str, attachments: &mut Vec<_>, detached: &mut Vec<_>| {
                    let present = tokens(before);
                    let before = references(attachments, detached)
                        .filter(|reference| present.contains(&reference.number))
                        .map(|reference| reference.id)
                        .collect();
                    reconcile(text, &before, attachments, detached, 2)
                };
            assert!(reconciled(&cut, &full, &mut attachments, &mut detached).changed);
            // A third image takes the freed place, at the provider's limit.
            attachments.push(third.clone());

            // Pasting the reference back leaves it text and says so once.
            let back = format!("{full} {}", token(&third));
            let pasted = reconciled(&back, &cut, &mut attachments, &mut detached);
            assert_eq!(
                pasted,
                Reconciled {
                    changed: false,
                    refused: vec![second.label()],
                    restored: Vec::new(),
                }
            );
            assert_eq!(attachments, [first.clone(), third.clone()]);
            let typed = format!("{back}.");
            let later = reconciled(&typed, &back, &mut attachments, &mut detached);
            assert_eq!(
                later,
                Reconciled::default(),
                "a later edit says nothing new"
            );

            // Freeing a place doesn't slip it in through an unrelated edit,
            // which the edit's undo could not then reverse; bringing the
            // reference back again does return it.
            attachments.pop();
            let freed = reconciled(&typed, &typed, &mut attachments, &mut detached);
            assert_eq!(freed, Reconciled::default());
            let deleted = typed.replacen(&token(&second), "", 1);
            assert!(!reconciled(&deleted, &typed, &mut attachments, &mut detached).changed);
            assert!(reconciled(&typed, &deleted, &mut attachments, &mut detached).changed);
            assert_eq!(attachments, [first.clone(), second.clone()]);
            assert!(detached.is_empty());
        });
    }

    #[test]
    fn images_that_leave_together_return_in_their_order() {
        attachment_assets::with_test_image(|first| {
            let second = attachment_assets::test_image("second.png");
            let third = attachment_assets::test_image("third.png");
            let all = vec![first.clone(), second.clone(), third.clone()];
            let token = |a: &Attachment| a.reference.as_ref().unwrap().token();
            let full = format!("{} {} {}", token(&first), token(&second), token(&third));
            let mut attachments = all.clone();
            let mut detached = Vec::new();
            // One cut takes the first two.
            let before = inline(&full, &attachments);
            let cut = token(&third);
            assert!(reconcile(&cut, &before, &mut attachments, &mut detached, usize::MAX).changed);
            assert_eq!(attachments, [third.clone()]);
            let before = inline(&cut, &attachments);
            assert!(reconcile(&full, &before, &mut attachments, &mut detached, usize::MAX).changed);
            assert_eq!(attachments, all);
        });
    }

    #[test]
    fn images_that_leave_over_several_edits_return_together_in_their_order() {
        attachment_assets::with_test_image(|first| {
            let second = attachment_assets::test_image("second.png");
            let third = attachment_assets::test_image("third.png");
            let all = vec![first.clone(), second.clone(), third.clone()];
            let token = |a: &Attachment| a.reference.as_ref().unwrap().token();
            let full = format!("{} {} {}", token(&first), token(&second), token(&third));
            // Each removal is its own edit, and one undo step brings every
            // reference back at once: forward Delete held at the start takes
            // the first two from the head of the tray; the other pair leaves
            // from both ends.
            for gone in [[&first, &second], [&first, &third]] {
                let mut attachments = all.clone();
                let mut detached = Vec::new();
                let mut text = full.clone();
                for image in gone {
                    let before = inline(&text, &attachments);
                    text = text.replacen(&token(image), "", 1);
                    assert!(
                        reconcile(&text, &before, &mut attachments, &mut detached, usize::MAX)
                            .changed
                    );
                }
                assert_eq!(attachments.len(), 1);
                let before = inline(&text, &attachments);
                assert!(
                    reconcile(&full, &before, &mut attachments, &mut detached, usize::MAX).changed
                );
                assert_eq!(attachments, all);
                assert!(detached.is_empty());
            }
        });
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
    fn a_copy_carries_the_images_it_names_only_into_its_own_paste() {
        attachment_assets::with_test_image(|first| {
            let second = attachment_assets::test_image("second.png");
            let token = |a: &Attachment| a.reference.as_ref().unwrap().token();
            let held = [first.clone(), second.clone()];
            assert_eq!(Copied::of("plain words".into(), &held), None);
            let text = format!("see {}", token(&second));
            let copied = Copied::of(text.clone(), &held).unwrap();
            assert_eq!(copied.carried(&text), [second.clone()]);
            assert!(copied.carried(&token(&second)).is_empty());
        });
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

    #[test]
    fn an_image_whose_reference_was_never_in_the_draft_stays() {
        attachment_assets::with_test_image(|image| {
            let mut attachments = vec![image.clone(), Attachment::file("/notes.txt")];
            let mut detached = Vec::new();
            let before = inline("", &attachments);
            assert!(
                !reconcile(
                    "typed",
                    &before,
                    &mut attachments,
                    &mut detached,
                    usize::MAX
                )
                .changed
            );
            assert_eq!(attachments.len(), 2);
        });
    }

    #[test]
    fn the_buffer_replays_a_native_edit_only_over_the_text_it_expects() {
        let mut content = Content::<cosmic::Renderer>::with_text("one [Image 7]\ntwo");
        let mut buffer = Buffer(&mut content);
        assert!(!buffer.replace(Position { line: 0, column: 4 }, "[Image 8]", "", &[]));
        assert!(buffer.replace(Position { line: 0, column: 4 }, "[Image 7]\nt", "x", &[]));
        assert_eq!(content.text(), "one xwo");
        let mut buffer = Buffer(&mut content);
        assert!(buffer.replace(Position { line: 0, column: 4 }, "", "[Image 7]\nt", &[]));
        assert_eq!(content.text(), "one [Image 7]\ntxwo");
    }
}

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
//! A reference is one piece of the draft, not nine characters; see
//! [`cagents_ui_kit::image_references`].
//!
//! The composer's own undo history lives here too, since an image's removal
//! and return are text edits it replays. A tile whose image no reference in
//! the text holds, or a file's, goes and returns as a step of its own.
use super::attachment_draft::Bookmark;
use super::quotes::Quote;
use crate::chat::Attachment;
use crate::editor_history::{EditBuffer, EditKind, TextChange};
pub use cagents_ui_kit::image_references::{
    ReferenceCounts, Toward, deleted_whole, keep_whole, whole,
};
use cagents_ui_kit::image_references::{nearby, numbered_spans, tokens};
use cosmic::widget::text_editor::{self, Content, Cursor, Position};
use std::collections::{HashMap, HashSet};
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
/// back from history, stays: no edit removed anything of it. `before` also
/// holds the detached images whose references the text held, and only an
/// edit that brings a reference back returns its image.
#[cfg(test)]
pub(crate) fn reconcile(
    text: &str,
    before: &HashSet<uuid::Uuid>,
    attachments: &mut Vec<Attachment>,
    detached: &mut Vec<Detached>,
) -> Reconciled {
    let present = tokens(text);
    reconcile_by(before, attachments, detached, |reference| {
        present.contains(&reference.number)
    })
}

pub fn reconcile_by(
    before: &HashSet<uuid::Uuid>,
    attachments: &mut Vec<Attachment>,
    detached: &mut Vec<Detached>,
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
        attachments.insert(entry.place(attachments), entry.attachment);
        restored.push(id);
        changed = true;
    }
    if detached.len() > MAX_DETACHED {
        detached.drain(..detached.len() - MAX_DETACHED);
    }
    Reconciled { changed, restored }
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

/// What [`reconcile`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Reconciled {
    /// Whether the attachments changed.
    pub changed: bool,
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

/// A change to what stands beside the draft's text, which no text change
/// brings back. It is an undo step of its own.
#[derive(Debug, Clone, PartialEq)]
pub enum Beside {
    /// A tile the reader took off: an image whose reference the text does not
    /// hold, such as one brought back with an image-only message, or a file.
    Removed(Box<Detached>),
    /// Quoted lines added or taken off.
    Quotes {
        before: Arc<[Quote]>,
        after: Arc<[Quote]>,
    },
}

/// The composer's undo history: its text, and what changed beside it.
pub type History = crate::editor_history::History<Beside>;

/// Takes the `index`th attachment off the draft, as an undo step's effect.
pub fn remove(attachments: &mut Vec<Attachment>, index: usize) -> Option<Beside> {
    (index < attachments.len()).then(|| {
        let attachment = attachments.remove(index);
        Beside::Removed(Box::new(Detached::new(attachments, index, attachment)))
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
/// and its attachments and quotes, for the tiles a step added or took off.
pub struct Draft<'a> {
    pub text: Buffer<'a>,
    pub observe_edit: Option<&'a mut dyn FnMut(&TextChange)>,
    /// Other places that follow the text, such as where dictation writes
    /// next.
    pub followers: Vec<&'a mut Bookmark>,
    pub attachments: &'a mut Vec<Attachment>,
    pub quotes: &'a mut Vec<Quote>,
    /// Whether the attachments changed.
    pub changed: bool,
}

impl EditBuffer<Beside> for Draft<'_> {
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

    fn effect(&mut self, beside: &Beside, undone: bool) {
        let entry = match beside {
            Beside::Removed(entry) => entry,
            Beside::Quotes { before, after } => {
                *self.quotes = if undone { before } else { after }.to_vec();
                return;
            }
        };
        let held = self
            .attachments
            .iter()
            .position(|attachment| same(attachment, &entry.attachment));
        match (undone, held) {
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
            assert!(reconcile(&without, &before, &mut attachments, &mut detached).changed);
            assert_eq!(attachments, [first.clone(), third.clone()]);
            let before = inline(&without, &attachments);
            assert!(reconcile(&full, &before, &mut attachments, &mut detached).changed);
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
            reconcile(&without, &before, &mut attachments, &mut detached);
            // Something else reorders the tray while the second image is out.
            attachments.reverse();
            let before = inline(&without, &attachments);
            reconcile(&full, &before, &mut attachments, &mut detached);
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
            assert!(!reconcile(&typed, &before, &mut attachments, &mut detached).changed);
            assert_eq!(attachments, all, "an edit elsewhere keeps every image");

            let without = draft(Some(4));
            assert!(reconcile(&without, &before, &mut attachments, &mut detached).changed);
            let mut expected = all.clone();
            let removed = expected.remove(4);
            assert_eq!(attachments, expected);
            assert_eq!(detached.len(), 1);
            assert_eq!(detached[0].attachment, removed);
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
            assert!(reconcile(&cut, &before, &mut attachments, &mut detached).changed);
            assert_eq!(attachments, [third.clone()]);
            let before = inline(&cut, &attachments);
            assert!(reconcile(&full, &before, &mut attachments, &mut detached).changed);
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
                    assert!(reconcile(&text, &before, &mut attachments, &mut detached).changed);
                }
                assert_eq!(attachments.len(), 1);
                let before = inline(&text, &attachments);
                assert!(reconcile(&full, &before, &mut attachments, &mut detached).changed);
                assert_eq!(attachments, all);
                assert!(detached.is_empty());
            }
        });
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
    fn an_image_whose_reference_was_never_in_the_draft_stays() {
        attachment_assets::with_test_image(|image| {
            let mut attachments = vec![image.clone(), Attachment::file("/notes.txt")];
            let mut detached = Vec::new();
            let before = inline("", &attachments);
            assert!(!reconcile("typed", &before, &mut attachments, &mut detached).changed);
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

//! The files an exchange edited, as cards under its strip of steps.
//!
//! The strip says how many files the agent edited; the cards say which, how
//! much each changed and how, in the first lines that changed, so a reader
//! can follow the work without opening every step. Each card opens that
//! file's edits where the conversation's changes are reviewed.
//!
//! Whether an exchange has cards, and which files they are, is read from
//! the transcript alone. A patch is read only for a card that is drawn, once
//! (see [`CachedItem`]'s `edits`), and a large one in the background.
//!
//! A file is the same file however an edit names it: a path relative to the
//! conversation's folder and the same path in full are one card.

use super::edit_card::{self, CardLine, Change, File, Preview, Slot, Styled};
use super::*;
use crate::chat::{ChangeKind, FileChange, FileChangeKey, FileChangeSource, ToolStatus};
use crate::settings::SyntaxTheme;
use std::borrow::Cow;
use std::path::Path;

/// How many files an exchange draws a card for; past one more than this,
/// the rest are counted under them until the reader asks for them.
const CARDS: usize = 3;
/// How many it draws when the reader asked for all of them. Past one more
/// than this, the rest are left to the conversation's list of changed files.
const UNFOLDED_CARDS: usize = 24;

/// The name of the control that is the card of the file the item `item`'s
/// `change`th change first edited among the cards of the exchange with key
/// `turn`: the same while later edits move the file.
pub(super) fn card_control(turn: &str, item: &str, change: usize) -> String {
    format!("edit-card.{turn}.{item}.{change}")
}

/// What stands over an exchange's cards. One card says it all itself.
fn changed_files(count: usize) -> Option<String> {
    (count > 1).then(|| format!("{count} changed files"))
}

/// The name of the control that shows the rest of the cards of the
/// exchange with key `turn`.
pub(super) fn more_control(turn: &str) -> String {
    format!("edit-cards-more.{turn}")
}

/// Normalizes `raw` against `directory` lexically (collapsing `.` and `..`)
/// without blocking on filesystem I/O.
pub(super) fn normalize_lexical_path(directory: &Path, raw: &str) -> PathBuf {
    use std::path::Component;
    let joined = {
        let candidate = Path::new(raw);
        if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            directory.join(candidate)
        }
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() && !joined.is_absolute() {
                    normalized.push(component);
                }
            }
            other => normalized.push(other),
        }
    }
    normalized
}

/// First 1-based target-file line modified by unified diff `patch`, if any.
pub(super) fn first_edited_line(patch: &str) -> Option<u32> {
    let mut current: Option<u32> = None;
    let mut hunk_start: Option<u32> = None;
    for line in patch.lines() {
        if let Some(rest) = line.strip_prefix("@@ ") {
            if let Some(plus) = rest
                .split_whitespace()
                .find_map(|tok| tok.strip_prefix('+'))
            {
                let start = plus
                    .split(',')
                    .next()
                    .and_then(|num| num.parse::<u32>().ok())?;
                current = Some(start);
                hunk_start.get_or_insert(start.max(1));
            }
            continue;
        }
        let Some(num) = current.as_mut() else {
            continue;
        };
        if line.starts_with('+') && !line.starts_with("+++") {
            return Some((*num).max(1));
        }
        if line.starts_with('-') && !line.starts_with("---") {
            return Some((*num).max(1));
        }
        if line.starts_with(' ') {
            *num = num.saturating_add(1);
        }
    }
    hunk_start
}

/// The patch of `item`'s `index`th change.
fn diff(item: &chat::Item, index: usize) -> &str {
    match &item.content {
        ItemContent::Changes { changes, .. } => {
            changes.get(index).map_or("", |change| &change.diff)
        }
        _ => "",
    }
}

/// The cards an exchange draws.
pub(super) struct Edits {
    /// Each file's card.
    pub(super) files: Vec<Card>,
    /// The files edited past those.
    pub(super) more: usize,
    /// Whether the reader asked for every card.
    pub(super) unfolded: bool,
}

/// One file's card among an exchange's.
pub(super) struct Card {
    pub(super) file: File,
    /// What pressing it opens: the file's edits in the conversation, at the
    /// first one this exchange made, the item `item`'s.
    pub(super) key: FileChangeKey,
    pub(super) item: String,
    /// The name of its control, as [`card_control`] gives it.
    pub(super) control: String,
}

/// One edit that worked among an exchange's steps.
struct Edit<'a> {
    /// Where the item is in the transcript.
    index: usize,
    item: &'a Arc<chat::Item>,
    changes: &'a [FileChange],
    /// Its presentation, where it is the edit's as it stands.
    cached: Option<&'a CachedItem>,
}

impl Edit<'_> {
    /// What its card shows of its `index`th change: read once and kept, a
    /// large patch in the background, so `None` until it is read. While the
    /// item has no presentation of its own yet, a small patch is read now.
    fn preview(&self, index: usize) -> Option<Cow<'_, Preview>> {
        match self.cached {
            Some(cached) => Slot::preview(&cached.edits, index, self.item, diff).map(Cow::Borrowed),
            None => {
                let patch = &self.changes[index].diff;
                (patch.len() <= edit_card::INLINE_BYTES).then(|| Cow::Owned(Preview::read(patch)))
            }
        }
    }

    /// The same, where it was already read.
    fn read(&self, index: usize) -> Option<&Preview> {
        self.cached?.edits.get(index)?.get()
    }

    /// How the lines of its `index`th change's preview are drawn in
    /// `theme`, once styled in the background.
    fn styled(&self, index: usize, theme: SyntaxTheme) -> Option<Arc<Styled>> {
        Slot::styled(&self.cached?.edits, index, &self.changes[index].path, theme)
    }
}

/// One file as an exchange's edits add up.
struct Tally<'a> {
    /// Where the file is now.
    path: &'a str,
    /// Where it was before the exchange moved it.
    from: Option<&'a str>,
    /// The first edit the exchange made to it where it is now.
    item: &'a str,
    /// The item and change that first edited it, wherever it was.
    origin: (&'a str, usize),
    first: &'a ChangeKind,
    last: &'a ChangeKind,
    counts: Option<(u64, u64)>,
    lines: Vec<CardLine>,
    /// Changed lines its edits have.
    changed: u64,
    /// Whether a patch of it is still being read.
    pending: bool,
    /// Whether any edit on this file had its patch omitted for exceeding the
    /// per-edit size bound (#7995).
    patch_too_large: bool,
}

/// The files `edits` changed, in the order they were first changed, and
/// for each change the file it is part of. A file moved by an edit is the
/// same file before and after, and paths are told apart as the files they
/// name in `directory`, the conversation's.
fn tally<'a>(edits: &[Edit<'a>], directory: &Path) -> (Vec<Tally<'a>>, Vec<usize>) {
    let mut tallies: Vec<Tally<'a>> = Vec::new();
    let mut files: HashMap<Cow<'a, str>, usize> = HashMap::new();
    let mut owners = Vec::new();
    for edit in edits {
        for (index, change) in edit.changes.iter().enumerate() {
            let path = turn::edited_file(&change.path, directory);
            let moved = match &change.kind {
                ChangeKind::Renamed { from } => {
                    files.get(&turn::edited_file(from, directory)).copied()
                }
                _ => None,
            };
            let at = match files.get(&path).copied().or(moved) {
                Some(at) => at,
                None => {
                    tallies.push(Tally {
                        path: &change.path,
                        from: None,
                        item: &edit.item.id,
                        origin: (&edit.item.id, index),
                        first: &change.kind,
                        last: &change.kind,
                        counts: Some((0, 0)),
                        lines: Vec::new(),
                        changed: 0,
                        pending: false,
                        patch_too_large: false,
                    });
                    tallies.len() - 1
                }
            };
            let tally = &mut tallies[at];
            tally.patch_too_large |= change.patch_too_large;
            if let ChangeKind::Renamed { from } = &change.kind {
                tally.from.get_or_insert(from);
                let before = turn::edited_file(tally.path, directory);
                if before != path {
                    files.remove(&before);
                    tally.path = &change.path;
                    // Its edits are listed where it is now, from this one.
                    tally.item = &edit.item.id;
                }
            }
            files.insert(path, at);
            tally.last = &change.kind;
            owners.push(at);
        }
    }
    (tallies, owners)
}

impl Tally<'_> {
    /// What its edits did to the file, as its card says it, where paths are
    /// named relative to `directory`.
    fn change(&self, directory: &Path) -> Change {
        match (self.first, self.last) {
            (ChangeKind::Added, ChangeKind::Deleted) => Change::Discarded,
            (_, ChangeKind::Deleted) => Change::Deleted,
            (ChangeKind::Added, _) => Change::Added,
            _ => match self.from {
                Some(from) => Change::Renamed(turn::shown_path(from, directory).into_owned()),
                None => Change::Edited,
            },
        }
    }
}

/// How many of `files` an exchange draws a card for.
fn shown(files: usize, unfolded: bool) -> usize {
    let cards = if unfolded { UNFOLDED_CARDS } else { CARDS };
    if files > cards + 1 { cards } else { files }
}

impl CachedItem {
    /// How far its changes' previews have come for the reader's `theme`:
    /// how many were read, and how many styled in it. A card drawn from them
    /// is drawn again as either grows, so a row showing one hashes this.
    pub(super) fn edit_previews(&self, theme: SyntaxTheme) -> (usize, usize) {
        self.edits.iter().fold((0, 0), |(read, styled), slot| {
            (
                read + usize::from(slot.get().is_some()),
                styled + usize::from(slot.is_styled(theme)),
            )
        })
    }
}

impl Runtime {
    /// The edits that worked among `turn`'s steps, in the order they were
    /// made.
    fn turn_changes<'s>(&'s self, turn: &'s turn::Turn) -> impl Iterator<Item = Edit<'s>> + 's {
        turn.steps.iter().filter_map(move |placed| {
            let item = self.snapshot.items.get(placed.index)?;
            let ItemContent::Changes {
                changes,
                status: ToolStatus::Succeeded,
            } = &item.content
            else {
                return None;
            };
            if changes.is_empty() {
                return None;
            }
            let cached = self
                .cache
                .get(row_cache_key(&self.parent_cache_keys, item))
                .filter(|cached| {
                    cached
                        .item
                        .as_ref()
                        .is_some_and(|formed| Arc::ptr_eq(formed, item))
                        && cached.edits.len() == changes.len()
                });
            Some(Edit {
                index: placed.index,
                item,
                changes,
                cached,
            })
        })
    }

    pub(super) fn working_directory(&self) -> &Path {
        self.session.launch.recipe.working_directory.as_path()
    }

    /// The first 1-based line modified by `item_id` in `path`, when that edit
    /// item is in the loaded transcript and carries a unified diff header.
    pub(super) fn edit_first_line(&self, item_id: &str, path: &str) -> Option<u32> {
        let directory = self.working_directory();
        let wanted = turn::edited_file(path, directory);
        self.snapshot
            .items
            .iter()
            .find(|item| item.id == item_id)
            .and_then(|item| match &item.content {
                ItemContent::Changes { changes, .. } => changes.iter().find_map(|change| {
                    (turn::edited_file(&change.path, directory) == wanted)
                        .then(|| first_edited_line(&change.diff))
                        .flatten()
                }),
                _ => None,
            })
    }

    /// The control of `turn`'s `index`th card, counting every file its
    /// edits changed, whether or not that card is drawn.
    pub(super) fn turn_edit_control(&self, turn: &turn::Turn, index: usize) -> Option<String> {
        let edits: Vec<Edit<'_>> = self.turn_changes(turn).collect();
        let (tallies, _) = tally(&edits, self.working_directory());
        tallies
            .get(index)
            .map(|tally| card_control(&turn.key, tally.origin.0, tally.origin.1))
    }

    /// The control the keyboard moves to once `turn`'s cards are unfolded,
    /// or folded again when not: the first card that unfolding shows, or
    /// the control that shows them again.
    pub(super) fn edits_focus(&self, turn: &turn::Turn, unfolded: bool) -> Option<String> {
        if unfolded {
            self.turn_edit_control(turn, CARDS)
        } else {
            Some(more_control(&turn.key))
        }
    }

    /// Whether `turn` draws edit cards: whether a step of it edited a file.
    pub(super) fn turn_has_edits(&self, turn: &turn::Turn) -> bool {
        self.turn_changes(turn).next().is_some()
    }

    /// What the cards of `turn` draw from, for deciding when to draw them
    /// again: the edits' identities, not their patches, and whether the
    /// reader asked for all of them.
    pub(super) fn hash_turn_edits(&self, turn: &turn::Turn, hasher: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        for edit in self.turn_changes(turn) {
            (
                &edit.item.id,
                Arc::as_ptr(edit.item) as usize,
                edit.cached.map(|cached| cached.revision),
                // A patch read or styled in the background since.
                edit.cached
                    .map(|cached| cached.edit_previews(self.syntax_theme)),
            )
                .hash(hasher);
        }
        self.edits_unfolded.contains(&turn.key).hash(hasher);
        self.session.launch.recipe.working_directory.hash(hasher);
    }

    /// The first of `turn`'s items its cards draw from.
    pub(super) fn turn_edits_first(&self, turn: &turn::Turn) -> usize {
        self.turn_changes(turn)
            .next()
            .map_or(usize::MAX, |edit| edit.index)
    }

    /// Whether the reader asked for all of `turn`'s cards, where it has more
    /// than draw at first.
    fn unfolded(&self, turn: &turn::Turn, files: usize) -> bool {
        files > CARDS + 1 && self.edits_unfolded.contains(&turn.key)
    }

    /// About how tall `turn`'s cards are, from the patches already read,
    /// without reading any: a card none of whose patches was read yet is
    /// taken to show as many lines as a card can.
    pub(super) fn turn_edits_estimate(&self, turn: &turn::Turn) -> f32 {
        let edits: Vec<Edit<'_>> = self.turn_changes(turn).collect();
        if edits.is_empty() {
            return 0.0;
        }
        let (tallies, owners) = tally(&edits, self.working_directory());
        let unfolded = self.unfolded(turn, tallies.len());
        let shown = shown(tallies.len(), unfolded);
        // Each shown card's changed lines, how many of them it shows and
        // how many of those open a hunk, where all of its patches were read.
        let mut cards: Vec<Option<(u64, usize, usize)>> = vec![Some((0, 0, 0)); shown];
        let mut owner = owners.iter();
        for edit in &edits {
            for index in 0..edit.changes.len() {
                let at = *owner.next().expect("an owner for every change");
                let Some(card) = cards.get_mut(at) else {
                    continue;
                };
                *card = card
                    .zip(edit.read(index))
                    .map(|((changed, lines, opened), preview)| {
                        let taken = &preview.lines
                            [..preview.lines.len().min(edit_card::PREVIEW_LINES - lines)];
                        (
                            changed.saturating_add(preview.changed()),
                            lines + taken.len(),
                            opened + taken.iter().filter(|line| line.opens).count(),
                        )
                    });
            }
        }
        let directory = self.working_directory();
        let cards: f32 = cards
            .iter()
            .zip(&tallies)
            .map(|(card, tally)| match card {
                // A deleted file's card is its heading alone.
                _ if !tally.change(directory).shows_lines() => edit_card::estimate(0, 0, false),
                Some((changed, lines, opened)) => edit_card::estimate(
                    *lines,
                    opened.saturating_sub(1),
                    *changed > *lines as u64 || tally.patch_too_large,
                ),
                None => edit_card::estimate(edit_card::PREVIEW_LINES, 0, false),
            })
            .sum();
        let controls = usize::from(shown < tallies.len() || unfolded);
        let lines = controls + usize::from(changed_files(tallies.len()).is_some());
        cards
            + lines as f32 * view::timeline_row()
            + (shown + lines).saturating_sub(1) as f32 * step::GAP_S
    }

    /// `turn`'s cards: one for each file its edits changed, in the order it
    /// first changed them.
    pub(super) fn turn_edits(&self, turn: &turn::Turn) -> Edits {
        let edits: Vec<Edit<'_>> = self.turn_changes(turn).collect();
        let directory = self.working_directory();
        let (mut tallies, owners) = tally(&edits, directory);
        let unfolded = self.unfolded(turn, tallies.len());
        let shown = shown(tallies.len(), unfolded);
        let more = tallies.len() - shown;
        let mut owner = owners.iter();
        for edit in &edits {
            for index in 0..edit.changes.len() {
                let at = *owner.next().expect("an owner for every change");
                if at >= shown {
                    continue;
                }
                let tally = &mut tallies[at];
                let Some(preview) = edit.preview(index) else {
                    tally.pending = true;
                    continue;
                };
                tally.counts = tally.counts.zip(preview.counts).map(
                    |((added, removed), (more_added, more_removed))| {
                        (
                            added.saturating_add(more_added),
                            removed.saturating_add(more_removed),
                        )
                    },
                );
                tally.changed = tally.changed.saturating_add(preview.changed());
                let room = edit_card::PREVIEW_LINES.saturating_sub(tally.lines.len());
                if room > 0 && tally.change(directory).shows_lines() {
                    let styled = edit.styled(index, self.syntax_theme);
                    tally.lines.extend(
                        preview
                            .lines
                            .iter()
                            .take(room)
                            .enumerate()
                            .map(|(line, shown)| {
                                CardLine::new(shown.clone(), styled.as_ref(), line)
                            }),
                    );
                }
            }
        }
        let files = tallies
            .into_iter()
            .take(shown)
            .map(|tally| {
                let change = tally.change(directory);
                let (counts, mut lines, hidden) = if tally.pending {
                    // Shown whole once every patch is read, rather than
                    // growing a line at a time.
                    (None, Vec::new(), 0)
                } else if !change.shows_lines() {
                    // A deleted file's card is its heading alone.
                    (tally.counts, Vec::new(), 0)
                } else {
                    let hidden = tally.changed.saturating_sub(tally.lines.len() as u64);
                    (tally.counts, tally.lines, hidden)
                };
                edit_card::dedent(&mut lines);
                Card {
                    file: File {
                        path: turn::shown_path(tally.path, directory).into_owned(),
                        full_path: turn::full_path(tally.path, directory),
                        change,
                        counts,
                        lines,
                        hidden,
                        pending: tally.pending,
                        patch_too_large: tally.patch_too_large,
                    },
                    key: FileChangeKey {
                        source: FileChangeSource::Conversation,
                        path: tally.path.to_owned(),
                    },
                    item: tally.item.to_owned(),
                    control: card_control(&turn.key, tally.origin.0, tally.origin.1),
                }
            })
            .collect();
        Edits {
            files,
            more,
            unfolded,
        }
    }

    /// `turn`'s cards, as the row after its strip of steps.
    pub(super) fn turn_edits_view(&self, turn: &turn::Turn) -> Element<'static, Message> {
        let target = self.target;
        let Edits {
            files,
            more,
            unfolded,
        } = self.turn_edits(turn);
        let mut cards: Vec<Element<'static, Message>> = changed_files(files.len() + more)
            .map(|heading| {
                design::caption(heading)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into()
            })
            .into_iter()
            .collect();
        cards.extend(files.into_iter().map(
            |Card {
                 file,
                 key,
                 item,
                 control,
             }| {
                let id = card_control_id(target.card, &control);
                file.view(
                    Some(action(Action::OpenEdit(target, key, item, control))),
                    id,
                )
            },
        ));
        let files = |count: usize| if count == 1 { "file" } else { "files" };
        let mut controls: Vec<Element<'static, Message>> = Vec::new();
        if more > 0 && !unfolded {
            controls.push(
                crate::ui_controls::button::quiet(format!("{more} more {}", files(more)))
                    .compact()
                    .id(card_control_id(target.card, &more_control(&turn.key)))
                    .description("Shows a card for every file this exchange edited")
                    .on_press(action(Action::UnfoldEdits(target, turn.key.clone(), true)))
                    .into(),
            );
        }
        if unfolded {
            if more > 0 {
                controls.push(
                    crate::ui_controls::button::quiet(format!(
                        "Review {more} more {}",
                        files(more)
                    ))
                    .compact()
                    .description("Opens this folder's changes in an editor beside the chat")
                    .on_press(action(Action::ReviewTurnEdits(target)))
                    .into(),
                );
            }
            controls.push(
                crate::ui_controls::button::quiet("Show fewer files")
                    .compact()
                    .on_press(action(Action::UnfoldEdits(target, turn.key.clone(), false)))
                    .into(),
            );
        }
        if !controls.is_empty() {
            cards.push(
                widget::row::with_children(controls)
                    .spacing(space::S)
                    .align_y(Alignment::Center)
                    .into(),
            );
        }
        step::on_timeline_edge(
            widget::column::with_children(cards)
                .spacing(step::GAP_S)
                .width(Length::Fill)
                .into(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{FileChange, LineOrigin, Role};

    fn edit(id: &str, status: ToolStatus, changes: &[(&str, ChangeKind, &str)]) -> chat::Item {
        chat::Item {
            id: id.into(),
            role: Role::Assistant,
            content: ItemContent::Changes {
                changes: changes
                    .iter()
                    .map(|(path, kind, diff)| FileChange {
                        lines: LineOrigin::File,
                        path: (*path).into(),
                        kind: kind.clone(),
                        diff: (*diff).into(),
                        patch_too_large: false,
                    })
                    .collect(),
                status,
            },
            started_at: None,
            at: None,
        }
    }

    fn said(id: &str, role: Role, text: &str) -> chat::Item {
        chat::Item {
            id: id.into(),
            role,
            content: ItemContent::Text {
                text: text.into(),
                thinking: false,
                phase: chat::Phase::Final,
            },
            started_at: None,
            at: None,
        }
    }

    /// A runtime with `steps` between a prompt and an answer, prepared.
    fn exchange(steps: Vec<chat::Item>) -> Runtime {
        let mut items = vec![said("u1", Role::User, "Fix the race")];
        items.extend(steps);
        items.push(said("a1", Role::Assistant, "Done."));
        let (mut runtime, _handle) = super::super::tests::live_runtime(Provider::Claude, items);
        preparation::drain_fixture(&mut runtime);
        assert_eq!(runtime.turns.len(), 1);
        runtime
    }

    #[test]
    fn an_exchange_draws_a_card_for_each_file_its_edits_changed() {
        let runtime = exchange(vec![
            edit(
                "e1",
                ToolStatus::Succeeded,
                &[(
                    "/project/src/auth.rs",
                    ChangeKind::Updated,
                    "@@ -1,2 +1,2 @@\n-let token = read();\n+let slot = lock();\n ctx\n",
                )],
            ),
            edit(
                "e2",
                ToolStatus::Succeeded,
                &[
                    (
                        "src/new.rs",
                        ChangeKind::Added,
                        "@@ -0,0 +1,3 @@\n+one\n+two\n+three\n",
                    ),
                    (
                        "/project/src/auth.rs",
                        ChangeKind::Updated,
                        "@@ -9 +9,3 @@\n ctx\n+a\n+b\n",
                    ),
                ],
            ),
            // What failed changed nothing to show.
            edit(
                "e3",
                ToolStatus::Failed,
                &[(
                    "src/failed.rs",
                    ChangeKind::Updated,
                    "@@ -1 +1 @@\n-a\n+b\n",
                )],
            ),
            edit(
                "e4",
                ToolStatus::Succeeded,
                &[("src/old.rs", ChangeKind::Deleted, "@@ -1 +0,0 @@\n-gone\n")],
            ),
        ]);
        let turn = &runtime.turns[0];
        assert_eq!(
            runtime.turn_row_count(turn),
            4,
            "the prompt, the strip, its cards and the answer"
        );
        let Edits { files, more, .. } = runtime.turn_edits(turn);
        assert_eq!(more, 0);
        let shown: Vec<_> = files
            .iter()
            .map(
                |Card {
                     file, key, item, ..
                 }| {
                    (
                        file.path.as_str(),
                        file.change.clone(),
                        file.counts,
                        key.path.as_str(),
                        item.as_str(),
                    )
                },
            )
            .collect();
        assert_eq!(
            shown,
            [
                (
                    "src/auth.rs",
                    Change::Edited,
                    Some((3, 1)),
                    "/project/src/auth.rs",
                    "e1"
                ),
                (
                    "src/new.rs",
                    Change::Added,
                    Some((3, 0)),
                    "src/new.rs",
                    "e2"
                ),
                (
                    "src/old.rs",
                    Change::Deleted,
                    Some((0, 1)),
                    "src/old.rs",
                    "e4"
                ),
            ]
        );
        let auth = &files[0].file;
        assert_eq!(
            auth.lines
                .iter()
                .map(|line| (line.line.added, line.text()))
                .collect::<Vec<_>>(),
            [
                (false, "let token = read();"),
                (true, "let slot = lock();"),
                (true, "a"),
                (true, "b")
            ],
            "the first changed lines of both edits, in order"
        );
        assert_eq!(auth.hidden, 0);
        let deleted = &files[2].file;
        assert!(
            deleted.lines.is_empty() && deleted.hidden == 0,
            "a deleted file's card says so, without its lines"
        );
        assert!(runtime.turn_edits_estimate(turn) > 0.0);
    }

    #[test]
    fn the_cards_are_headed_by_how_many_files_changed() {
        assert_eq!(super::changed_files(1), None);
        assert_eq!(super::changed_files(20).unwrap(), "20 changed files");
    }

    #[test]
    fn files_past_the_cards_are_counted_until_the_reader_asks_for_them() {
        let runtime = |count: usize| {
            let paths: Vec<String> = (0..count).map(|at| format!("src/f{at}.rs")).collect();
            let changes: Vec<_> = paths
                .iter()
                .map(|path| (path.as_str(), ChangeKind::Updated, "@@ -1 +1 @@\n-a\n+b\n"))
                .collect();
            exchange(vec![edit("e1", ToolStatus::Succeeded, &changes)])
        };
        let shown = |runtime: &Runtime| {
            let edits = runtime.turn_edits(&runtime.turns[0]);
            (edits.files.len(), edits.more, edits.unfolded)
        };
        assert_eq!(
            shown(&runtime(4)),
            (4, 0, false),
            "one more file is drawn, not counted"
        );
        let mut five = runtime(5);
        assert_eq!(shown(&five), (3, 2, false));
        let folded = five.turn_edits_estimate(&five.turns[0]);
        let key = five.turns[0].key.clone();
        five.edits_unfolded.edit().insert(key.clone());
        assert_eq!(shown(&five), (5, 0, true));
        assert!(five.turn_edits_estimate(&five.turns[0]) > folded);

        let mut many = runtime(UNFOLDED_CARDS + 7);
        many.edits_unfolded.edit().insert(many.turns[0].key.clone());
        assert_eq!(
            shown(&many),
            (UNFOLDED_CARDS, 7, true),
            "past a screenful, the rest are the list's"
        );

        // A reader's choice for an exchange with few files changes nothing.
        let mut few = runtime(2);
        few.edits_unfolded.edit().insert(few.turns[0].key.clone());
        assert_eq!(shown(&few), (2, 0, false));
    }

    #[test]
    fn an_exchange_without_successful_edits_draws_no_cards() {
        let runtime = exchange(vec![
            edit(
                "e1",
                ToolStatus::Failed,
                &[("src/a.rs", ChangeKind::Updated, "@@ -1 +1 @@\n-a\n+b\n")],
            ),
            edit("e2", ToolStatus::Succeeded, &[]),
        ]);
        let turn = &runtime.turns[0];
        assert!(!runtime.turn_has_edits(turn));
        assert_eq!(runtime.turn_edits_estimate(turn), 0.0);
    }

    #[test]
    fn a_file_moved_and_edited_is_one_card_and_one_added_and_deleted_says_so() {
        let runtime = exchange(vec![
            edit(
                "e1",
                ToolStatus::Succeeded,
                &[("src/old.rs", ChangeKind::Updated, "@@ -1 +1 @@\n-a\n+b\n")],
            ),
            edit(
                "e2",
                ToolStatus::Succeeded,
                &[(
                    "src/new.rs",
                    ChangeKind::Renamed {
                        from: "src/old.rs".into(),
                    },
                    "@@ -2 +2 @@\n-c\n+d\n",
                )],
            ),
            edit(
                "e3",
                ToolStatus::Succeeded,
                &[("src/scratch.rs", ChangeKind::Added, "@@ -0,0 +1 @@\n+x\n")],
            ),
            edit(
                "e4",
                ToolStatus::Succeeded,
                &[("src/scratch.rs", ChangeKind::Deleted, "@@ -1 +0,0 @@\n-x\n")],
            ),
        ]);
        let Edits { files, .. } = runtime.turn_edits(&runtime.turns[0]);
        let shown: Vec<_> = files
            .iter()
            .map(
                |Card {
                     file, key, item, ..
                 }| {
                    (
                        file.path.as_str(),
                        file.change.clone(),
                        file.counts,
                        key.path.as_str(),
                        item.as_str(),
                    )
                },
            )
            .collect();
        assert_eq!(
            shown,
            [
                (
                    "src/new.rs",
                    Change::Renamed("src/old.rs".into()),
                    Some((2, 2)),
                    "src/new.rs",
                    "e2"
                ),
                (
                    "src/scratch.rs",
                    Change::Discarded,
                    Some((1, 1)),
                    "src/scratch.rs",
                    "e3"
                ),
            ]
        );
        let turn = &runtime.turns[0];
        assert_eq!(
            files[0].control,
            card_control(&turn.key, "e1", 0),
            "the moved card is the control it was before it moved"
        );
    }

    #[test]
    fn a_file_named_in_full_and_relative_to_the_folder_is_one_card() {
        let runtime = exchange(vec![
            edit(
                "e1",
                ToolStatus::Succeeded,
                &[(
                    "src/deliver.rs",
                    ChangeKind::Updated,
                    "@@ -1 +1 @@\n-        let a = 1;\n+        let a = 2;\n",
                )],
            ),
            edit(
                "e2",
                ToolStatus::Succeeded,
                &[(
                    "/project/./src/deliver.rs",
                    ChangeKind::Updated,
                    "@@ -40 +40 @@\n-const RETRIES: u32 = 1;\n+const RETRIES: u32 = 3;\n",
                )],
            ),
            edit(
                "e3",
                ToolStatus::Succeeded,
                &[(
                    "/project/src/moved.rs",
                    ChangeKind::Renamed {
                        from: "src/old.rs".into(),
                    },
                    "@@ -1 +1 @@\n-a\n+b\n",
                )],
            ),
            edit(
                "e4",
                ToolStatus::Succeeded,
                &[("src/moved.rs", ChangeKind::Updated, "@@ -9 +9 @@\n-c\n+d\n")],
            ),
        ]);
        assert_eq!(
            runtime.turns[0].summary, "Edited 2 files",
            "the strip counts the files the cards show"
        );
        let Edits { files, .. } = runtime.turn_edits(&runtime.turns[0]);
        let shown: Vec<_> = files
            .iter()
            .map(
                |Card {
                     file, key, item, ..
                 }| {
                    (
                        file.path.as_str(),
                        file.counts,
                        key.path.as_str(),
                        item.as_str(),
                    )
                },
            )
            .collect();
        assert_eq!(
            shown,
            [
                ("src/deliver.rs", Some((2, 2)), "src/deliver.rs", "e1"),
                ("src/moved.rs", Some((2, 2)), "/project/src/moved.rs", "e3"),
            ]
        );
        let deliver = &files[0].file;
        assert_eq!(
            deliver
                .lines
                .iter()
                .map(|line| (line.line.opens, line.text()))
                .collect::<Vec<_>>(),
            [
                (true, "let a = 1;"),
                (false, "let a = 2;"),
                (true, "const RETRIES: u32 = 1;"),
                (false, "const RETRIES: u32 = 3;"),
            ],
            "each edit set apart and dedented by itself"
        );
    }

    #[test]
    fn unfolding_keeps_the_keyboard_among_the_cards() {
        let changes: Vec<String> = (0..6).map(|at| format!("src/f{at}.rs")).collect();
        let runtime = exchange(vec![edit(
            "e1",
            ToolStatus::Succeeded,
            &changes
                .iter()
                .map(|path| (path.as_str(), ChangeKind::Updated, "@@ -1 +1 @@\n-a\n+b\n"))
                .collect::<Vec<_>>(),
        )]);
        let turn = &runtime.turns[0];
        assert_eq!(
            runtime.edits_focus(turn, true),
            Some(card_control(&turn.key, "e1", 3)),
            "the first card unfolding shows"
        );
        assert_eq!(
            runtime.edits_focus(turn, false),
            Some(more_control(&turn.key))
        );
    }

    #[test]
    fn a_large_patch_keeps_its_cards_room_until_it_is_read() {
        let large = format!(
            "@@ -0,0 +1,{0} @@\n{1}",
            4096,
            "+line of a generated file\n".repeat(4096)
        );
        let runtime = exchange(vec![edit(
            "e1",
            ToolStatus::Succeeded,
            &[("src/generated.rs", ChangeKind::Added, &large)],
        )]);
        let turn = &runtime.turns[0];
        let retained = || {
            let item = &runtime.snapshot.items[turn.steps[0].index];
            runtime
                .cache
                .get(row_cache_key(&runtime.parent_cache_keys, item))
                .expect("the edit's presentation")
                .retained_bytes()
        };
        let unread = retained();
        let card = || runtime.turn_edits(turn).files.remove(0).file;
        let mut file = card();
        let asked = std::time::Instant::now();
        while file.pending {
            assert!(file.counts.is_none() && file.lines.is_empty());
            assert!(asked.elapsed().as_secs() < 10, "the reader reads the patch");
            std::thread::sleep(std::time::Duration::from_millis(5));
            file = card();
        }
        assert_eq!(file.counts, Some((4096, 0)));
        assert_eq!(file.lines.len(), edit_card::PREVIEW_LINES);
        assert!(
            retained() > unread,
            "a preview kept counts toward the cache's budget"
        );
    }

    #[test]
    fn a_card_is_drawn_again_once_its_lines_are_styled() {
        let runtime = exchange(vec![edit(
            "e1",
            ToolStatus::Succeeded,
            &[(
                "src/a.rs",
                ChangeKind::Updated,
                "@@ -1 +1 @@\n-let a = 1;\n+let a = 2;\n",
            )],
        )]);
        let turn = &runtime.turns[0];
        let item = &runtime.snapshot.items[turn.steps[0].index];
        let cached = runtime
            .cache
            .get(row_cache_key(&runtime.parent_cache_keys, item))
            .expect("the edit's presentation");
        let hash = || {
            let mut hasher = crate::fingerprint::hasher();
            runtime.hash_turn_edits(turn, &mut hasher);
            std::hash::Hasher::finish(&hasher)
        };
        assert_eq!(cached.edit_previews(runtime.syntax_theme), (0, 0));
        let unread = hash();
        let asked = std::time::Instant::now();
        // Drawing the card asks for its patch to be read, then styled.
        while cached.edit_previews(runtime.syntax_theme) != (1, 1) {
            runtime.turn_edits(turn);
            assert!(
                asked.elapsed().as_secs() < 10,
                "the reader styles the lines"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(runtime.turn_edits(turn).files[0].file.lines.len(), 2);
        assert_ne!(hash(), unread, "the row showing the card is built again");
    }

    #[test]
    fn patches_are_read_once_for_the_cards_drawn_and_never_to_estimate_them() {
        let runtime = exchange(vec![edit(
            "e1",
            ToolStatus::Succeeded,
            &[
                ("src/a.rs", ChangeKind::Updated, "@@ -1 +1 @@\n-a\n+b\n"),
                ("src/b.rs", ChangeKind::Updated, "@@ -1 +1 @@\n-a\n+b\n"),
                ("src/c.rs", ChangeKind::Updated, "@@ -1 +1 @@\n-a\n+b\n"),
                ("src/d.rs", ChangeKind::Updated, "@@ -1 +1 @@\n-a\n+b\n"),
                ("src/e.rs", ChangeKind::Updated, "@@ -1 +1 @@\n-a\n+b\n"),
            ],
        )]);
        let turn = &runtime.turns[0];
        let read = || {
            let item = &runtime.snapshot.items[turn.steps[0].index];
            let cached = runtime
                .cache
                .get(row_cache_key(&runtime.parent_cache_keys, item))
                .expect("the edit's presentation");
            cached
                .edits
                .iter()
                .map(|preview| preview.get().is_some())
                .collect::<Vec<_>>()
        };
        let guessed = runtime.turn_edits_estimate(turn);
        assert_eq!(read(), [false; 5], "an estimate reads nothing");
        runtime.turn_edits(turn);
        assert_eq!(
            read(),
            [true, true, true, false, false],
            "only the cards drawn"
        );
        let measured = runtime.turn_edits_estimate(turn);
        assert!(
            measured < guessed,
            "a card of two lines, once read, is estimated as that"
        );
    }

    #[test]
    fn first_edited_line_and_lexical_path_normalize_edit_targets() {
        assert_eq!(
            first_edited_line("@@ -10,4 +42,5 @@\n ctx1\n ctx2\n+added\n"),
            Some(44)
        );
        assert_eq!(
            first_edited_line("@@ -1,2 +1,1 @@\n-removed\n ctx\n"),
            Some(1)
        );
        assert_eq!(first_edited_line("no hunk header"), None);
        assert_eq!(
            normalize_lexical_path(Path::new("/repo/work"), "./src/../src/app.rs"),
            PathBuf::from("/repo/work/src/app.rs")
        );
        assert_eq!(
            normalize_lexical_path(Path::new("/repo/work"), "/other/dir/./file.rs"),
            PathBuf::from("/other/dir/file.rs")
        );
    }

    #[test]
    fn oversized_patch_distinguishes_card_and_estimate_from_empty_patch() {
        let empty_only = edit(
            "e-huge",
            ToolStatus::Succeeded,
            &[
                ("src/huge.rs", ChangeKind::Updated, ""),
                ("src/empty.rs", ChangeKind::Updated, ""),
            ],
        );
        let mut oversized = empty_only.clone();
        if let ItemContent::Changes { changes, .. } = &mut oversized.content {
            changes[0].patch_too_large = true;
        }
        assert_ne!(
            super::ChangeToken::of(&empty_only.content),
            super::ChangeToken::of(&oversized.content),
            "ChangeToken must distinguish an oversized omitted patch from an empty patch"
        );
        let runtime = exchange(vec![oversized]);
        let turn = &runtime.turns[0];
        let edits = runtime.turn_edits(turn);
        assert_eq!(edits.files.len(), 2);
        assert!(edits.files[0].file.patch_too_large);
        assert!(!edits.files[1].file.patch_too_large);
        assert!(
            edits.files[0]
                .file
                .name()
                .contains("Patch too large to show")
        );
        assert!(
            !edits.files[1]
                .file
                .name()
                .contains("Patch too large to show")
        );
        // Estimate includes the footer caption for the oversized card and 0
        // body lines for the empty-patch card.
        assert_eq!(
            runtime.turn_edits_estimate(turn),
            view::timeline_row()
                + edit_card::estimate(0, 0, true)
                + edit_card::estimate(0, 0, false)
                + 2.0 * step::GAP_S
        );
    }

    #[test]
    fn edit_cards_carry_full_absolute_paths_for_shortened_and_relative_edits() {
        let runtime = exchange(vec![edit(
            "e1",
            ToolStatus::Succeeded,
            &[
                (
                    "/project/src/auth.rs",
                    ChangeKind::Updated,
                    "@@ -1 +1 @@\n-a\n+b\n",
                ),
                ("src/new.rs", ChangeKind::Added, "@@ -0,0 +1 @@\n+x\n"),
                (
                    "/etc/hosts",
                    ChangeKind::Updated,
                    "@@ -1 +1 @@\n-old\n+new\n",
                ),
            ],
        )]);
        let Edits { files, .. } = runtime.turn_edits(&runtime.turns[0]);
        let paths: Vec<_> = files
            .iter()
            .map(|card| (card.file.path.as_str(), card.file.full_path.as_deref()))
            .collect();
        assert_eq!(
            paths,
            [
                ("src/auth.rs", Some("/project/src/auth.rs")),
                ("src/new.rs", Some("/project/src/new.rs")),
                ("/etc/hosts", Some("/etc/hosts")),
            ]
        );
    }
}

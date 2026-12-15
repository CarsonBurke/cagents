//! The files an exchange edited, as cards under its strip of steps.
//!
//! The strip says how many files the agent edited; the cards say which, how
//! much each changed and how, in the first lines that changed, so a reader
//! can follow the work without opening every step. Each card opens that
//! file's edits where the conversation's changes are reviewed.
//!
//! Whether an exchange has cards, and which files they are, is read from
//! the transcript alone. A patch is read only for a card that is drawn, once
//! (see [`CachedItem`]'s `edits`), and only as far as its first lines.

use super::edit_card::{self, Change, File, Preview};
use super::*;
use crate::chat::{ChangeKind, FileChange, FileChangeKey, FileChangeSource, ToolStatus};
use std::borrow::Cow;

/// How many files an exchange draws a card for; past one more than this,
/// the rest are counted under them until the reader asks for them.
const CARDS: usize = 3;
/// How many it draws when the reader asked for all of them. Past one more
/// than this, the rest are left to the conversation's list of changed files.
const UNFOLDED_CARDS: usize = 24;

/// The cards an exchange draws.
pub(super) struct Edits {
    /// Each file's card, with what pressing it opens: the file's edits in
    /// the conversation, at the first one this exchange made.
    pub(super) files: Vec<(File, FileChangeKey, String)>,
    /// The files edited past those.
    pub(super) more: usize,
    /// Whether the reader asked for every card.
    pub(super) unfolded: bool,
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
    /// What its card shows of its `index`th change: read once and kept,
    /// or, while the item has no presentation of its own yet, read now.
    fn preview(&self, index: usize) -> Cow<'_, Preview> {
        match self.cached.and_then(|cached| cached.edits.get(index)) {
            Some(kept) => {
                Cow::Borrowed(kept.get_or_init(|| Preview::read(&self.changes[index].diff)))
            }
            None => Cow::Owned(Preview::read(&self.changes[index].diff)),
        }
    }

    /// The same, where it was already read.
    fn read(&self, index: usize) -> Option<&Preview> {
        self.cached?.edits.get(index)?.get()
    }
}

/// One file as an exchange's edits add up.
struct Tally<'a> {
    /// Where the file is now.
    path: &'a str,
    /// Where it was before the exchange moved it.
    from: Option<&'a str>,
    /// The first edit the exchange made to it.
    item: &'a str,
    first: &'a ChangeKind,
    last: &'a ChangeKind,
    counts: Option<(u64, u64)>,
    lines: Vec<edit_card::Line>,
    /// Changed lines its edits have.
    changed: u64,
}

/// The files `edits` changed, in the order they were first changed, and
/// for each change the file it is part of. A file moved by an edit is the
/// same file before and after.
fn tally<'a>(edits: &[Edit<'a>]) -> (Vec<Tally<'a>>, Vec<usize>) {
    let mut tallies: Vec<Tally<'a>> = Vec::new();
    let mut files: HashMap<&'a str, usize> = HashMap::new();
    let mut owners = Vec::new();
    for edit in edits {
        for change in edit.changes {
            let moved = match &change.kind {
                ChangeKind::Renamed { from } => files.get(from.as_str()).copied(),
                _ => None,
            };
            let at = match files.get(change.path.as_str()).copied().or(moved) {
                Some(at) => at,
                None => {
                    tallies.push(Tally {
                        path: &change.path,
                        from: None,
                        item: &edit.item.id,
                        first: &change.kind,
                        last: &change.kind,
                        counts: Some((0, 0)),
                        lines: Vec::new(),
                        changed: 0,
                    });
                    tallies.len() - 1
                }
            };
            let tally = &mut tallies[at];
            if let ChangeKind::Renamed { from } = &change.kind {
                tally.from.get_or_insert(from);
                if tally.path != change.path {
                    files.remove(tally.path);
                    tally.path = &change.path;
                    // Its edits are listed where it is now, from this one.
                    tally.item = &edit.item.id;
                }
            }
            files.insert(&change.path, at);
            tally.last = &change.kind;
            owners.push(at);
        }
    }
    (tallies, owners)
}

/// How many of `files` an exchange draws a card for.
fn shown(files: usize, unfolded: bool) -> usize {
    let cards = if unfolded { UNFOLDED_CARDS } else { CARDS };
    if files > cards + 1 { cards } else { files }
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
        let (tallies, owners) = tally(&edits);
        let unfolded = self.unfolded(turn, tallies.len());
        let shown = shown(tallies.len(), unfolded);
        // Each shown card's changed lines, and how many of them it shows,
        // where all of its patches were read.
        let mut cards: Vec<Option<(u64, usize)>> = vec![Some((0, 0)); shown];
        let mut owner = owners.iter();
        for edit in &edits {
            for index in 0..edit.changes.len() {
                let at = *owner.next().expect("an owner for every change");
                let Some(card) = cards.get_mut(at) else {
                    continue;
                };
                *card = card
                    .zip(edit.read(index))
                    .map(|((changed, lines), preview)| {
                        (
                            changed.saturating_add(preview.changed()),
                            (lines + preview.lines.len()).min(edit_card::PREVIEW_LINES),
                        )
                    });
            }
        }
        let cards: f32 = cards
            .iter()
            .map(|card| {
                edit_card::estimate(match card {
                    Some((changed, lines)) => lines + usize::from(*changed > *lines as u64),
                    None => edit_card::PREVIEW_LINES,
                })
            })
            .sum();
        let controls = usize::from(shown < tallies.len() || unfolded);
        let rows = shown + controls;
        cards + controls as f32 * view::TIMELINE_ROW + rows.saturating_sub(1) as f32 * step::GAP_S
    }

    /// `turn`'s cards: one for each file its edits changed, in the order it
    /// first changed them.
    pub(super) fn turn_edits(&self, turn: &turn::Turn) -> Edits {
        let edits: Vec<Edit<'_>> = self.turn_changes(turn).collect();
        let (mut tallies, owners) = tally(&edits);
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
                let preview = edit.preview(index);
                let tally = &mut tallies[at];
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
                tally.lines.extend(preview.lines.iter().take(room).cloned());
            }
        }
        let directory = self.session.launch.recipe.working_directory.as_path();
        let files = tallies
            .into_iter()
            .take(shown)
            .map(|tally| {
                let change = match (tally.first, tally.last) {
                    (ChangeKind::Added, ChangeKind::Deleted) => Change::Discarded,
                    (_, ChangeKind::Deleted) => Change::Deleted,
                    (ChangeKind::Added, _) => Change::Added,
                    _ => match tally.from {
                        Some(from) => {
                            Change::Renamed(turn::shown_path(from, directory).into_owned())
                        }
                        None => Change::Edited,
                    },
                };
                let hidden = tally.changed.saturating_sub(tally.lines.len() as u64);
                let mut lines = tally.lines;
                edit_card::dedent(&mut lines);
                (
                    File {
                        path: turn::shown_path(tally.path, directory).into_owned(),
                        change,
                        counts: tally.counts,
                        lines,
                        hidden,
                    },
                    FileChangeKey {
                        source: FileChangeSource::Conversation,
                        path: tally.path.to_owned(),
                    },
                    tally.item.to_owned(),
                )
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
        let mut cards: Vec<Element<'static, Message>> = files
            .into_iter()
            .map(|(file, key, item)| file.view(Some(action(Action::OpenEdit(target, key, item)))))
            .collect();
        let files = |count: usize| if count == 1 { "file" } else { "files" };
        let mut controls: Vec<Element<'static, Message>> = Vec::new();
        if more > 0 && !unfolded {
            controls.push(
                crate::ui_controls::button::quiet(format!("{more} more {}", files(more)))
                    .compact()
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
                    .description("Opens every file this conversation changed")
                    .on_press(action(Action::ChangesPicker(target, true)))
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
            .map(|(file, key, item)| {
                (
                    file.path.as_str(),
                    file.change.clone(),
                    file.counts,
                    key.path.as_str(),
                    item.as_str(),
                )
            })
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
        let auth = &files[0].0;
        assert_eq!(
            auth.lines
                .iter()
                .map(|line| (line.added, &*line.text))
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
        assert!(runtime.turn_edits_estimate(turn) > 0.0);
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
        five.edits_unfolded.insert(key.clone());
        assert_eq!(shown(&five), (5, 0, true));
        assert!(five.turn_edits_estimate(&five.turns[0]) > folded);

        let mut many = runtime(UNFOLDED_CARDS + 7);
        many.edits_unfolded.insert(many.turns[0].key.clone());
        assert_eq!(
            shown(&many),
            (UNFOLDED_CARDS, 7, true),
            "past a screenful, the rest are the list's"
        );

        // A reader's choice for an exchange with few files changes nothing.
        let mut few = runtime(2);
        few.edits_unfolded.insert(few.turns[0].key.clone());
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
            .map(|(file, key, item)| {
                (
                    file.path.as_str(),
                    file.change.clone(),
                    file.counts,
                    key.path.as_str(),
                    item.as_str(),
                )
            })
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
}

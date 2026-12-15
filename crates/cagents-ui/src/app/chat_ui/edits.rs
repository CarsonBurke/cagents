//! The files an exchange edited, as cards under its strip of steps.
//!
//! The strip says how many files the agent edited; the cards say which, how
//! much each changed and how, in the first lines that changed, so a reader
//! can follow the work without opening every step. Each card opens that
//! file's edits where the conversation's changes are reviewed.

use super::edit_card::{self, Change, File};
use super::*;
use crate::chat::{ChangeKind, FileChangeKey, FileChangeSource, ToolStatus};

/// How many files an exchange draws a card for; past one more than this,
/// the rest are counted under them.
const CARDS: usize = 3;

/// The cards an exchange draws.
pub(super) struct Edits {
    /// Each file's card, with what pressing it opens: the file's edits in
    /// the conversation, at the first one this exchange made.
    pub(super) files: Vec<(File, FileChangeKey, String)>,
    /// The files edited past those.
    pub(super) more: usize,
}

/// One file as an exchange's edits add up, before it is drawn.
struct Tally<'a> {
    path: &'a str,
    item: &'a str,
    first: &'a ChangeKind,
    last: &'a ChangeKind,
    renamed: Option<&'a str>,
    counts: Option<(u32, u32)>,
    lines: Vec<edit_card::Line>,
    /// Changed lines its edits have, where they could be counted.
    changed: u32,
}

impl Runtime {
    /// The edits that worked among `turn`'s steps, each with its patches'
    /// previews, in the order they were made.
    fn turn_changes<'s>(
        &'s self,
        turn: &'s turn::Turn,
    ) -> impl Iterator<Item = (&'s chat::Item, &'s [chat::FileChange], &'s CachedItem)> + 's {
        turn.steps.iter().filter_map(move |placed| {
            let item = self.snapshot.items.get(placed.index)?;
            let ItemContent::Changes {
                changes,
                status: ToolStatus::Succeeded,
            } = &item.content
            else {
                return None;
            };
            let cached = self
                .cache
                .get(row_cache_key(&self.parent_cache_keys, item))?;
            (cached.edits.len() == changes.len()).then_some((&**item, changes.as_slice(), cached))
        })
    }

    /// Whether `turn` draws edit cards: whether a step of it edited a file.
    pub(super) fn turn_has_edits(&self, turn: &turn::Turn) -> bool {
        self.turn_changes(turn)
            .any(|(_, changes, _)| !changes.is_empty())
    }

    /// What the cards of `turn` draw from, for deciding when to draw them
    /// again: the edits' identities and presentations, not their patches.
    pub(super) fn hash_turn_edits(&self, turn: &turn::Turn, hasher: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        for (item, _, cached) in self.turn_changes(turn) {
            (&item.id, cached.revision).hash(hasher);
        }
        self.session.launch.recipe.working_directory.hash(hasher);
    }

    /// The first of `turn`'s items its cards draw from.
    pub(super) fn turn_edits_first(&self, turn: &turn::Turn) -> usize {
        turn.steps
            .iter()
            .find(|placed| {
                self.snapshot.items.get(placed.index).is_some_and(|item| {
                    matches!(
                        &item.content,
                        ItemContent::Changes { changes, status: ToolStatus::Succeeded }
                            if !changes.is_empty()
                    )
                })
            })
            .map_or(usize::MAX, |placed| placed.index)
    }

    /// About how tall `turn`'s cards are, from their previews alone.
    pub(super) fn turn_edits_estimate(&self, turn: &turn::Turn) -> f32 {
        let mut paths: Vec<&str> = Vec::new();
        let mut height = 0.0;
        for (_, changes, cached) in self.turn_changes(turn) {
            for (change, preview) in changes.iter().zip(cached.edits.iter()) {
                if paths.contains(&change.path.as_str()) {
                    continue;
                }
                paths.push(&change.path);
                if paths.len() <= CARDS + 1 {
                    let lines = preview.lines.len() + usize::from(preview.hidden() > 0);
                    height += edit_card::estimate(lines) + step::GAP_S;
                }
            }
        }
        if paths.len() > CARDS + 1 {
            height += view::TIMELINE_ROW;
        }
        height
    }

    /// `turn`'s cards: one for each file its edits changed, in the order it
    /// first changed them.
    pub(super) fn turn_edits(&self, turn: &turn::Turn) -> Edits {
        let mut tallies: Vec<Tally<'_>> = Vec::new();
        for (item, changes, cached) in self.turn_changes(turn) {
            for (change, preview) in changes.iter().zip(cached.edits.iter()) {
                let tally = match tallies.iter().position(|tally| tally.path == change.path) {
                    Some(at) => &mut tallies[at],
                    None => {
                        tallies.push(Tally {
                            path: &change.path,
                            item: &item.id,
                            first: &change.kind,
                            last: &change.kind,
                            renamed: None,
                            counts: Some((0, 0)),
                            lines: Vec::new(),
                            changed: 0,
                        });
                        tallies.last_mut().expect("just pushed")
                    }
                };
                tally.last = &change.kind;
                if let ChangeKind::Renamed { from } = &change.kind {
                    tally.renamed.get_or_insert(from);
                }
                tally.counts = tally.counts.zip(preview.counts).map(
                    |((added, removed), (more_added, more_removed))| {
                        (
                            added.saturating_add(more_added),
                            removed.saturating_add(more_removed),
                        )
                    },
                );
                tally.changed = tally
                    .changed
                    .saturating_add(preview.hidden())
                    .saturating_add(preview.lines.len() as u32);
                let room = edit_card::PREVIEW_LINES.saturating_sub(tally.lines.len());
                tally.lines.extend(preview.lines.iter().take(room).cloned());
            }
        }
        let shown = if tallies.len() > CARDS + 1 {
            CARDS
        } else {
            tallies.len()
        };
        let more = tallies.len() - shown;
        let directory = self.session.launch.recipe.working_directory.as_path();
        let files = tallies
            .into_iter()
            .take(shown)
            .map(|tally| {
                let change = match (tally.first, tally.last) {
                    (_, ChangeKind::Deleted) => Change::Deleted,
                    (ChangeKind::Added, _) => Change::Added,
                    _ => match tally.renamed {
                        Some(from) => {
                            Change::Renamed(turn::shown_path(from, directory).into_owned())
                        }
                        None => Change::Edited,
                    },
                };
                let hidden = tally.changed.saturating_sub(tally.lines.len() as u32);
                (
                    File {
                        path: turn::shown_path(tally.path, directory).into_owned(),
                        change,
                        counts: tally.counts,
                        lines: tally.lines,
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
        Edits { files, more }
    }

    /// `turn`'s cards, as the row after its strip of steps.
    pub(super) fn turn_edits_view(&self, turn: &turn::Turn) -> Element<'static, Message> {
        let target = self.target;
        let Edits { files, more } = self.turn_edits(turn);
        let mut cards: Vec<Element<'static, Message>> = files
            .into_iter()
            .map(|(file, key, item)| file.view(Some(action(Action::OpenEdit(target, key, item)))))
            .collect();
        if more > 0 {
            cards.push(
                crate::ui_controls::button::quiet(format!(
                    "{more} more {}",
                    if more == 1 { "file" } else { "files" }
                ))
                .compact()
                .description("Opens every file this conversation changed")
                .on_press(action(Action::ChangesPicker(target, true)))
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
                    ("src/new.rs", ChangeKind::Added, "one\ntwo\nthree\n"),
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
                &[("src/old.rs", ChangeKind::Deleted, "gone\n")],
            ),
        ]);
        let turn = &runtime.turns[0];
        assert_eq!(
            runtime.turn_row_count(turn),
            4,
            "the prompt, the strip, its cards and the answer"
        );
        let Edits { files, more } = runtime.turn_edits(turn);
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
    fn files_past_the_cards_are_counted_and_an_exchange_without_edits_draws_none() {
        let files = |count: usize| {
            let paths: Vec<String> = (0..count).map(|at| format!("src/f{at}.rs")).collect();
            let changes: Vec<_> = paths
                .iter()
                .map(|path| (path.as_str(), ChangeKind::Updated, "@@ -1 +1 @@\n-a\n+b\n"))
                .collect();
            let runtime = exchange(vec![edit("e1", ToolStatus::Succeeded, &changes)]);
            let edits = runtime.turn_edits(&runtime.turns[0]);
            (edits.files.len(), edits.more)
        };
        assert_eq!(files(4), (4, 0), "one more file is drawn, not counted");
        assert_eq!(files(5), (3, 2));

        let runtime = exchange(vec![edit(
            "e1",
            ToolStatus::Failed,
            &[("src/a.rs", ChangeKind::Updated, "@@ -1 +1 @@\n-a\n+b\n")],
        )]);
        let turn = &runtime.turns[0];
        assert!(!runtime.turn_has_edits(turn));
        assert_eq!(runtime.turn_edits_estimate(turn), 0.0);
    }
}

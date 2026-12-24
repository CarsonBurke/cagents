//! A finished exchange's fold (#6937): once a later message follows it, the
//! narration and groups between a prompt and the agent's answer go under one
//! "Worked for" line that counts them, so a long conversation reads as what
//! was asked and what came of it. What the reader said to steer the work
//! stays beneath the line. The line opens the fold in place, and anything
//! that needs a folded row, as Find does, opens it.

use super::*;

impl Runtime {
    /// Whether the fold `fold` shows its work: the reader's choice, or else
    /// the setting that opens every group, which opens folds alike.
    pub(super) fn fold_open(&self, fold: &turn::Fold) -> bool {
        self.opened
            .get(&fold.key)
            .copied()
            .unwrap_or(self.tool_groups_expanded)
    }

    /// The fold `turn` belongs to, while it is closed.
    pub(super) fn closed_fold<'t>(&self, turn: &'t turn::Turn) -> Option<&'t turn::Fold> {
        turn.fold.as_ref().filter(|fold| !self.fold_open(fold))
    }

    /// Whether `turn` draws its prompt: it has one, and it is not another
    /// agent's message folded with the work.
    pub(super) fn prompt_shown(&self, turn: &turn::Turn) -> bool {
        !turn.prompt.is_empty() && !self.closed_fold(turn).is_some_and(|fold| !fold.asked)
    }

    /// The items of `turn` out of view under its closed fold, if it is in one.
    pub(super) fn folded_items<'t>(
        &'t self,
        turn: &'t turn::Turn,
    ) -> impl Iterator<Item = usize> + 't {
        self.closed_fold(turn)
            .into_iter()
            .flat_map(move |fold| foldable_items(fold, turn))
    }

    /// Keeps each exchange the reader has in view folded or open as it was,
    /// whatever `turns`, grouped anew from `items`, would make of it.
    ///
    /// Exchanges fold and open by themselves as the conversation goes on: a
    /// message follows one, its last helper finishes or is set to work again.
    /// Done in view, that would take the rows being read away or push them
    /// aside, so it waits for a later grouping that finds the exchange out of
    /// view, where the transcript's anchoring keeps what the reader sees in
    /// place. An exchange's answer, and what follows it, hold their place as
    /// it folds, so seeing only those keeps nothing open. Nor does an
    /// exchange only now loaded, which has no state to keep.
    pub(super) fn keep_folds_in_view(&self, turns: &mut [turn::Turn], items: &[Arc<chat::Item>]) {
        let before: HashMap<&str, &turn::Turn> = self
            .turns
            .iter()
            .map(|turn| (turn.key.as_str(), turn))
            .collect();
        let was = |turn: &turn::Turn| before.get(turn.key.as_str()).copied();
        let mut reading = None;
        let mut end = 0;
        while end < turns.len() {
            // The groups one fold spans, as it was, with any shown anew among
            // them, or as it would be.
            let start = end;
            let mut above = was(&turns[start]);
            end += 1;
            while end < turns.len()
                && (same_fold(&turns[end - 1], &turns[end])
                    || above.is_some_and(|above| {
                        let below = turns[end..].iter().find_map(was);
                        below.is_some_and(|below| same_fold(above, below))
                    }))
            {
                above = was(&turns[end]).or(above);
                end += 1;
            }
            let span = &turns[start..end];
            let changes = span
                .iter()
                .any(|turn| was(turn).is_some_and(|old| fold_shape(old) != fold_shape(turn)));
            if !changes || !keeps_folds(span, was, &self.turns) {
                continue;
            }
            let reading = reading.get_or_insert_with(|| self.scroll_memory.reading_rows(None));
            let in_view = span.iter().any(|turn| {
                let fold = turn.fold.as_ref();
                fold.or_else(|| was(turn)?.fold.as_ref())
                    .is_some_and(|fold| {
                        above_answer(fold, turn).any(|index| {
                            items
                                .get(index)
                                .is_some_and(|item| reading.contains(&item.id))
                        })
                    })
            });
            if in_view {
                // A group shown anew among those of a kept fold, as one whose
                // first step was in the pinned plan, joins them. One above
                // the fold's line was only now loaded, and has no state to
                // keep.
                let mut around: Option<turn::Fold> = None;
                for turn in turns[start..end].iter_mut().rev() {
                    if let Some(old) = was(turn) {
                        turn.fold.clone_from(&old.fold);
                        around.clone_from(&old.fold);
                    } else if around.as_ref().is_none_or(|fold| fold.line.is_none()) {
                        let asked = turn.fold.as_ref().is_some_and(|fold| fold.asked);
                        turn.fold = around.clone().map(|fold| turn::Fold {
                            asked,
                            answer: None,
                            ..fold
                        });
                    }
                }
            }
        }
    }

    /// Opens or closes the fold keyed `key`, as the reader chose.
    pub(super) fn toggle_fold(&mut self, key: &str) {
        let Some(fold) = self
            .turns
            .iter()
            .find_map(|turn| turn.fold.as_ref().filter(|fold| fold.key == key))
        else {
            return;
        };
        let open = !self.fold_open(fold);
        self.set_fold(key, open);
    }

    /// Opens the fold holding the item `id`, where a closed one does, so
    /// whatever was sent to it lands on the item rather than on the line.
    pub(in crate::app) fn open_fold_holding(&mut self, id: &str) {
        let items = &self.snapshot.items;
        let Some(key) = self.turns.iter().find_map(|turn| {
            let fold = self.closed_fold(turn)?;
            self.folded_items(turn)
                .any(|index| items.get(index).is_some_and(|item| item.id == id))
                .then(|| fold.key.clone())
        }) else {
            return;
        };
        self.set_fold(&key, true);
    }

    fn set_fold(&mut self, key: &str, open: bool) {
        self.ensure_disclosure_synced();
        self.find_disclosure.manual_turn(key);
        self.opened.edit().insert(key.to_owned(), open);
        // Each group of the exchange draws its rows again, the first its line.
        let groups: Vec<String> = self
            .turns
            .iter()
            .filter(|turn| turn.fold.as_ref().is_some_and(|fold| fold.key == key))
            .map(|turn| turn.key.clone())
            .collect();
        for group in groups {
            self.note_disclosure_turn(group);
        }
    }

    /// The fold's line: how long the agent worked, and on what. It reads
    /// open while the fold's work shows beneath it, and closes it. How the
    /// work went keeps its place at the end, and the time at the start, as
    /// the summary between them gives way.
    pub(super) fn worked_row(&self, turn: &turn::Turn) -> Element<'static, Message> {
        let Some((fold, line)) = turn
            .fold
            .as_ref()
            .and_then(|fold| Some((fold, fold.line.as_ref()?)))
        else {
            return widget::Space::new().into();
        };
        let kept = worked(line);
        let text = match line.summary.as_str() {
            "" => kept.clone(),
            summary => format!("{kept} · {summary}"),
        };
        let status = line.glyph();
        let trailing = disclosure::Trailing {
            detail: line.state(),
            mark: status.and_then(disclosure::Mark::of),
            elapsed: None,
        };
        let name = format!("{text}{}", trailing.described());
        disclosure::row_named(
            disclosure::Headline::Line { text, kept },
            name,
            Icon::History,
            status,
            trailing,
            Some(self.fold_open(fold)),
            Some(Action::ToggleFold(self.target, fold.key.clone())),
        )
    }
}

/// Whether two groups are parts of one fold.
fn same_fold(above: &turn::Turn, below: &turn::Turn) -> bool {
    above
        .fold
        .as_ref()
        .zip(below.fold.as_ref())
        .is_some_and(|(above, below)| above.key == below.key)
}

/// What of `turn` its fold takes, rather than what its line says.
fn fold_shape(turn: &turn::Turn) -> Option<(bool, Option<usize>)> {
    turn.fold
        .as_ref()
        .map(|fold| (fold.line.is_some(), fold.answer))
}

/// Whether the folds the groups of `span` had, as `was` finds them, still
/// fit: a fold keeps its line, which opens it, and what stays in view. Every
/// step folds, so those can come and go, as a plan's do with its card. So can
/// the words between them, which join the group above when such a step goes,
/// where the answers, among the groups `before`, are still known to be
/// elsewhere: each in its own group, or in none of the folded ones.
fn keeps_folds<'t>(
    span: &[turn::Turn],
    was: impl Fn(&turn::Turn) -> Option<&'t turn::Turn>,
    before: &[turn::Turn],
) -> bool {
    let folded = |turn| was(turn).and_then(|old| Some((old, old.fold.as_ref()?)));
    let answers_stay = |key: &str| {
        let mut answers = before
            .iter()
            .filter(|old| {
                old.fold
                    .as_ref()
                    .is_some_and(|fold| fold.key == key && fold.answer.is_some())
            })
            .peekable();
        answers.peek().is_some()
            && answers.all(|old| {
                span.iter()
                    .any(|turn| turn.key == old.key && turn.prose.len() == old.prose.len())
            })
    };
    let mut lined = false;
    span.iter().all(|turn| {
        let Some((old, fold)) = folded(turn) else {
            return true;
        };
        lined |= fold.line.is_some();
        let work_alone = || {
            fold.answer.is_none()
                && (answers_stay(&fold.key)
                    || turn.fold.as_ref().is_some_and(|now| now.answer.is_none()))
        };
        lined
            && old.prompt.len() == turn.prompt.len()
            && (old.prose.len() == turn.prose.len() || work_alone())
    })
}

/// The items of `turn` drawn above an answer of its exchange: the prompt and
/// the work `fold` takes, whose folding or opening the reader would see.
fn above_answer<'t>(fold: &turn::Fold, turn: &'t turn::Turn) -> impl Iterator<Item = usize> + 't {
    let answer = fold
        .answer
        .unwrap_or(turn.prose.len())
        .min(turn.prose.len());
    turn.prompt.iter().copied().chain(
        turn.steps
            .iter()
            .chain(&turn.prose[..answer])
            .map(|placed| placed.index),
    )
}

/// Whether the item at `index` of `turn` goes out of view while `fold`, the
/// fold `turn` belongs to, is closed: anything but what the reader said and
/// an answer.
fn hidden_by(fold: &turn::Fold, turn: &turn::Turn, index: usize) -> bool {
    // What the reader said stays, and what other agents sent folds.
    if turn.prompt.contains(&index) {
        return !fold.asked;
    }
    !fold.answer.is_some_and(|answer| {
        turn.prose
            .get(answer..)
            .is_some_and(|shown| shown.iter().any(|placed| placed.index == index))
    })
}

/// The items of `turn` that `fold`, the fold it belongs to, holds out of
/// view while closed, whether or not it is closed now.
pub(super) fn foldable_items<'t>(
    fold: &'t turn::Fold,
    turn: &'t turn::Turn,
) -> impl Iterator<Item = usize> + 't {
    turn.prompt
        .iter()
        .copied()
        .chain(
            turn.steps
                .iter()
                .chain(&turn.prose)
                .map(|placed| placed.index),
        )
        .filter(move |&index| hidden_by(fold, turn, index))
}

/// How long the work under a fold took, as its line starts: "Worked for
/// 14m 2s", or "Worked" where that is unknown.
pub(super) fn worked(line: &turn::FoldLine) -> String {
    match line.worked.and_then(worked_for) {
        Some(duration) => format!("Worked for {duration}"),
        None => "Worked".to_owned(),
    }
}

/// An exchange's time as its line tells it: whole seconds, then minutes and
/// seconds, then hours and minutes, which is as close as an hour's work
/// needs; none under a second.
pub(super) fn worked_for(millis: u64) -> Option<String> {
    let seconds = millis / 1_000;
    match seconds {
        0 => None,
        1..60 => Some(format!("{seconds}s")),
        60..3_600 => Some(format!("{}m {}s", seconds / 60, seconds % 60)),
        _ => Some(format!("{}h {}m", seconds / 3_600, seconds / 60 % 60)),
    }
}

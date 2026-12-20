//! A finished exchange's fold (#6937): once a later message follows it, the
//! narration and groups between a prompt and the agent's answer go under one
//! "Worked for" line that counts them, so a long conversation reads as what
//! was asked and what came of it. The line opens the fold in place, and
//! anything that needs a folded row, as Find does, opens it.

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

    /// Whether the item at `index` of `turn` is out of view under its closed
    /// fold: anything but its prompt and its answer.
    pub(super) fn folded_away(&self, turn: &turn::Turn, index: usize) -> bool {
        let Some(fold) = self.closed_fold(turn) else {
            return false;
        };
        // The exchange's prompt stays, and what other agents sent folds.
        if turn.prompt.contains(&index) {
            return fold.line.is_none();
        }
        !fold.answer.is_some_and(|answer| {
            turn.prose
                .get(answer..)
                .is_some_and(|shown| shown.iter().any(|placed| placed.index == index))
        })
    }

    /// Whether `turn` draws its prompt: it has one, and it is not another
    /// agent's message folded with the work.
    pub(super) fn prompt_shown(&self, turn: &turn::Turn) -> bool {
        !turn.prompt.is_empty()
            && !self
                .closed_fold(turn)
                .is_some_and(|fold| fold.line.is_none())
    }

    /// The items of `turn` out of view under its closed fold, if it is in one.
    pub(super) fn folded_items<'t>(
        &'t self,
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
            .filter(|&index| self.folded_away(turn, index))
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

/// How long the work under a fold took, as its line starts: "Worked for
/// 14m 2s", or "Worked" where that is unknown.
fn worked(line: &turn::FoldLine) -> String {
    match line.worked.and_then(worked_for) {
        Some(duration) => format!("Worked for {duration}"),
        None => "Worked".to_owned(),
    }
}

/// What a fold's line says, as one line of plain text: "Worked for 14m 2s
/// · Edited 2 files, ran 9 commands · 1 failed".
pub(super) fn worked_line(line: &turn::FoldLine) -> String {
    [
        Some(worked(line)),
        Some(line.summary.clone()).filter(|summary| !summary.is_empty()),
        line.state(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ")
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

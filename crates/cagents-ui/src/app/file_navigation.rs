//! Moving through a file and between the files a pane has shown: going to a
//! line, and back and forward through jumps.
use super::*;
use crate::line_target::{LineTarget, split_line};
use repository_widget::{RepositoryRuntime, Travel};

impl Cagents {
    /// The editor in front, and its card.
    fn editor_in_front(&self) -> Option<(CardId, &RepositoryRuntime)> {
        let card = self.workspace.focused()?;
        match self.cards.get(&card) {
            Some(CardRuntime::Repository(runtime)) => Some((card, runtime)),
            _ => None,
        }
    }

    pub(super) fn can_travel(&self, travel: Travel) -> bool {
        self.editor_in_front().is_some_and(|(card, runtime)| {
            runtime.can_travel(travel) || travel == Travel::Back && self.is_back_to_edit_card(card)
        })
    }

    /// Goes back to where the editor in front was before its last jump, or
    /// forward again. Before a comparison opened from an edit card, that was
    /// the card, whatever its pane showed earlier.
    pub(super) fn travel(&mut self, travel: Travel) -> Task<Message> {
        if travel == Travel::Back
            && self
                .editor_in_front()
                .is_some_and(|(card, _)| self.is_back_to_edit_card(card))
            && let Some(returned) = self.return_to_edit_card()
        {
            return returned;
        }
        let Some((card, runtime)) = self.editor_in_front() else {
            return Task::none();
        };
        if runtime.travel_needs_reader(travel) {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "Save or discard this file's changes before leaving it.",
            ));
            return Task::none();
        }
        self.dispatch(Message::Repository(RepositoryAction::Travel {
            card,
            travel,
        }))
    }

    /// How many lines the file in front has, if it is open as text.
    pub(super) fn line_count_in_front(&self) -> Option<usize> {
        self.editor_in_front()?.1.line_count()
    }

    /// The palette's result for a query such as `:42` or `:42:7`, or for the
    /// open file's path with a line, as compilers print one.
    pub(super) fn palette_line_result(&self, query: &str) -> Option<(String, String, Message)> {
        let (path, Some(target)) = split_line(query.trim()) else {
            return None;
        };
        let (card, runtime) = self.editor_in_front()?;
        if !path.is_empty() {
            let open = runtime.descriptor.worktree.join(runtime.selected_path()?);
            if !open.ends_with(path.strip_prefix("./").unwrap_or(path)) {
                return None;
            }
        }
        let lines = runtime.line_count()?;
        // Past the end goes to the end, and says so before it does.
        let line = target.line.min(lines);
        let label = match target.column {
            Some(column) if line == target.line => format!("Go to line {line}, column {column}"),
            _ => format!("Go to line {line}"),
        };
        let name = runtime
            .selected_path()
            .and_then(Path::file_name)
            .unwrap_or_default()
            .to_string_lossy();
        let detail = if line < target.line {
            format!("{name} ends there")
        } else {
            format!("{name}, {lines} lines")
        };
        let message = Message::Palette(palette_ui::Action::GoToLine(card, target));
        Some((label, detail, message))
    }

    pub(super) fn go_to_line(&mut self, card: CardId, target: LineTarget) -> Task<Message> {
        let task = match self.cards.get_mut(&card) {
            Some(CardRuntime::Repository(runtime)) => {
                runtime.go_to_line(card, target.line, target.column)
            }
            _ => None,
        };
        self.reconcile_completion_intent(card);
        match task {
            Some(task) => Task::batch([repository_task(task), self.note_editor_place(card)]),
            None => {
                self.report_wait(
                    Wait::Line(card),
                    TransientNotice::warning(
                        Raised::Asked,
                        format!(
                            "Line {} can be shown once the file finishes saving or comparing.",
                            target.line
                        ),
                    ),
                );
                Task::none()
            }
        }
    }

    /// Where the caret is in the editor `card`, for its toolbar. Pressing it
    /// asks for a line to go to, as the chord does.
    pub(super) fn caret_readout<'a>(
        &self,
        runtime: &RepositoryRuntime,
    ) -> Option<Element<'a, Message>> {
        let caret = runtime.caret_status()?;
        let chord = workspace_widget::shortcut_keys(
            workspace_widget::GlobalShortcut::GoToLine,
            &self.settings.keyboard_shortcuts,
        )
        .first()
        .map(|chord| crate::interaction::KeyChord::new(chord.clone()));
        Some(crate::interaction::tooltip(
            widget::button::custom(design::caption(caret.label()))
                .name(format!("Go to line: {}", caret.label()))
                .class(crate::ui_controls::control_style(false, None))
                .on_press_maybe(
                    (!self.modal_is_open())
                        .then_some(Message::Palette(palette_ui::Action::OpenGoToLine)),
                ),
            crate::interaction::TipBody::from("Go to line").shortcut(chord),
        ))
    }
}

//! What a change to a bot changes, setting by setting: on the bot's page, where
//! an agent changed it, and where the person approves one that an agent asks for.
use super::*;
use crate::diff_view::{DiffPalette, DiffRowKind};
use cagents::automations::difference::{Difference, Names, Text, differences};
use cosmic::iced::widget::text::Wrapping;

/// The lines around a changed one that show with it.
const AROUND: usize = 3;

/// The column that names the settings, wide enough for "Reasoning effort".
const SETTING_WIDTH: f32 = 128.0;

/// Runs of lines of one kind.
pub type Lines = Vec<(DiffRowKind, String)>;

/// The runs of lines `after` keeps, adds and removes from `before`, each
/// changed line marked, so that the change is not told by color alone.
pub fn line_changes(before: &str, after: &str, reveal: impl Fn(&str) -> Option<String>) -> Lines {
    // Compared as they are: written out, a hidden character would equal the
    // same thing typed out.
    let diff = crate::diff_view::compare_text(before, after);
    let mut runs: Lines = Vec::new();
    for row in &diff.inline_rows {
        let marker = match row.kind {
            DiffRowKind::Addition => "+ ",
            DiffRowKind::Deletion => "− ",
            DiffRowKind::Context | DiffRowKind::Modification => "",
        };
        let line = diff.inline_text(row);
        let line = reveal(line).map_or(Cow::Borrowed(line), Cow::Owned);
        match runs.last_mut() {
            Some((kind, text)) if *kind == row.kind => {
                text.push('\n');
                text.push_str(marker);
                text.push_str(&line);
            }
            _ => runs.push((row.kind, format!("{marker}{line}"))),
        }
    }
    runs
}

/// Those `runs`, the changed ones on the colors a difference has everywhere.
pub fn line_changes_view<'a, Message: Clone + 'static>(
    runs: &'a [(DiffRowKind, String)],
    font: Option<cosmic::iced::Font>,
) -> Element<'a, Message> {
    let runs = runs.iter().map(|&(kind, ref text)| {
        widget::container(written(text, font))
            .padding([space::XXS, space::XS])
            .width(Length::Fill)
            .class(cosmic::theme::Container::custom(move |theme| {
                widget::container::Style {
                    background: (kind != DiffRowKind::Context).then(|| {
                        cosmic::iced::Background::Color(
                            DiffPalette::new(theme).row_background(kind),
                        )
                    }),
                    ..Default::default()
                }
            }))
            .into()
    });
    widget::column::with_children(runs.collect::<Vec<_>>()).into()
}

fn written<'a, Message: Clone + 'static>(
    text: &'a str,
    font: Option<cosmic::iced::Font>,
) -> Element<'a, Message> {
    let text = widget::selectable_text(text)
        .focus_stop(true)
        .size(crate::design::text_body())
        .wrapping(Wrapping::WordOrGlyph)
        .width(Length::Fill);
    match font {
        Some(font) => text.font(font),
        None => text,
    }
    .into()
}

/// Leaves out of `runs` what is unchanged and further than [`AROUND`] lines
/// from any change.
fn nearby(runs: Lines) -> Lines {
    let last = runs.len().saturating_sub(1);
    runs.into_iter()
        .enumerate()
        .map(|(index, (kind, text))| {
            if kind != DiffRowKind::Context {
                return (kind, text);
            }
            let lines: Vec<_> = text.lines().collect();
            let before = if index == 0 { 0 } else { AROUND };
            let after = if index == last { 0 } else { AROUND };
            let left_out = lines.len().saturating_sub(before + after);
            if left_out < 2 {
                return (kind, text);
            }
            let said = format!("… {left_out} unchanged lines …");
            let kept: Vec<_> = lines[..before]
                .iter()
                .copied()
                .chain([said.as_str()])
                .chain(lines[lines.len() - after..].iter().copied())
                .collect();
            (kind, kept.join("\n"))
        })
        .collect()
}

/// How a setting differs, as it shows.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Shown {
    /// What it is, and what it was.
    Words {
        is: String,
        was: String,
    },
    Lines(Lines, Text),
}

/// Everything a change changes, compared once: instructions may be long.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    settings: Vec<(&'static str, Shown)>,
    /// Something in it wouldn't show, and is written out.
    revealed: bool,
}

/// How much of a text that changed shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Extent {
    /// All of it, for who approves it.
    Whole,
    /// What changed, and a few lines around that.
    Nearby,
}

impl Changes {
    pub fn new(
        saved: &Definition,
        new: &Definition,
        accounts: &[AccountChoice],
        channel: Option<&str>,
        calendar: &Calendar,
        extent: Extent,
    ) -> Self {
        let names = Names {
            account: &|id| {
                accounts
                    .iter()
                    .find(|account| account.id == *id)
                    .map(|account| account.label.clone())
            },
            // Only that of the new place is known.
            channel: &|id| {
                let is = new.agent.target.channel() == Some(id);
                channel.filter(|_| is).map(str::to_owned)
            },
            path: &|path| crate::ui_controls::display_path(path).into_owned(),
            when: &|when| when_description(when, calendar),
        };
        let mut changes = Self::default();
        for difference in differences(saved, new, &names) {
            let shown = changes.shown(&difference, extent);
            changes.settings.push((difference.setting, shown));
        }
        changes
    }

    fn shown(&mut self, difference: &Difference, extent: Extent) -> Shown {
        let (was, is) = (difference.was.as_deref(), difference.is.as_deref());
        let mut reveal = |text: &str| {
            let written = difference.reveal(text);
            self.revealed |= written.is_some();
            written.unwrap_or_else(|| text.to_owned())
        };
        if difference.text == Text::Words {
            return Shown::Words {
                is: is.map_or_else(|| "Removed".into(), &mut reveal),
                was: was.map_or_else(|| "New".into(), |was| format!("Was: {}", reveal(was))),
            };
        }
        let (was, is) = (was.unwrap_or_default(), is.unwrap_or_default());
        // Whether anything is hidden in either, wherever it shows.
        reveal(was);
        reveal(is);
        let runs = line_changes(was, is, |line| difference.reveal(line));
        Shown::Lines(
            match extent {
                Extent::Whole => runs,
                Extent::Nearby => nearby(runs),
            },
            difference.text,
        )
    }

    pub fn is_empty(&self) -> bool {
        self.settings.is_empty()
    }

    pub fn revealed(&self) -> bool {
        self.revealed
    }

    /// Whether `setting` is among them.
    pub fn has(&self, setting: &str) -> bool {
        self.settings.iter().any(|(name, _)| *name == setting)
    }

    pub fn view<Message: Clone + 'static>(&self) -> Element<'_, Message> {
        let named = |setting: &'static str| {
            crate::design::body(setting)
                .class(cosmic::theme::Text::Custom(crate::design::muted_text))
        };
        let settings = self.settings.iter().map(|(setting, shown)| match shown {
            Shown::Words { is, was } => widget::row::with_children(vec![
                named(setting)
                    .width(Length::Fixed(SETTING_WIDTH))
                    .wrapping(Wrapping::WordOrGlyph)
                    .into(),
                widget::column::with_children(vec![
                    written(is, None),
                    crate::design::caption(was.as_str())
                        .wrapping(Wrapping::WordOrGlyph)
                        .class(cosmic::theme::Text::Custom(crate::design::muted_text))
                        .into(),
                ])
                .width(Length::Fill)
                .into(),
            ])
            .spacing(space::S)
            .into(),
            Shown::Lines(runs, text) => widget::column::with_children(vec![
                named(setting).into(),
                line_changes_view(
                    runs,
                    (*text == Text::Command).then_some(cosmic::iced::Font::MONOSPACE),
                ),
            ])
            .spacing(space::XXS)
            .width(Length::Fill)
            .into(),
        });
        widget::column::with_children(settings.collect::<Vec<_>>())
            .spacing(space::S)
            .width(Length::Fill)
            .into()
    }
}

/// What shows what an agent changed about the open bot.
pub(super) fn change_button_id() -> widget::Id {
    widget::Id::new("automation.agent-change")
}

/// What undoes it.
pub(super) fn undo_change_id() -> widget::Id {
    widget::Id::new("automation.agent-change.undo")
}

/// The comparison that shows on a bot's page.
pub(super) struct Compared {
    bot: Uuid,
    revision: u64,
    changes: Changes,
}

impl State {
    /// Opens or closes what an agent changed about the open bot.
    pub(super) fn toggle_change(&mut self) {
        let selected = self.selected.as_ref().map(|open| open.id);
        self.change_open = if self.change_open == selected {
            None
        } else {
            selected
        };
    }

    /// Has the page of `id` show what an agent changed about it, now or once it
    /// opens.
    pub fn show_change(&mut self, id: Uuid) {
        self.change_open = Some(id);
        self.compare_change();
    }

    /// Compares what an agent changed about the open bot, where that shows and
    /// isn't compared yet.
    pub(super) fn compare_change(&mut self) {
        let Some((selected, change)) = self
            .selected
            .as_ref()
            .filter(|open| self.change_open == Some(open.id))
            .and_then(|open| Some((open, open.changed_by.as_ref()?)))
        else {
            self.compared = None;
            return;
        };
        if self
            .compared
            .as_ref()
            .is_some_and(|it| it.bot == selected.id && it.revision == selected.revision)
        {
            return;
        }
        self.compared = Some(Compared {
            bot: selected.id,
            revision: selected.revision,
            changes: Changes::new(
                &change.saved,
                &selected.definition,
                &self.accounts,
                None,
                &Calendar::now(),
                Extent::Nearby,
            ),
        });
    }

    /// Gives the open bot back what it was before an agent changed it.
    pub(super) fn undo_change(&mut self, id: Uuid, revision: u64) -> Option<Effect> {
        let selected = self.selected.as_ref().filter(|open| open.id == id)?;
        self.notice = None;
        let change = selected.changed_by.as_ref()?;
        if selected.revision != revision {
            self.set_error(CHANGED_MEANWHILE.into(), true);
            return None;
        }
        if *change.saved == selected.definition {
            return self.undo_turning_off();
        }
        let turns_on = change.turned_off && !selected.enabled;
        // Saving gives it whatever folder is now at its path, which turning it
        // on would agree to unseen.
        if turns_on && change.saved.agent.target == selected.definition.agent.target {
            let request = Request::SetEnabled {
                id,
                revision,
                enabled: true,
                confirmed: false,
                shown_command: None,
            };
            return self.request(Pending::CheckUndo { revision }, request);
        }
        self.save_undone(turns_on)
    }

    /// Goes on undoing what the bot was at `revision` once the daemon has
    /// `looked` at its folder, or says why not.
    pub(super) fn undo_checked(
        &mut self,
        revision: u64,
        looked: Result<Response, String>,
    ) -> Result<Option<Effect>, String> {
        match looked {
            Err(refusal) if refusal.contains(crate::automations::CONFIRM_ENABLING) => {}
            Err(refusal) => return Err(refusal),
            Ok(_) => return Err("Its folder couldn’t be checked, so nothing was undone.".into()),
        }
        if self
            .selected
            .as_ref()
            .is_none_or(|open| open.revision != revision)
        {
            return Err(CHANGED_MEANWHILE.into());
        }
        Ok(self.save_undone(true))
    }

    fn save_undone(&mut self, turns_on: bool) -> Option<Effect> {
        let selected = self.selected.as_ref()?;
        let request = Request::Edit {
            id: selected.id,
            revision: selected.revision,
            definition: (*selected.changed_by.as_ref()?.saved).clone(),
        };
        self.request(Pending::UndoChange { turns_on }, request)
    }

    /// Turns the open bot on, which an agent had turned off.
    pub(super) fn undo_turning_off(&mut self) -> Option<Effect> {
        let selected = self.selected.as_ref()?;
        let request = Request::SetEnabled {
            id: selected.id,
            revision: selected.revision,
            enabled: true,
            confirmed: true,
            shown_command: shown_command(selected),
        };
        self.request(Pending::Turn { on: true }, request)
    }

    /// Which agent changed `selected`, with what it changed and the way back.
    pub(super) fn agent_change<'a>(
        &'a self,
        selected: &'a Automation,
        calendar: &Calendar,
        busy: bool,
    ) -> Option<Element<'a, Action>> {
        let change = selected.changed_by.as_ref()?;
        let edited = *change.saved != selected.definition;
        let mut said = format!(
            "{} by “{}”{} {}",
            change.did(&selected.definition),
            crate::hidden_text::shown_line(&change.name),
            change.others(),
            ago(calendar, change.at_ms)
        );
        if change.with_approved {
            said.push_str(". Undo also takes back what you approved since.");
        }
        let open = self.change_open == Some(selected.id);
        let mut controls: Vec<Element<'_, Action>> = Vec::with_capacity(2);
        if edited {
            let label = if open {
                "Hide what changed"
            } else {
                "Show what changed"
            };
            controls.push(
                crate::ui_controls::icon_button(crate::ui_controls::Icon::Diff, label)
                    .id(change_button_id())
                    .on_press(Action::ToggleChange)
                    .into(),
            );
        }
        controls.push(
            crate::ui_controls::icon_button(crate::ui_controls::Icon::Undo, "Undo")
                .id(undo_change_id())
                .on_press_maybe((!busy).then_some(Action::UndoChange {
                    id: selected.id,
                    revision: selected.revision,
                }))
                .into(),
        );
        let line = crate::ui_controls::labeled_controls(
            crate::design::body(said)
                .wrapping(Wrapping::WordOrGlyph)
                .width(Length::Fill),
            controls,
        )
        .min_label(page::NAME_MIN_WIDTH)
        .label_gap(space::S);
        let compared = self
            .compared
            .as_ref()
            .filter(|compared| open && compared.bot == selected.id)
            .map(|compared| &compared.changes);
        let mut content = widget::column::with_capacity(3)
            .spacing(space::S)
            .width(Length::Fill)
            .push(line);
        if let Some(changes) = compared {
            if changes.revealed() {
                content = content.push(
                    crate::design::caption(crate::hidden_text::NOTE)
                        .class(cosmic::theme::Text::Custom(crate::design::warning_text)),
                );
            }
            content = content.push(changes.view());
        }
        Some(crate::settings_widgets::card(vec![content.into()]))
    }
}

#[cfg(test)]
mod tests;

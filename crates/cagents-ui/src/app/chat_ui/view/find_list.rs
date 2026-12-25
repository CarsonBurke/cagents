//! The matches of a chat's Find, newest first, under its field: who wrote
//! each, the words around the text and when. The transcript begins under the
//! list, so that the match the reader is at is never behind it.
use super::*;
use crate::chat::find::Author;
use crate::ui_controls::{Calendar, FadeText, listbox};
use find_navigation::whole::{Fits, Hit, ROWS};

const PADDING: f32 = space::XS;
const RULE: f32 = 2.0 * space::XS + design::BORDER_WIDTH;
const LAST_LINE: f32 = design::DENSE_ROW_HEIGHT;
/// The transcript keeps the most of a pane: the list takes at most this
/// share of it, and of what the composer and the field leave.
const SHARE: f32 = 0.4;
const SHARE_LEFT: f32 = 0.6;
const COMPOSER_AND_FIELD: f32 = 220.0;
/// Below these widths of the pane a row leaves out its time, then who wrote
/// it.
const TIMED: f32 = 460.0;
const SIGNED: f32 = 320.0;

/// What a pane `height` tall has room for, where the list and the transcript
/// were last drawn with `left` between them. A long draft or a request to
/// answer leaves them less than the composer alone does.
fn room(height: f32, left: Option<f32>) -> Fits {
    if !height.is_finite() {
        return Fits::default();
    }
    let usual = height - COMPOSER_AND_FIELD;
    let left = left.map_or(usual, |left| left.min(usual));
    let room = (height * SHARE).min(left * SHARE_LEFT) - 2.0 * PADDING;
    let rows = |room: f32| ((room / design::ROW_HEIGHT).max(0.0) as usize).min(ROWS);
    match rows(room - RULE - LAST_LINE) {
        0 => Fits {
            rows: rows(room),
            last_line: false,
        },
        rows => Fits {
            rows,
            last_line: true,
        },
    }
}

/// How tall a list of `rows` is, with its last line or without.
pub(in crate::app::chat_ui) fn height(rows: usize, last_line: bool) -> f32 {
    let last_line = match (last_line, rows) {
        (false, _) => 0.0,
        (true, 0) => LAST_LINE,
        (true, _) => RULE + LAST_LINE,
    };
    2.0 * PADDING + rows as f32 * design::ROW_HEIGHT + last_line
}

/// The list box the field moves through.
pub(super) fn list_id(card: CardId) -> widget::Id {
    card_option_id(card, "chat-find-matches")
}
fn row_id(card: CardId, item: &str) -> widget::Id {
    card_option_id(card, &format!("chat-find-match.{item}"))
}

impl Runtime {
    /// The row the reader is at, where the list shows it.
    pub(super) fn find_active_row(&self) -> Option<widget::Id> {
        let whole = &self.find_navigation.whole;
        let shown = whole.index().is_some_and(|at| whole.shown().contains(&at));
        let hit = whole.current().filter(|_| shown)?;
        Some(row_id(self.target.card, &hit.item))
    }

    /// The list and how tall it is, in a pane `pane_height` tall.
    pub(super) fn find_list_view(
        &self,
        pane_height: f32,
        width: f32,
    ) -> Option<(Element<'_, Message>, f32)> {
        self.find.as_ref()?;
        let target = self.target;
        let whole = &self.find_navigation.whole;
        whole.fit(room(pane_height, self.find_navigation.height_left()));
        let (rows, more) = self.find_list()?;
        let height = height(rows, more.is_some());
        let calendar = Calendar::now();
        let columns = self.find_columns(width);
        let shown = whole.shown();
        let empty = rows - shown.len();
        let current = whole.index();
        let mut lines: Vec<Element<'_, Message>> = shown
            .filter_map(|index| {
                let hit = whole.listed(index)?;
                let button = self.find_row(hit, current == Some(index), columns, &calendar);
                // The field's arrow keys go through the rows, so Tab passes
                // them.
                Some(listbox::walked_option_of(
                    button,
                    current == Some(index),
                    false,
                    index,
                    whole.len(),
                ))
            })
            .collect();
        if empty > 0 {
            lines.push(
                widget::Space::new()
                    .height(empty as f32 * design::ROW_HEIGHT)
                    .into(),
            );
        }
        let mut list = Vec::new();
        if rows > 0 {
            list.push(listbox::listbox(
                widget::column::with_children(lines).width(Length::Fill),
                list_id(target.card),
                "Matches, newest first",
            ));
        }
        if let Some(more) = more {
            if rows > 0 {
                list.push(
                    widget::container(design::horizontal_rule())
                        .height(RULE)
                        .align_y(Alignment::Center)
                        .into(),
                );
            }
            list.push(self.find_last_line(more));
        }
        let list = iced::widget::mouse_area(widget::column::with_children(list))
            .on_scroll(move |delta| action(Action::FindListScrolled(target, delta)));
        let list = widget::container(list)
            .padding(PADDING)
            .width(Length::Fill)
            .height(height)
            .class(design::elevated());
        Some((list.into(), height))
    }

    /// Offers the matches that are not in what was written.
    fn find_last_line(&self, more: usize) -> Element<'_, Message> {
        let label = if self.find_navigation.whole.len() == 0 {
            format!("{more} in commands and their output")
        } else {
            format!("{more} more in commands and their output")
        };
        let text = FadeText::caption(label.clone())
            .class(cosmic::theme::Text::Custom(design::accent_text))
            .width(Length::Fill);
        widget::button::custom(
            widget::container(text)
                .padding([0.0, design::list::INSET])
                .height(LAST_LINE)
                .align_y(Alignment::Center),
        )
        .name(label)
        .class(crate::sidebar::highlighted_row_style(false))
        .padding(0)
        .width(Length::Fill)
        .on_press(action(Action::FindSteps(self.target)))
        .into()
    }

    fn find_columns(&self, width: f32) -> Columns {
        Columns {
            author: (width >= SIGNED)
                .then(|| {
                    self.find_navigation
                        .whole
                        .listed_authors()
                        .iter()
                        .map(|author| design::caption_width_bound(self.find_author(author)))
                        .reduce(f32::max)
                })
                .flatten(),
            time: (width >= TIMED && self.find_navigation.whole.listed_timed())
                .then(|| design::caption_width_bound("yesterday 00:00")),
        }
    }

    fn find_author(&self, author: Author) -> &'static str {
        match author {
            // An agent's own conversation opens with what it was asked to do,
            // which another agent wrote.
            Author::Person if self.selected_subagent.is_some() => "Task",
            Author::Person => "You",
            Author::Agent => self.session.launch.provider.label(),
            Author::Step => "Step",
            Author::Output => "Output",
        }
    }

    fn find_row<'a>(
        &'a self,
        hit: &'a Hit,
        selected: bool,
        columns: Columns,
        calendar: &Calendar,
    ) -> Element<'a, Message> {
        let row = &*hit.row;
        let author = row.author.map(|author| self.find_author(author));
        let at = row.at.and_then(crate::ui_controls::recorded_ms);
        let muted = cosmic::theme::Text::Custom(design::muted_text);
        let (words, text) = match &row.passage {
            Some(passage) => (
                passage.text.as_str(),
                crate::ui_controls::fade_text(passage.text.as_str()).highlight(
                    &passage.marks,
                    cosmic::theme::Text::Custom(design::accent_text),
                ),
            ),
            // The chat runs on a cagents that doesn't tell the words.
            None => {
                let words = hit.hidden.as_deref().unwrap_or("Earlier message");
                (words, crate::ui_controls::fade_text(words).class(muted))
            }
        };
        let mut name = author.map_or_else(String::new, |author| format!("{author}: "));
        name.push_str(words);
        if let Some(at) = at {
            name.push_str(", ");
            name.push_str(&calendar.full(at));
        }
        let mut cells: Vec<Element<'a, Message>> = Vec::with_capacity(3);
        if let Some(width) = columns.author {
            cells.push(
                FadeText::caption(author.unwrap_or_default())
                    .class(muted)
                    .width(Length::Fixed(width))
                    .into(),
            );
        }
        cells.push(text.width(Length::Fill).into());
        if let (Some(width), Some(at)) = (columns.time, at) {
            cells.push(
                design::caption(calendar.clock(at))
                    .class(muted)
                    .wrapping(iced::widget::text::Wrapping::None)
                    .width(Length::Fixed(width))
                    .align_x(Alignment::End)
                    .into(),
            );
        }
        let cells = widget::row::with_children(cells)
            .spacing(design::list::GAP)
            .align_y(Alignment::Center);
        widget::button::custom(
            widget::container(cells)
                .padding([0.0, design::list::INSET])
                .height(design::ROW_HEIGHT)
                .width(Length::Fill)
                .align_y(Alignment::Center),
        )
        .id(row_id(self.target.card, &hit.item))
        .name(name)
        .selected(selected)
        .class(crate::sidebar::highlighted_row_style(selected))
        .padding(0)
        .width(Length::Fill)
        .on_press(action(Action::FindChoose(self.target, hit.item.clone())))
        .into()
    }
}

/// The widths of a row's columns beside the words, where it has them.
#[derive(Clone, Copy)]
struct Columns {
    author: Option<f32>,
    time: Option<f32>,
}

#[cfg(test)]
mod tests;

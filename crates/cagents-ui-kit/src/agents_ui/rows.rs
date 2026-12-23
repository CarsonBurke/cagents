//! The Agents view's rows as they are drawn. What they say is worked out in
//! [`super::list`]; only the rows near the viewport are built.

use cosmic::{
    Element,
    iced::{self, Alignment, Length, Padding},
    widget,
};

use super::{
    Action, Spot, State, arrow_key,
    list::{Group, Item, Row},
    row_id,
};
use crate::{
    design::{self, list, space},
    ui_controls::{Calendar, FadeText, Icon, control_style, owned, timestamp_ms},
};

/// Every line of the list is this high, so rows don't move as they scroll.
pub(super) const ROW: f32 = 36.0;
const HEADING: f32 = 40.0;
const TITLE_MIN: f32 = 176.0;
const TITLE_MAX: f32 = 320.0;
const PROJECT: f32 = 104.0;
const TIME: f32 = 60.0;
/// The most of a parent's title a helper's row shows, in characters.
const PARENT_CHARS: usize = 28;
const PARENT_CHARS_FROM: f32 = 1000.0;
/// And in a pane narrower than that, where its question needs the room.
const PARENT_CHARS_NARROW: usize = 14;
/// The most of what goes on for a finished agent its row shows, in characters.
const GOES_ON_CHARS: usize = 32;
/// The pane widths from which a row has room for its line of text, then for
/// its pull request, for whose helper it is or what goes on for it, and for
/// its project too. In a
/// narrower one the title keeps the row, and its tooltip has the rest. A row
/// with no text to show has room for its project and what goes on all the same. The narrowest
/// window leaves about 630 beside the sidebar.
const TEXT_FROM: f32 = 520.0;
const FACTS_FROM: f32 = 600.0;
const PARENT_FROM: f32 = 700.0;
const PROJECT_FROM: f32 = 760.0;

/// What a row draws in a pane this wide.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Room {
    title: f32,
    text: bool,
    /// The pull request its work is in.
    facts: bool,
    project: bool,
    /// How much of its parent's title a helper's row shows.
    parent: Option<usize>,
}

/// What a row knows and has no room to show.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Hidden<'a> {
    goes_on: Option<&'a str>,
    parent: Option<&'a str>,
    project: Option<&'a str>,
}

impl Hidden<'_> {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// As the row's tooltip has it, with the time, which has no tooltip of
    /// its own while its row does.
    pub(super) fn describe(&self, time: Option<String>) -> String {
        let parent = self.parent.map(|parent| format!("Helper of {parent}"));
        let goes_on = self.goes_on.map(str::to_owned);
        [goes_on, parent, self.project.map(str::to_owned), time]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

impl Room {
    pub(super) fn of(width: f32) -> Self {
        Self {
            title: (width * 0.22).clamp(TITLE_MIN, TITLE_MAX),
            text: width >= TEXT_FROM,
            facts: width >= FACTS_FROM,
            project: width >= PROJECT_FROM,
            parent: (width >= PARENT_FROM).then_some(if width >= PARENT_CHARS_FROM {
                PARENT_CHARS
            } else {
                PARENT_CHARS_NARROW
            }),
        }
    }

    fn shows_project(&self, row: &Row) -> bool {
        self.project || self.text && row.text.is_none()
    }

    fn shows_goes_on(&self, row: &Row) -> bool {
        self.parent.is_some() || self.text && row.text.is_none()
    }

    pub(super) fn hidden<'a>(&self, row: &'a Row) -> Hidden<'a> {
        Hidden {
            goes_on: row.goes_on.as_deref(),
            parent: row.helps.as_deref().filter(|parent| {
                self.parent
                    .is_none_or(|chars| parent.chars().count() > chars)
            }),
            project: row.project.as_deref().filter(|_| !self.shows_project(row)),
        }
    }
}

/// Draws the list's lines.
#[derive(Clone, Copy)]
pub(super) struct Rows<'a> {
    pub state: &'a State,
    pub room: Room,
    pub enabled: bool,
}

impl<'a> Rows<'a> {
    /// The line at `index`.
    pub(super) fn line(self, index: usize) -> Element<'a, Action> {
        let state = self.state;
        let content = match state.items[index] {
            Item::Heading { group, count } => return heading(group, count),
            Item::Agent {
                row,
                helpers,
                unfinished,
                open,
            } => {
                let row = &state.agents.rows[row];
                let helpers = (helpers > 0).then(|| self.helpers(row, helpers, unfinished, open));
                self.agent(row, helpers, false)
            }
            Item::Helper { row } => self.agent(&state.agents.rows[row], None, true),
            Item::Older { count, open } => self.older(count, open),
        };
        let spot = state.spot(&state.items[index]);
        crate::ui_controls::listbox::option_of(
            owned(spot, content),
            spot.is_some() && spot == state.cursor,
            state.stops.partition_point(|(stop, _)| *stop < index),
            state.stops.len(),
        )
    }

    fn agent(
        self,
        row: &'a Row,
        helpers: Option<Element<'a, Action>>,
        beneath: bool,
    ) -> Element<'a, Action> {
        // Without a line of text the title has the room for it.
        let text = row.text.as_deref().filter(|_| self.room.text);
        let title = if row.unread {
            FadeText::heading(row.title.as_str())
        } else {
            crate::ui_controls::fade_text(row.title.as_str())
        };
        let mut children: Vec<Element<'a, Action>> = vec![
            widget::container(self.mark(row))
                .center_x(Length::Fixed(list::ICON))
                .into(),
            title
                .width(match text {
                    Some(_) => Length::Fixed(self.room.title),
                    None => Length::Fill,
                })
                .into(),
        ];
        if let Some(text) = text {
            children.push(
                crate::ui_controls::fade_text(text)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .width(Length::Fill)
                    .into(),
            );
        }
        // Goes before the text in a narrow pane: what the helper asks matters
        // more than whose it is.
        if let Some((parent, chars)) = row.helps.as_deref().zip(self.room.parent) {
            children.push(
                FadeText::caption(format!("helper of {parent}"))
                    .limit("helper of ".len() + chars)
                    .into(),
            );
        }
        if let Some(goes_on) = row
            .goes_on_brief
            .as_deref()
            .filter(|_| self.room.shows_goes_on(row))
        {
            children.push(FadeText::caption(goes_on).limit(GOES_ON_CHARS).into());
        }
        children.extend(helpers);
        if let Some(pull_request) = row.pull_request.as_deref().filter(|_| self.room.facts) {
            children.push(
                design::caption(pull_request)
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            );
        }
        if self.room.shows_project(row) {
            children.push(
                FadeText::caption(row.project.as_deref().unwrap_or_default())
                    .width(Length::Fixed(PROJECT))
                    .into(),
            );
        }
        let hidden = self.room.hidden(row);
        children.push(self.time(row, hidden.is_empty()));
        let indent = if beneath { list::TEXT_INDENT } else { 0.0 };
        let button = self.button(
            widget::row::with_children(children)
                .spacing(space::S)
                .align_y(Alignment::Center),
            Spot::Agent(row.id),
            row_name(
                row,
                beneath,
                self.at(row).map(|(calendar, at)| calendar.compact(at).text),
            ),
            Padding::from([0.0, list::INSET]).left(list::INSET + indent),
            Action::FocusSession(row.id),
        );
        if hidden.is_empty() {
            // The same wrapper, so a row keeps the keyboard when the pane
            // grows wide enough to show it all.
            crate::interaction::tipless_tooltip(button)
        } else {
            let time = self.at(row).map(|(calendar, at)| calendar.full(at));
            crate::interaction::tooltip(button, hidden.describe(time))
        }
    }

    fn mark(self, row: &Row) -> Element<'a, Action> {
        match row.mark {
            Some(mark) => crate::sidebar::attention_mark(mark, design::ROW_ICON_SIZE),
            None => widget::icon(crate::ui_controls::provider_icon(row.provider))
                .size(design::ROW_ICON_SIZE)
                .into(),
        }
    }

    fn helpers(
        self,
        row: &Row,
        count: usize,
        unfinished: usize,
        open: bool,
    ) -> Element<'a, Action> {
        let mut label = if count == 1 {
            "1 helper".to_owned()
        } else {
            format!("{count} helpers")
        };
        let mut name = format!(
            "{} {label} of {}",
            if open { "Hide" } else { "Show" },
            row.title
        );
        let mut children = Vec::with_capacity(3);
        // One that stopped has nowhere else to say so while it is folded.
        if unfinished > 0 {
            let stopped = format!(", {unfinished} not finished");
            name.push_str(&stopped);
            if self.room.text {
                label.push_str(&stopped);
            } else {
                children.push(crate::sidebar::attention_mark(
                    crate::sidebar::AttentionState::Failed,
                    design::COMPACT_ICON_SIZE,
                ));
            }
        }
        children.push(
            design::caption(label)
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
        );
        children.push(chevron(open));
        widget::button::custom(
            widget::row::with_children(children)
                .spacing(space::XXS)
                .align_y(Alignment::Center),
        )
        .name(name)
        .class(control_style(false, None))
        .padding([space::XXS, space::XS])
        .on_press_maybe(self.enabled.then_some(Action::ToggleHelpers(row.id)))
        .into()
    }

    /// When the agent last did something, and the calendar that says so.
    fn at(self, row: &Row) -> Option<(Calendar, jiff::Timestamp)> {
        let at = row.at.and_then(timestamp_ms)?;
        Some((Calendar::at_unix_ms(self.state.now_ms), at))
    }

    /// The time, in full in a tooltip of its own when `tipped`.
    fn time(self, row: &Row, tipped: bool) -> Element<'a, Action> {
        let Some((calendar, at)) = self.at(row) else {
            return iced::widget::Space::new().width(Length::Fixed(TIME)).into();
        };
        let short =
            design::caption(calendar.compact(at).text).wrapping(iced::widget::text::Wrapping::None);
        widget::container(if tipped {
            crate::interaction::tooltip(short, calendar.full(at))
        } else {
            short.into()
        })
        .width(Length::Fixed(TIME))
        .align_x(Alignment::End)
        .into()
    }

    fn older(self, count: usize, open: bool) -> Element<'a, Action> {
        let label = format!("{count} older");
        let name = format!("{} {label}", if open { "Hide" } else { "Show" });
        self.button(
            widget::row::with_children(vec![
                widget::container(chevron(open))
                    .center_x(Length::Fixed(list::ICON))
                    .into(),
                design::caption(label).into(),
            ])
            .spacing(space::S)
            .align_y(Alignment::Center),
            Spot::Older,
            name,
            Padding::from([0.0, list::INSET]),
            Action::ToggleOlder,
        )
    }

    fn button(
        self,
        content: impl Into<Element<'a, Action>>,
        spot: Spot,
        name: String,
        padding: Padding,
        press: Action,
    ) -> Element<'a, Action> {
        let button = widget::button::custom(
            widget::container(content)
                .width(Length::Fill)
                .center_y(Length::Fill),
        )
        .name(name)
        .id(row_id(spot))
        .class(crate::sidebar::sidebar_button_style(false))
        .padding(padding)
        .width(Length::Fill)
        .height(Length::Fixed(ROW))
        .on_press_maybe(self.enabled.then_some(press));
        let enabled = self.enabled;
        crate::interaction::focused_key(button, move |event| {
            arrow_key(event, Some(spot)).filter(|_| enabled)
        })
    }
}

fn heading<'a>(group: Group, count: usize) -> Element<'a, Action> {
    widget::container(
        widget::row::with_children(vec![
            design::section_heading(group.title()).into(),
            design::caption(count.to_string())
                .class(cosmic::theme::Text::Custom(design::faint_text))
                .into(),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center),
    )
    .padding(Padding::from([space::XS, list::INSET]))
    .height(Length::Fixed(HEADING))
    .width(Length::Fill)
    .align_y(Alignment::End)
    .into()
}

fn chevron<'a>(open: bool) -> Element<'a, Action> {
    crate::ui_controls::passive_icon(
        if open {
            Icon::ChevronDown
        } else {
            Icon::ChevronRight
        }
        .handle(),
        design::COMPACT_ICON_SIZE,
    )
}

/// What a screen reader says for a row: everything it shows, and the state
/// its icon stands for.
fn row_name(row: &Row, beneath: bool, time: Option<String>) -> String {
    let mut name = format!("Open {}", row.title);
    let mut say = |part: &str| {
        name.push_str(", ");
        name.push_str(part);
    };
    say(match row.group {
        Group::NeedsYou => "needs you",
        Group::NotFinished => "not finished",
        Group::Working => "working",
        Group::Done => "done",
    });
    if row.unread {
        say("unread");
    }
    if beneath {
        say("helper");
    }
    if let Some(text) = &row.text {
        say(text);
    }
    if let Some(goes_on) = &row.goes_on {
        say(goes_on);
    }
    if let Some(parent) = &row.helps {
        say(&format!("helper of {parent}"));
    }
    if let Some(pull_request) = &row.pull_request {
        say(&format!("pull request {pull_request}"));
    }
    if let Some(project) = &row.project {
        say(&format!("in {project}"));
    }
    if let Some(time) = time {
        say(&time);
    }
    name
}

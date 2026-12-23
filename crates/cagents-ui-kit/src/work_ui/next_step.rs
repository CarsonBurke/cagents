//! The Work pane's first view: what needs the person, what is ready to merge
//! and what goes on without them, a row for each piece of work.
//!
//! [`crate::work::next_step`] decides where a row stands and says why, so the
//! window never disagrees with the command line. The rows are worked out when
//! the board, who holds its cards, the filter or the minute changes, never
//! while drawing.
use std::borrow::Cow;

use cosmic::{
    Element,
    iced::{self, Alignment, Length, Padding},
    widget,
};

use super::{
    CardRef, Destination, Effect, Layout, Leading, State, Toned, glyph, leading_glyph, name_of,
    pr_destination, primary_destination, status_glyph, title,
};
use crate::{
    agent::Provider,
    design::{self, list, space},
    model::TerminalId,
    sidebar::AttentionState,
    ui_controls::{
        Calendar, FadeText, Holds, Icon, button,
        hover_reveal::{Region, lit_region},
        owned, placeholder,
    },
    work::{
        Item,
        holders::{Contributor, SendBack, Standing},
        next_step::{Going, Need, NextStep, next_step},
    },
};

/// A row's height where everything has room beside its title.
const ROW: f32 = 36.0;
/// And where why it stands there goes beneath the title.
const TALL_ROW: f32 = 56.0;
const HEADING: f32 = 40.0;
const NUMBER: f32 = 48.0;
const PROJECT: f32 = 104.0;
const TITLE_MIN: f32 = 200.0;
const TITLE_MAX: f32 = 380.0;
/// The pane widths from which a row is one line, and from which it also says
/// its project. The narrowest window leaves about 630 beside the sidebar.
const ONE_LINE_FROM: f32 = 700.0;
const PROJECT_FROM: f32 = 900.0;
/// The most of an agent's name a row shows, in characters.
const WHO_CHARS: usize = 28;
const WHO_CHARS_NARROW: usize = 16;

#[derive(Debug, Clone)]
pub enum Action {
    /// What pressing the row, or the button in it, did as it was drawn.
    Press(CardRef, Press),
    /// Move this many rows down the list, or up, starting from the row the
    /// key was pressed on. Tab moves focus without telling the view, so that
    /// is not always the row the arrows last left.
    Step { from: Option<CardRef>, by: isize },
    /// Open the row the keyboard is on.
    OpenCurrent,
}

/// What a press does, with everything the person saw of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Press {
    /// Goes to the agent's chat.
    Chat(TerminalId),
    Open(Destination),
    /// Drafts a chat about the pull request of this number, whose agent the
    /// person closed.
    StartAgent(u64),
    /// Asks about merging the pull request, seen at the commit `head`.
    Merge {
        url: String,
        head: String,
    },
}

/// The three places a row can stand, in the order they are shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Group {
    NeedsYou,
    Ready,
    UnderWay,
}

impl Group {
    const ALL: [Self; 3] = [Self::NeedsYou, Self::Ready, Self::UnderWay];

    const fn of(step: &NextStep) -> Self {
        match step {
            NextStep::NeedsYou(_) => Self::NeedsYou,
            NextStep::ReadyToMerge(_) => Self::Ready,
            NextStep::UnderWay(_) => Self::UnderWay,
        }
    }

    /// What its heading adds, quietly.
    const fn note(self) -> Option<&'static str> {
        match self {
            Self::NeedsYou => None,
            Self::Ready => Some("Nothing stands against it"),
            Self::UnderWay => Some("Goes on without you"),
        }
    }

    /// How many stand here, above the list.
    fn count(self, count: usize) -> String {
        match self {
            Self::NeedsYou if count == 1 => "1 needs you".into(),
            Self::NeedsYou => format!("{count} need you"),
            Self::Ready => format!("{count} ready to merge"),
            Self::UnderWay => format!("{count} under way"),
        }
    }
}

/// The agent on a piece of work.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Who {
    session: TerminalId,
    provider: Option<Provider>,
    name: String,
}

#[derive(Debug)]
struct Row {
    /// Its place on the board shown.
    index: usize,
    card: CardRef,
    step: NextStep,
    reason: String,
    who: Option<Who>,
    open: Option<Press>,
    /// The row's button.
    act: Option<(&'static str, Press)>,
}

impl Row {
    fn id(&self) -> widget::Id {
        row_id(&self.card)
    }
}

#[derive(Debug, Clone, Copy)]
enum Line {
    Heading {
        group: Group,
        heading: &'static str,
        count: usize,
    },
    /// By its place among the rows.
    Row(usize),
}

/// The list as last worked out.
#[derive(Debug, Default)]
pub(super) struct Prepared {
    lines: Vec<Line>,
    rows: Vec<Row>,
    counts: [usize; 3],
    /// The row the keyboard is on, and where it is, or was last listed.
    cursor: Option<CardRef>,
    cursor_at: usize,
    /// How often the rows were worked out, for tests: never while drawing.
    #[cfg(test)]
    pub(super) builds: u64,
}

impl Prepared {
    fn place(&self) -> Option<usize> {
        let cursor = self.cursor.as_ref()?;
        self.rows.iter().position(|row| row.card == *cursor)
    }

    /// Takes the rows to show, each group's together, with a heading above it.
    fn take(&mut self, mut rows: Vec<Row>) {
        self.cursor_at = self.place().unwrap_or(self.cursor_at);
        // Within a group they keep the board's order.
        rows.sort_by_key(|row| Group::of(&row.step) as usize);
        self.lines.clear();
        self.counts = [0; 3];
        for (index, row) in rows.iter().enumerate() {
            let group = Group::of(&row.step);
            if self.counts[group as usize] == 0 {
                self.lines.push(Line::Heading {
                    group,
                    heading: row.step.heading(),
                    count: 0,
                });
            }
            self.counts[group as usize] += 1;
            self.lines.push(Line::Row(index));
        }
        for line in &mut self.lines {
            if let Line::Heading { group, count, .. } = line {
                *count = self.counts[*group as usize];
            }
        }
        self.rows = rows;
    }
}

fn row_id(card: &CardRef) -> widget::Id {
    crate::ui_controls::listbox::option_id(format!("work.next.{:016x}", card.widget_key()))
}

/// What an arrow key does on the row `from`.
fn arrow_key(event: &iced::keyboard::Event, from: Option<&CardRef>) -> Option<Action> {
    use iced::keyboard::{Key, key::Named};
    let by = match plain_key(event)? {
        Key::Named(Named::ArrowDown) => 1,
        Key::Named(Named::ArrowUp) => -1,
        _ => return None,
    };
    Some(Action::Step {
        from: from.cloned(),
        by,
    })
}

/// The key `event` presses, unless a modifier makes it a shortcut.
fn plain_key(event: &iced::keyboard::Event) -> Option<iced::keyboard::Key<&str>> {
    match event {
        iced::keyboard::Event::KeyPressed { key, modifiers, .. }
            if !(modifiers.control() || modifiers.alt() || modifiers.logo()) =>
        {
            Some(key.as_ref())
        }
        _ => None,
    }
}

/// Whether the session that holds a card is there to go to.
fn on_it(holder: &Contributor) -> bool {
    !holder.moved_on
        && !matches!(
            holder.state,
            Standing::Exited | Standing::Closed | Standing::Unknown
        )
}

impl State {
    /// The key the view answers while it has the keyboard and nothing in it
    /// took the key.
    pub fn next_key(&self, event: &iced::keyboard::Event) -> Option<super::Action> {
        use iced::keyboard::{Key, key::Named};
        match plain_key(event)? {
            Key::Named(Named::Enter) => Some(Action::OpenCurrent),
            _ => arrow_key(event, None),
        }
        .map(super::Action::Next)
    }

    /// Works the rows out again, while the view shows and the daemon has said
    /// who holds what.
    pub(super) fn prepare_next(&mut self) {
        if self.layout != Layout::NextStep {
            if !self.next.lines.is_empty() {
                self.next.take(Vec::new());
            }
            return;
        }
        #[cfg(test)]
        {
            self.next.builds += 1;
        }
        let rows = self
            .visible_at()
            .filter_map(|(index, item)| self.next_row(index, item))
            .collect();
        self.next.take(rows);
    }

    fn next_row(&self, index: usize, item: &Item) -> Option<Row> {
        let card = CardRef::of(item);
        let holder = self.holders.as_ref()?.get(&card);
        let step = next_step(item, holder, self.send_back(item), self.now_unix_ms)?;
        let who = self.who(item, holder);
        let reason = match &step {
            NextStep::UnderWay(Going::Limited(Some(limit))) => who
                .as_ref()
                .and_then(|who| who.provider)
                .and_then(|provider| {
                    crate::agents_ui::out_of_usage(limit, provider, self.now_unix_ms)
                })
                .unwrap_or_else(|| step.reason()),
            step => step.reason(),
        };
        let chat = who.as_ref().map(|who| Press::Chat(who.session));
        let pull_request = pr_destination(item).map(Press::Open);
        let act = match &step {
            NextStep::NeedsYou(Need::Answer) => chat.clone().map(|chat| ("Answer", chat)),
            NextStep::NeedsYou(Need::Problem(SendBack::AgentClosed)) => item
                .pull_request
                .as_ref()
                .map(|pull_request| ("Start an agent", Press::StartAgent(pull_request.number))),
            NextStep::NeedsYou(Need::ChangesRequested) => {
                pull_request.clone().map(|open| ("Read review", open))
            }
            NextStep::NeedsYou(_) => chat.clone().map(|chat| ("Open chat", chat)),
            NextStep::ReadyToMerge(_) => item.pull_request.as_ref().map(|pull_request| {
                let merge = Press::Merge {
                    url: pull_request.url.clone(),
                    head: pull_request.head_oid.clone(),
                };
                ("Merge", merge)
            }),
            NextStep::UnderWay(_) => None,
        };
        Some(Row {
            index,
            card,
            step,
            reason,
            who,
            open: chat
                .or(pull_request)
                .or_else(|| primary_destination(item).map(Press::Open)),
            act,
        })
    }

    /// The agent on `item`: the one that waits or works there, else the one
    /// that did the work, else any other there.
    fn who(&self, item: &Item, holder: Option<&Contributor>) -> Option<Who> {
        let agents = super::urgent_sessions(item)
            .into_iter()
            .filter(|session| session.provider.is_some())
            .collect::<Vec<_>>();
        let first = agents.first();
        let busy = first.filter(|agent| agent.state.is_unfinished());
        let holder = holder.filter(|holder| on_it(holder));
        // A holder in the card's own checkout is named as the board names it.
        let there = holder.and_then(|holder| {
            agents
                .iter()
                .find(|session| session.id == holder.session)
        });
        let names = self.untitled_session_names(item);
        let label = |name: &str, provider: Option<Provider>| {
            // An agent often names the work: once is enough.
            if name == title(item) {
                provider.map_or("An agent", Provider::label).to_owned()
            } else {
                name.to_owned()
            }
        };
        let session = busy
            .or(there)
            .or_else(|| first.filter(|_| holder.is_none()));
        if let Some(session) = session {
            return Some(Who {
                session: session.id,
                provider: session.provider,
                name: label(name_of(&names, session), session.provider),
            });
        }
        let holder = holder?;
        let name = holder
            .title
            .as_deref()
            .or(holder.provider.map(Provider::label))
            .unwrap_or("An agent");
        Some(Who {
            session: holder.session,
            provider: holder.provider,
            name: label(name, holder.provider),
        })
    }

    pub(super) fn update_next(&mut self, action: Action) -> Option<Effect> {
        match action {
            Action::Press(card, press) => {
                // The row may have changed since it was drawn.
                let row = self.next.rows.iter().find(|row| row.card == card)?;
                if row.open.as_ref() != Some(&press)
                    && row.act.as_ref().is_none_or(|(_, act)| *act != press)
                {
                    return None;
                }
                self.next.cursor = Some(card.clone());
                self.press(card, press)
            }
            Action::OpenCurrent => {
                let row = &self.next.rows[self.next.place()?];
                self.press(row.card.clone(), row.open.clone()?)
            }
            Action::Step { from, by } => {
                if let Some(from) = from {
                    self.next.cursor = Some(from);
                }
                let last = self.next.rows.len().checked_sub(1)?;
                let at = match (self.next.place(), &self.next.cursor) {
                    (Some(place), _) => place.saturating_add_signed(by),
                    // Its row has gone, and the one below has taken its place.
                    (None, Some(_)) => self
                        .next
                        .cursor_at
                        .saturating_add_signed(by - isize::from(by > 0)),
                    (None, None) => 0,
                };
                let row = &self.next.rows[at.min(last)];
                self.next.cursor = Some(row.card.clone());
                Some(Effect::Focus(row.id()))
            }
        }
    }

    fn press(&self, card: CardRef, press: Press) -> Option<Effect> {
        Some(match press {
            Press::Chat(session) => Effect::FocusSession(session),
            Press::Open(Destination::PullRequest { number, url }) => Effect::OpenPullRequest {
                project: card.project,
                number,
                url,
            },
            Press::Open(Destination::Worktree(path)) => Effect::OpenWorktree {
                project: card.project,
                path,
            },
            Press::StartAgent(number) => {
                let worktree = self.item(&card)?.worktree.as_ref();
                Effect::StartAgent {
                    number,
                    worktree: worktree.map(|worktree| worktree.path.clone()),
                    project: card.project,
                }
            }
            Press::Merge { url, head } => Effect::Merge { url, head },
        })
    }

    /// How many rows stand in each place, with what asks something of the
    /// person in full ink.
    pub(super) fn next_counts(&self) -> Option<Element<'_, super::Action>> {
        let mut parts: Vec<Element<'_, super::Action>> = Vec::with_capacity(5);
        for (group, count) in Group::ALL.into_iter().zip(self.next.counts) {
            if count == 0 {
                continue;
            }
            let muted = || cosmic::theme::Text::Custom(design::muted_text);
            if !parts.is_empty() {
                parts.push(design::body("·").class(muted()).into());
            }
            let words = group.count(count);
            let words = match group {
                Group::NeedsYou | Group::Ready => design::heading(words),
                Group::UnderWay => design::body(words).class(muted()),
            };
            parts.push(words.wrapping(iced::widget::text::Wrapping::None).into());
        }
        (!parts.is_empty()).then(|| {
            widget::row::with_children(parts)
                .spacing(space::XS)
                .align_y(Alignment::Center)
                .into()
        })
    }

    pub(super) fn next_view(&self, width: f32, modal_open: bool) -> Element<'_, super::Action> {
        if self.next.rows.is_empty() {
            return self.nothing_next(modal_open);
        }
        let rows = Rows {
            state: self,
            room: Room::of(width),
            enabled: !modal_open,
        };
        let keys = self
            .next
            .lines
            .iter()
            .map(|line| match line {
                Line::Heading { group, .. } => *group as u64,
                Line::Row(row) => self.next.rows[*row].card.widget_key(),
            })
            .collect();
        // The rows are the options of a list box, which the keyboard moves
        // focus through; only those near view are built, so each says where
        // it is among them all.
        let list = crate::ui_controls::listbox::listbox(
            crate::ui_controls::culled_column(keys, move |index| rows.line(index))
                .estimate(rows.room.height())
                .keep_built(self.next.cursor.as_ref().map(CardRef::widget_key)),
            crate::ui_controls::listbox::option_id("work.next.options"),
            "Next step",
        );
        // A row the keyboard moves to scrolls into view as it takes focus.
        crate::interaction::reveal_focus(crate::interaction::overflow_fade_y(
            crate::ui_controls::keep_in_place(
                widget::scrollable(
                    widget::container(list).padding(design::list::scroll_padding(space::S)),
                )
                .direction(iced::widget::scrollable::Direction::Vertical(
                    design::scrollbar(),
                ))
                .width(Length::Fill)
                .height(Length::Fill),
            ),
            design::base,
        ))
    }

    /// Nothing is under way and nothing waits: where the rest of the work is.
    fn nothing_next(&self, modal_open: bool) -> Element<'_, super::Action> {
        if self.visible().next().is_none() {
            return self.no_match();
        }
        placeholder("Nothing needs you")
            .icon(Icon::Check.handle())
            .detail(
                "Nothing is ready to merge or under way either. Drafts and branches without a pull request are on the board.",
            )
            .action(
                button::secondary("Open the board").on_press_maybe(
                    (!modal_open).then_some(super::Action::Layout(Layout::Board)),
                ),
            )
            .into()
    }
}

/// What a row draws in a pane this wide.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Room {
    /// The title's width where the row is one line.
    title: Option<f32>,
    project: bool,
    who: usize,
}

impl Room {
    fn of(width: f32) -> Self {
        Self {
            title: (width >= ONE_LINE_FROM)
                .then_some((width * 0.3).clamp(TITLE_MIN, TITLE_MAX)),
            project: width >= PROJECT_FROM,
            who: if width >= PROJECT_FROM {
                WHO_CHARS
            } else {
                WHO_CHARS_NARROW
            },
        }
    }

    const fn height(self) -> f32 {
        if self.title.is_some() { ROW } else { TALL_ROW }
    }
}

#[derive(Clone, Copy)]
struct Rows<'a> {
    state: &'a State,
    room: Room,
    enabled: bool,
}

impl<'a> Rows<'a> {
    fn line(self, index: usize) -> Element<'a, super::Action> {
        let next = &self.state.next;
        match next.lines[index] {
            Line::Heading {
                group,
                heading,
                count,
            } => heading_line(group, heading, count),
            Line::Row(at) => {
                let row = &next.rows[at];
                crate::ui_controls::listbox::option_of(
                    owned(row.card.clone(), self.row(row)),
                    next.cursor.as_ref() == Some(&row.card),
                    at,
                    next.rows.len(),
                )
            }
        }
    }

    fn row(self, row: &'a Row) -> Element<'a, super::Action> {
        // The rows are worked out again with the board they are drawn from.
        let Some(item) = self
            .state
            .board
            .as_ref()
            .and_then(|board| board.items.get(row.index))
        else {
            return widget::Space::new().into();
        };
        let region = Region::new();
        let holds = self.state.card_holds(&row.card, item).0;
        let words = crate::ui_controls::fade_text(row.reason.as_str())
            .class(cosmic::theme::Text::Custom(design::muted_text))
            .width(Length::Fill);
        let who = row.who.as_ref().map(|who| self.who(who));
        let number = item.pull_request.as_ref().map(|pull_request| {
            design::caption(format!("#{}", pull_request.number))
                .wrapping(iced::widget::text::Wrapping::None)
        });
        let act = row.act.as_ref().map(|act| self.act(row, item, act, &region));
        let mark = widget::container(mark(row, item, holds))
            .center_x(Length::Fixed(list::ICON))
            .into();
        let content: Element<'a, super::Action> = if let Some(width) = self.room.title {
            let mut parts = vec![
                mark,
                crate::ui_controls::fade_text(title(item))
                    .width(Length::Fixed(width))
                    .into(),
                words.into(),
            ];
            parts.extend(who);
            parts.extend(act);
            parts.push(
                widget::container(
                    number.map_or_else(|| widget::Space::new().into(), Element::from),
                )
                .width(Length::Fixed(NUMBER))
                .align_x(Alignment::End)
                .into(),
            );
            if self.shows_project() {
                parts.push(
                    FadeText::caption(item.project_name.as_str())
                        .width(Length::Fixed(PROJECT))
                        .into(),
                );
            }
            parts.push(self.state.age(item));
            widget::row::with_children(parts)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into()
        } else {
            let mut below: Vec<Element<'a, super::Action>> = vec![words.into()];
            below.extend(who);
            below.extend(number.map(Element::from));
            let mut beside: Vec<Element<'a, super::Action>> = vec![
                mark,
                widget::column::with_children(vec![
                    crate::ui_controls::fade_text(title(item))
                        .width(Length::Fill)
                        .into(),
                    widget::row::with_children(below)
                        .spacing(space::S)
                        .align_y(Alignment::Center)
                        .into(),
                ])
                .width(Length::Fill)
                .into(),
            ];
            beside.extend(act);
            widget::row::with_children(beside)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into()
        };
        let pressed = |press: &Press| {
            super::Action::Next(Action::Press(row.card.clone(), press.clone()))
        };
        let button = widget::button::custom(
            widget::container(content)
                .width(Length::Fill)
                .center_y(Length::Fill),
        )
        .name(self.name(row, item))
        .id(row.id())
        .class(crate::sidebar::sidebar_button_style(false))
        .padding([0.0, list::INSET])
        .width(Length::Fill)
        .height(Length::Fixed(self.room.height()))
        .on_press_maybe(row.open.as_ref().filter(|_| self.enabled).map(pressed));
        // What the row has no room for. The same wrapper either way, so it
        // keeps the keyboard as the pane grows.
        let hidden = self.hidden(row, item);
        let button = if hidden.is_empty() {
            crate::interaction::tipless_tooltip(button)
        } else {
            crate::interaction::tooltip(button, hidden)
        };
        let card = &row.card;
        let enabled = self.enabled;
        lit_region(
            crate::interaction::focused_key(button, move |event| {
                arrow_key(event, Some(card))
                    .filter(|_| enabled)
                    .map(super::Action::Next)
            }),
            &region,
        )
    }

    fn shows_project(self) -> bool {
        self.room.project && self.state.scope.is_none()
    }

    fn who(self, who: &'a Who) -> Element<'a, super::Action> {
        let icon = who
            .provider
            .map_or_else(|| Icon::Agent.handle(), crate::ui_controls::provider_icon);
        widget::row::with_children(vec![
            crate::ui_controls::passive_icon(icon, design::COMPACT_ICON_SIZE),
            FadeText::caption(who.name.as_str())
                .limit(self.room.who)
                .into(),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .into()
    }

    /// The row's one button. Merge stands out only on the row the person is
    /// on, so a list of them isn't a wall of the strongest control there is.
    fn act(
        self,
        row: &'a Row,
        item: &Item,
        (label, press): &'a (&'static str, Press),
        region: &Region,
    ) -> Element<'a, super::Action> {
        let act = button::secondary(*label)
            .name(match &item.pull_request {
                Some(pull_request) => {
                    format!("{label}: {}, #{}", title(item), pull_request.number)
                }
                None => format!("{label}: {}", title(item)),
            })
            .on_press_maybe(self.enabled.then(|| {
                super::Action::Next(Action::Press(row.card.clone(), press.clone()))
            }));
        match press {
            Press::Merge { .. } => act.primary_while_lit(region),
            _ => act,
        }
        .into()
    }

    fn when(self, item: &Item) -> Option<String> {
        let at = Some(super::activity_at(item)).filter(|at| *at != 0)?;
        let at = crate::ui_controls::timestamp_ms(at)?;
        Some(
            Calendar::at_unix_ms(self.state.now_unix_ms)
                .compact(at)
                .text,
        )
    }

    /// What the row has no room to show.
    fn hidden(self, row: &Row, item: &Item) -> String {
        let who = row
            .who
            .as_ref()
            .filter(|who| who.name.chars().count() > self.room.who)
            .map(|who| Cow::Borrowed(who.name.as_str()));
        let project = (!self.shows_project() && self.state.scope.is_none())
            .then(|| Cow::Borrowed(item.project_name.as_str()));
        let when = self
            .room
            .title
            .is_none()
            .then(|| self.when(item))
            .flatten()
            .map(Cow::Owned);
        [who, project, when]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ")
    }

    /// What a screen reader says for the row: everything it shows.
    fn name(self, row: &Row, item: &Item) -> String {
        let mut said = vec![format!("Open {}", title(item))];
        if let Some(pull_request) = &item.pull_request {
            said.push(format!("#{}", pull_request.number));
        }
        said.push(row.step.heading().to_lowercase());
        said.push(row.reason.clone());
        said.extend(row.who.as_ref().map(|who| format!("with {}", who.name)));
        said.push(format!("in {}", item.project_name));
        said.extend(self.when(item));
        said.join(", ")
    }
}

/// What leads a row: an agent's state where that is why it stands there, else
/// the pull request's.
fn mark<'a>(row: &Row, item: &Item, holds: Holds) -> Element<'a, super::Action> {
    let attention =
        |state| crate::sidebar::attention_mark(state, design::ROW_ICON_SIZE);
    let muted: Toned = design::muted_color;
    match (&row.step, Leading::of(item)) {
        (NextStep::NeedsYou(Need::Answer), Leading::Waiting(_))
        | (NextStep::UnderWay(Going::AtWork), Leading::Working | Leading::Background) => {
            leading_glyph(item, holds)
        }
        // The agent that holds the work may be anywhere.
        (NextStep::NeedsYou(Need::Answer), _) => attention(AttentionState::Waiting),
        (NextStep::UnderWay(Going::AtWork), _) => attention(AttentionState::Working),
        (NextStep::NeedsYou(_), _) => glyph(Icon::Attention, design::warning_color),
        (NextStep::UnderWay(Going::Limited(_)), _) => attention(AttentionState::Limited),
        (NextStep::UnderWay(Going::ChecksRunning(_) | Going::ChecksMayStart), _) => {
            glyph(Icon::CheckRunning, muted)
        }
        _ => status_glyph(item, holds),
    }
}

fn heading_line<'a>(
    group: Group,
    heading: &'static str,
    count: usize,
) -> Element<'a, super::Action> {
    let faint = || cosmic::theme::Text::Custom(design::faint_text);
    let mut parts = vec![
        design::section_heading(heading).into(),
        design::caption(count.to_string()).class(faint()).into(),
    ];
    parts.extend(
        group
            .note()
            .map(|note| FadeText::caption(note).class(faint()).into()),
    );
    widget::container(
        widget::row::with_children(parts)
            .spacing(space::S)
            .align_y(Alignment::Center),
    )
    .padding(Padding::from([space::XS, list::INSET]))
    .height(Length::Fixed(HEADING))
    .width(Length::Fill)
    .align_y(Alignment::End)
    .into()
}

#[cfg(test)]
mod tests;

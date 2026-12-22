//! Draws the Candidates list: what to look for, the work to go through, and
//! what can be done with the work selected.
//!
//! A row is read in a glance: what the work does, then the latest thing that
//! matters about it, with how much there is to read in columns that line up
//! down the list. Rows are built only near what is on screen, and everything
//! that costs more than a lookup was worked out in [`super::rows`] when the
//! work changed.

use std::{borrow::Cow, path::PathBuf};

use cosmic::{
    Element, Theme,
    iced::{self, Alignment, Length, Padding},
    widget,
};

use super::{
    Action, Chat, Cursor, DISPLAY_CONTROL_ID, FILTER_ID, LIST_ID, PROJECT_CONTROL_ID, Seen, State,
    author, candidates, files, fold_id, row_id,
    rows::{self, Fold, Group, GroupKey, Line, Row},
};
use crate::{
    agent::Provider,
    candidates::{Candidate, State as CandidateState},
    design::{self, space},
    interaction::{RichTip, tooltip},
    settings::{
        CandidateGroup, CandidateProperty, CandidateSort, CandidatesDisplay, PullRequestFilter,
    },
    sidebar::{AttentionState, WorktreePullRequestState},
    ui_controls::{
        self, Calendar, CheckState as Checked, ChecksSummary, Close, FadeText, Holds, Icon,
        MarkSweep, field, hover_reveal, icon_button,
        listbox::{listbox, option_id, walked_option_of},
        mark_sweep, owned, placeholder, pointer_moves_focus, popover, popover_choice, row_mark,
        segmented::{Segment, segmented_compact},
    },
    work::{CheckState, Item, PullRequest, PullRequestState, Review, Size, WorkSession as _},
    work_ui::{self, Layout, Toned, sized_glyph},
};

/// The narrowest the filter field may be before the controls after it wrap
/// beneath, and how much more it needs to name a conversation.
const FILTER_MIN_WIDTH: f32 = 176.0;
const CHIP_MIN_WIDTH: f32 = 132.0;
/// How much of a conversation's name the filter field shows.
const CHIP_NAME_CHARACTERS: usize = 28;
const MENU_WIDTH: f32 = 280.0;
const DISPLAY_MENU_WIDTH: f32 = 306.0;
/// How far apart the Display menu's switches are.
const SWITCH_HEIGHT: f32 = 28.0;

/// How tall a row is: what the work does, over a line about it.
const ROW_HEIGHT: f32 = 48.0;
const ROW_TOP: f32 = 5.0;
/// From a row's top to the middle of its title, where its mark is.
const TITLE_CENTER: f32 = ROW_TOP + design::LINE_BODY / 2.0;
/// The line that names a project over its rows.
const HEADING_HEIGHT: f32 = 32.0;
/// The line that folds the old rows away.
const OLD_HEIGHT: f32 = 26.0;
/// A row's leading edge, which holds its mark and is where it is selected.
/// The mark keeps to the list grid's icon column, and what follows starts on
/// its label column, under the text of the filter field.
const MARK_WIDTH: f32 = design::list::INSET + design::list::TEXT_INDENT;
/// Room for the agent on a row's work, whether or not there is one.
const AGENT_WIDTH: f32 = 22.0;
/// The most a figure or a sign takes at the caption size.
const FIGURE_WIDTH: f32 = 7.0;

pub(super) struct View<'a> {
    pub(super) state: &'a State,
    pub(super) work: &'a work_ui::State,
    pub(super) modal_open: bool,
    pub(super) daemon_health: &'a crate::daemon_health::State,
}

impl Clone for View<'_> {
    fn clone(&self) -> Self {
        *self
    }
}

impl Copy for View<'_> {}

impl<'a> View<'a> {
    pub(super) fn view(self) -> Element<'a, Action> {
        let mut parts = vec![
            // A button takes only Enter by itself; here Space would reach
            // the list and select the row behind it.
            crate::interaction::space_presses(self.header()),
            self.body(),
        ];
        parts.extend(self.selection_bar());
        widget::column::with_children(parts)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    /// An action the view offers while no dialog holds the window.
    fn gated(&self, action: Action) -> Option<Action> {
        (!self.modal_open).then_some(action)
    }

    /// What to look for and where, the kinds of work to narrow the list to,
    /// and what of it could not be read.
    pub(super) fn header(&self) -> Element<'a, Action> {
        let state = self.state;
        let min_width = if state.chat.is_some() {
            FILTER_MIN_WIDTH + CHIP_MIN_WIDTH
        } else {
            FILTER_MIN_WIDTH
        };
        let mut toolbar = ui_controls::field_toolbar(self.filter_field(), min_width);
        if let Some(picker) = self.project_picker() {
            toolbar = toolbar.push(picker);
        }
        let toolbar = toolbar
            .push(self.display_control())
            .push(
                work_ui::layout_switch(Layout::Candidates, true)
                    .map(|action| Action::Work(Box::new(action))),
            )
            .spacing(space::S)
            .line_spacing(space::XS)
            .line_height(design::PRIMARY_CONTROL_SIZE);
        let mut header = vec![toolbar.into()];
        if state.ready() && !state.rows.is_empty() {
            header.push(self.kinds());
        }
        header.extend(self.notice());
        header.extend(
            self.work
                .unread(state.filter.project.as_deref())
                .map(|unread| unread.map(|action| Action::Work(Box::new(action)))),
        );
        widget::container(widget::column::with_children(header).spacing(space::XS))
            .padding(space::S)
            .width(Length::Fill)
            .into()
    }

    fn filter_field(&self) -> Element<'a, Action> {
        let state = self.state;
        let name = match state.counts.all {
            0 => "Filter candidates".to_owned(),
            count => format!("Filter {}", candidates(count)),
        };
        let query = state.filter.query.as_str();
        let mut field = match &state.chat {
            Some(chat) => ui_controls::field::search_within("Filter", query, self.chip(chat)),
            None => ui_controls::field::search(name, query),
        }
        .id(widget::Id::new(FILTER_ID))
        .width(Length::Fill);
        if !self.modal_open {
            field = field
                .on_input(Action::Query)
                .on_submit(|_| Action::OpenCurrent);
            if !state.filter.query.is_empty() {
                field = field.trailing_icon(ui_controls::field::clear(Action::ClearFilter));
            }
        }
        let leaves_chat = state.chat.is_some() && query.is_empty();
        crate::interaction::focused_key(field, move |event| {
            use iced::keyboard::{Event, Key, key::Named};
            match event {
                Event::KeyPressed {
                    key: Key::Named(Named::Escape),
                    ..
                } => Some(Action::ClearFilter),
                Event::KeyPressed {
                    key: Key::Named(Named::Backspace),
                    // Held down to empty the field, it stops there.
                    repeat: false,
                    ..
                } if leaves_chat => Some(Action::ShowRest { typing: true }),
                _ => None,
            }
        })
    }

    /// The conversation whose work is shown: its name moves there, and its
    /// cross shows everyone's again.
    fn chip(&self, chat: &'a Chat) -> Element<'a, Action> {
        let name = chat.name.as_str();
        let shown = match name.char_indices().nth(CHIP_NAME_CHARACTERS) {
            Some((end, _)) => Cow::Owned(format!("{}…", name[..end].trim_end())),
            None => Cow::Borrowed(name),
        };
        let mut label = Vec::with_capacity(2);
        label.extend(chat.provider.map(|provider| {
            ui_controls::passive_icon(
                ui_controls::provider_icon(provider),
                design::COMPACT_ICON_SIZE,
            )
        }));
        label.push(
            design::caption(shown)
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
        );
        let open = widget::button::custom(
            widget::container(
                widget::row::with_children(label)
                    .spacing(space::XS)
                    .align_y(Alignment::Center),
            )
            .center_y(Length::Fill),
        )
        .name(format!("Open the chat {name}"))
        .class(ui_controls::control_style(false, None))
        .padding(Padding::ZERO.left(space::XS))
        .height(Length::Fill)
        .on_press_maybe(self.gated(Action::OpenChat));
        let close = widget::button::custom(
            widget::container(widget::icon(Icon::Close.handle()).size(design::COMPACT_ICON_SIZE))
                .center(Length::Fill),
        )
        .name("Show everything")
        .class(ui_controls::control_style(false, None))
        .padding(0)
        .width(design::LINE_BODY)
        .height(Length::Fill)
        .on_press_maybe(self.gated(Action::ShowRest { typing: true }));
        widget::container(
            widget::row::with_children(vec![
                tooltip(open, format!("Open the chat\n{name}")),
                tooltip(close, "Show everything"),
            ])
            .spacing(space::XXS),
        )
        .class(design::surface(
            Some(|theme| design::ink_tint(theme, 0.10)),
            [design::RADIUS_XS; 4],
            false,
        ))
        .into()
    }

    /// The project shown, opening the projects there is work in. With one
    /// project there is nothing to choose.
    fn project_picker(&self) -> Option<Element<'a, Action>> {
        let state = self.state;
        let chosen = &state.filter.project;
        let projects = state.projects();
        if projects.len() < 2 && chosen.is_none() {
            return None;
        }
        let name = chosen
            .as_ref()
            .map_or(Cow::Borrowed("All projects"), |project| {
                state.facts.project_name(project)
            });
        Some(self.menu(
            PROJECT_CONTROL_ID,
            name,
            "Choose project",
            move || {
                let all: usize = projects.iter().map(|(_, count)| *count).sum();
                let mut items = vec![owned(
                    None::<PathBuf>,
                    popover_choice(
                        Icon::Grid.handle(),
                        "All projects",
                        candidates(all),
                        chosen.is_none(),
                        Action::Project(None),
                    ),
                )];
                items.extend(projects.into_iter().map(|(project, count)| {
                    owned(
                        Some(project.to_owned()),
                        popover_choice(
                            self.picture(project),
                            state.facts.project_name(project),
                            candidates(count),
                            chosen.as_deref() == Some(project),
                            Action::Project(Some(project.to_owned())),
                        ),
                    )
                }));
                widget::scrollable(pointer_moves_focus(
                    widget::column::with_children(items).width(MENU_WIDTH),
                ))
                .height(Length::Shrink)
                .into()
            },
            Action::ProjectMenu,
        ))
    }

    /// A menu button: the choice it shows, opening the choices.
    fn menu(
        &self,
        id: &'static str,
        label: impl Into<Cow<'a, str>> + 'a,
        name: &'static str,
        content: impl FnOnce() -> Element<'a, Action>,
        toggle: fn(bool) -> Action,
    ) -> Element<'a, Action> {
        let open = self.state.menu == Some(id) && !self.modal_open;
        let anchor = widget::button::custom(
            widget::row::with_children(vec![
                design::body(label)
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
                widget::icon(Icon::ChevronDown.handle())
                    .size(design::COMPACT_ICON_SIZE)
                    .into(),
            ])
            .spacing(space::XS)
            .align_y(Alignment::Center),
        )
        .name(name)
        .id(widget::Id::new(id))
        .class(ui_controls::control_style(open, None))
        .padding([space::XS, space::S])
        .on_press_maybe(self.gated(toggle(!open)));
        popover(
            tooltip(anchor, name),
            open.then(content),
            widget::popover::Position::Bottom,
            Close::new(toggle(false), widget::Id::new(id), Action::Dismiss),
        )
    }

    /// Opens what each row says, and what the list is sorted and grouped by.
    fn display_control(&self) -> Element<'a, Action> {
        let open = self.state.menu == Some(DISPLAY_CONTROL_ID) && !self.modal_open;
        popover(
            icon_button(Icon::Sliders, "Display")
                .id(widget::Id::new(DISPLAY_CONTROL_ID))
                .pressed(open)
                .on_press_maybe(self.gated(Action::DisplayMenu(!open))),
            open.then(|| self.display_menu()),
            widget::popover::Position::Bottom,
            Close::new(
                Action::DisplayMenu(false),
                widget::Id::new(DISPLAY_CONTROL_ID),
                Action::Dismiss,
            ),
        )
    }

    /// The menu stays open while its switches are pressed, and the rows
    /// change behind it.
    fn display_menu(&self) -> Element<'a, Action> {
        let display = &self.state.display;
        let (started, offered): (Vec<_>, Vec<_>) = CandidateProperty::ALL
            .into_iter()
            .partition(|property| property.default_shown());
        let switches = |properties: Vec<CandidateProperty>| -> Element<'a, Action> {
            let switches = properties.into_iter().map(|property| {
                widget::container(
                    field::checkbox(display.shows(property))
                        .label(property.label())
                        .width(Length::Fill)
                        .on_toggle(move |shown| Action::Show(property, shown)),
                )
                .center_y(SWITCH_HEIGHT)
                .into()
            });
            widget::column::with_children(switches.collect::<Vec<Element<'a, Action>>>())
                .width(Length::Fill)
                .into()
        };
        let choice = |name: &'static str, segments: Vec<Segment<'a, Action>>| {
            widget::row::with_children(vec![
                design::body(name).width(Length::Fill).into(),
                segmented_compact(segments),
            ])
            .align_y(Alignment::Center)
        };
        let sorts = [
            (
                CandidateSort::Changed,
                "Changed",
                "Last changed first",
                "Last changed last",
            ),
            (
                CandidateSort::Created,
                "Created",
                "Newest first",
                "Oldest first",
            ),
            (
                CandidateSort::Size,
                "Size",
                "Largest first",
                "Smallest first",
            ),
        ]
        .map(|(sort, name, forward, back)| {
            let chosen = display.sort == sort;
            let (order, arrow) = if chosen && display.reversed {
                (back, Icon::ChevronUp)
            } else {
                (forward, Icon::ChevronDown)
            };
            let segment = Segment::new(name, chosen)
                .name(format!("{name}, {}", order.to_lowercase()))
                .tooltip(order)
                .on_press(Action::Sort(sort));
            if chosen {
                segment.trailing(arrow)
            } else {
                segment
            }
        });
        let groups = [
            (CandidateGroup::Project, "Project"),
            (CandidateGroup::Kind, "Kind"),
            (CandidateGroup::None, "None"),
        ]
        .map(|(group, name)| {
            Segment::new(name, display.group == group).on_press(Action::Group(group))
        });
        widget::container(
            widget::column::with_children(vec![
                widget::row::with_children(vec![switches(started), switches(offered)])
                    .spacing(space::S)
                    .into(),
                choice("Sort", sorts.into()).into(),
                choice("Group", groups.into()).into(),
            ])
            .spacing(space::S),
        )
        .padding(space::S)
        .width(DISPLAY_MENU_WIDTH)
        .into()
    }

    /// Kinds of work to narrow the list to, each with how much there is.
    fn kinds(&self) -> Element<'a, Action> {
        let state = self.state;
        let counts = state.counts;
        let filter = &state.filter;
        let words = |text: Cow<'static, str>, on: bool| {
            design::body(text)
                .class(if on {
                    cosmic::theme::Text::Default
                } else {
                    cosmic::theme::Text::Custom(design::muted_text)
                })
                .wrapping(iced::widget::text::Wrapping::None)
        };
        let working = {
            let on = filter.worked_on;
            let mut label = vec![words("Working".into(), on).into()];
            if counts.worked_on > 0 {
                label.push(words(counts.worked_on.to_string().into(), on).into());
            }
            self.toggle(
                widget::row::with_children(label).spacing(space::XS),
                on,
                match counts.worked_on {
                    0 => "Only what an agent is on".to_owned(),
                    count => format!("Only what an agent is on, {}", candidates(count)),
                },
                "Only what an agent is on",
                // With nothing to show it only turns off again.
                (on || counts.worked_on > 0).then_some(Action::WorkedOn(!on)),
            )
        };
        let kind = |icon: Icon, tone: Toned, count: usize, choice, tip: &'static str| {
            let on = filter.pull_requests == choice;
            self.toggle(
                widget::row::with_children(vec![
                    sized_glyph(icon, tone, design::LEADING_ICON_SIZE),
                    words(count.to_string().into(), on).into(),
                ])
                .spacing(space::XS)
                .align_y(Alignment::Center),
                on,
                format!("{tip}, {}", candidates(count)),
                tip,
                Some(Action::PullRequests(if on {
                    PullRequestFilter::Any
                } else {
                    choice
                })),
            )
        };
        widget::row::with_children(vec![
            working,
            widget::Space::new().width(Length::Fill).into(),
            kind(
                Icon::Branch,
                design::muted_color,
                counts.local,
                PullRequestFilter::Without,
                "Only here, no pull request yet",
            ),
            kind(
                Icon::PullRequest,
                design::success_color,
                counts.pull_requests,
                PullRequestFilter::With,
                "Pull requests",
            ),
        ])
        .spacing(space::XXS)
        .align_y(Alignment::Center)
        .into()
    }

    /// A choice that is on or off, pressed while it narrows the list.
    fn toggle(
        &self,
        content: impl Into<Element<'a, Action>>,
        on: bool,
        name: String,
        tip: &'static str,
        action: Option<Action>,
    ) -> Element<'a, Action> {
        crate::interaction::pressed(
            tooltip(
                widget::button::custom(content)
                    .name(name)
                    .class(ui_controls::control_style(on, None))
                    .padding([space::XS, space::S])
                    .on_press_maybe(action.and_then(|action| self.gated(action))),
                tip,
            ),
            on,
        )
    }

    /// Says when what is listed stopped following the daemon.
    fn notice(&self) -> Option<Element<'a, Action>> {
        let state = self.state;
        if let Some(stale) = self.work.stale(self.modal_open, self.daemon_health) {
            return Some(stale.map(|action| Action::Work(Box::new(action))));
        }
        state.board.as_ref()?;
        Some(crate::live_read::stale_notice(
            "what was filed for review",
            state.list.read_ms(),
            state.now_ms,
            state.list.error()?,
            crate::live_read::Retry::of(&state.list, self.gated(Action::Refresh)),
            self.daemon_health,
        ))
    }

    fn body(&self) -> Element<'a, Action> {
        let state = self.state;
        if state.board.is_none() {
            return self
                .work
                .waiting(self.modal_open, self.daemon_health)
                .map(|action| Action::Work(Box::new(action)));
        }
        if !state.ready() {
            return match &state.chat {
                Some(_) if state.list.loaded() || state.list.error().is_some() => {
                    work_ui::reading_as("Reading what this chat did…")
                }
                Some(_) | None => work_ui::reading(),
            };
        }
        if state.lines.is_empty() {
            return self.empty();
        }
        let view = *self;
        let calendar = Calendar::at_unix_ms(state.now_ms.max(1));
        // The rows are the options of a list box, which the keyboard moves
        // focus through. Only those near view are built, so each says where
        // it is among them all, not counting the groups' names.
        let headings: Vec<usize> = state
            .lines
            .iter()
            .enumerate()
            .filter(|(_, line)| matches!(line, Line::Group(_)))
            .map(|(index, _)| index)
            .collect();
        let count = state.lines.len() - headings.len();
        // Tab stops on the line the keys act on, and it stays built.
        let stop = state.current().map(|(line, _)| line);
        let sweep = MarkSweep::new();
        let marks = sweep.clone();
        let list = listbox(
            ui_controls::culled_column(state.keys.clone(), move |index| {
                let place = index - headings.partition_point(|heading| *heading < index);
                let option = Place {
                    index: place,
                    count,
                    stop: stop == Some(index),
                };
                match state.lines[index] {
                    Line::Group(group) => view.heading(&state.listing.groups[group]),
                    Line::Row(row) => view.row(&state.rows[row], option, &calendar, &marks),
                    Line::Fold(fold) => view.fold(fold, option),
                }
            })
            .spacing(design::BORDER_WIDTH)
            .estimate(ROW_HEIGHT)
            .keep_built(stop.map(|line| state.keys[line])),
            option_id(LIST_ID),
            "Candidates",
        );
        let list = mark_sweep(list, &sweep).on_end(Action::CheckEnd);
        // A row the keyboard moves to scrolls into view as it takes focus.
        crate::interaction::reveal_focus(crate::interaction::overflow_fade_y(
            crate::interaction::track_scroll_y_changes_with_user_scroll(
                ui_controls::keep_in_place(
                    widget::scrollable(widget::container(list).padding(
                        design::with_vertical_rail(Padding::from([0.0, space::S]).bottom(space::L)),
                    ))
                    .id(widget::Id::new(LIST_ID))
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        design::scrollbar(),
                    ))
                    .width(Length::Fill)
                    .height(Length::Fill),
                ),
                &state.scroll_y,
                &state.scrolled,
            ),
            design::base,
        ))
    }

    /// Why nothing is listed. Work that only the choices in the header hide
    /// is one press away.
    fn empty(&self) -> Element<'a, Action> {
        let state = self.state;
        let query = state.filter.query.trim();
        let hidden = state.filter.typed().matches(&state.rows).contains(&true);
        if hidden || !query.is_empty() {
            let mut nothing = if query.is_empty() {
                placeholder(self.hiding()).icon(Icon::Inbox.handle())
            } else {
                placeholder(format!("Nothing matches “{query}”")).icon(Icon::Search.handle())
            };
            if hidden {
                nothing = nothing.action(
                    ui_controls::button::secondary("Show all")
                        .on_press_maybe(self.gated(Action::ShowAll)),
                );
            }
            return crate::interaction::space_presses(nothing);
        }
        if state.chat.is_some() {
            return placeholder("This chat has no work yet")
                .icon(Icon::Branch.handle())
                .detail("Worktrees it changes and pull requests it opens appear here.")
                .into();
        }
        if state
            .board
            .as_ref()
            .is_none_or(|board| board.projects.is_empty())
        {
            return placeholder("No Git projects are open")
                .icon(Icon::Branch.handle())
                .detail(
                    "Open a Git project and its worktrees, branches and pull requests appear here.",
                )
                .into();
        }
        placeholder("No candidates")
            .icon(Icon::DraftPullRequest.handle())
            .detail("Branches with changes of their own and your open pull requests appear here.")
            .into()
    }

    /// The choices in the header that leave nothing to list, in words.
    fn hiding(&self) -> Cow<'static, str> {
        let state = self.state;
        let nothing = match (state.filter.worked_on, state.filter.pull_requests) {
            (false, PullRequestFilter::Any)
                if state.chat.is_some() && state.filter.project.is_none() =>
            {
                "This chat has no work yet"
            }
            (false, PullRequestFilter::Any) => "Nothing",
            (false, PullRequestFilter::With) => "Nothing with a pull request",
            (false, PullRequestFilter::Without) => "Nothing without a pull request",
            (true, PullRequestFilter::Any) => "Nothing being worked on",
            (true, _) => return "Nothing matches these filters".into(),
        };
        match &state.filter.project {
            Some(project) => format!("{nothing} in {}", state.facts.project_name(project)).into(),
            None => nothing.into(),
        }
    }

    /// A project's picture as a glyph, or a folder where it has none.
    fn picture(&self, project: &std::path::Path) -> widget::icon::Handle {
        self.state.facts.avatars.get(project).map_or_else(
            || Icon::Folder.handle(),
            |avatar| widget::icon::Handle {
                symbolic: false,
                data: widget::icon::Data::Image(avatar.clone()),
            },
        )
    }

    /// A group's name over its rows, whose mark selects them all.
    fn heading(&self, group: &'a Group) -> Element<'a, Action> {
        let state = self.state;
        let (mark, name): (Element<'a, Action>, Cow<'a, str>) = match &group.key {
            GroupKey::Project(project) => (
                ui_controls::passive_icon(self.picture(project), design::LEADING_ICON_SIZE),
                state.facts.project_name(project),
            ),
            GroupKey::Kind { pull_request: true } => (
                sized_glyph(
                    Icon::PullRequest,
                    design::success_color,
                    design::LEADING_ICON_SIZE,
                ),
                "Pull requests".into(),
            ),
            GroupKey::Kind {
                pull_request: false,
            } => (branch_glyph(), "Local".into()),
            GroupKey::All => (branch_glyph(), "Everything".into()),
        };
        let total = group.rows.len();
        let selectable = || {
            group
                .rows
                .iter()
                .map(|row| &state.rows[*row])
                .filter(|row| row.selectable())
        };
        let picked = selectable()
            .filter(|row| state.selection.contains(&row.card))
            .count();
        let every = selectable().count();
        let words = |text: String, class: TextClass| {
            design::body(text)
                .class(cosmic::theme::Text::Custom(class))
                .wrapping(iced::widget::text::Wrapping::None)
        };
        let count: Element<'a, Action> = if picked == 0 {
            words(total.to_string(), design::muted_text).into()
        } else {
            widget::row::with_children(vec![
                words(picked.to_string(), design::accent_text).into(),
                words(format!(" of {total}"), design::muted_text).into(),
            ])
            .into()
        };
        widget::row::with_children(vec![
            row_mark(
                mark,
                Checked::of(picked, every),
                format!("Select all of {name}"),
            )
            .width(MARK_WIDTH)
            .on_press_maybe(
                (every > 0)
                    .then(|| Action::CheckGroup(group.key.clone()))
                    .and_then(|action| self.gated(action)),
            )
            .into(),
            design::body(name)
                .font(cosmic::font::semibold())
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
            widget::Space::new().width(space::S).into(),
            count,
        ])
        .align_y(Alignment::Center)
        .height(HEADING_HEIGHT)
        .into()
    }

    /// How much work was merged, or nobody touched for long, listing it below
    /// or folding it away.
    fn fold(&self, fold: Fold, place: Place) -> Element<'a, Action> {
        let unfolded = self.state.unfolds(fold);
        let number = self.state.listing.folded(fold).len();
        let (glyph, words) = match fold {
            Fold::Merged => (
                ui_controls::pull_request_state_glyph(
                    Some(WorktreePullRequestState::Merged),
                    design::LEADING_ICON_SIZE,
                ),
                "merged",
            ),
            Fold::Old => (
                ui_controls::passive_icon(Icon::History.handle(), design::LEADING_ICON_SIZE),
                "older",
            ),
        };
        let button = widget::button::custom(
            widget::row::with_children(vec![
                widget::container(glyph).center_x(MARK_WIDTH).into(),
                design::body(format!("{number} {words}"))
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
                widget::Space::new().width(space::XS).into(),
                ui_controls::passive_icon(
                    if unfolded {
                        Icon::ChevronDown
                    } else {
                        Icon::ChevronRight
                    }
                    .handle(),
                    design::COMPACT_ICON_SIZE,
                ),
            ])
            .height(Length::Fill)
            .align_y(Alignment::Center),
        )
        .name(format!(
            "{} {number} {words}",
            if unfolded { "Hide" } else { "Show" }
        ))
        .id(fold_id(fold))
        .class(row_style(
            self.state.cursor == Some(Cursor::Fold(fold)),
            false,
        ))
        .padding(0)
        .width(Length::Fill)
        .height(OLD_HEIGHT)
        .on_press_maybe(self.gated(Action::Fold(fold, !unfolded)));
        place.option(button, false)
    }

    /// A row: its mark, what the work does and when it last changed, the
    /// latest thing that matters about it, how much there is to read, and
    /// who is on it.
    fn row(
        &self,
        row: &'a Row,
        place: Place,
        calendar: &Calendar,
        sweep: &MarkSweep,
    ) -> Element<'a, Action> {
        let state = self.state;
        let entry = self.entry(row);
        let selected = state.selection.contains(&row.card);
        let current = matches!(&state.cursor, Some(Cursor::Card(card)) if *card == row.card);
        let words = self.words(&entry);

        let mut title = vec![
            // What the person hasn't opened as it is now stands out.
            if entry.unseen() {
                FadeText::heading(row.title.as_str()).font(cosmic::font::semibold())
            } else {
                ui_controls::fade_text(row.title.as_str())
            }
            .width(Length::Fill)
            .into(),
        ];
        let shows = |property| state.display.shows(property);
        let started = entry
            .started(calendar)
            .filter(|_| shows(CandidateProperty::Created));
        let touched = entry
            .touched(calendar)
            .filter(|_| shows(CandidateProperty::Date));
        let name = self.name(&entry, words.as_ref(), started.as_ref(), touched.as_ref());
        let quiet = |text: String| {
            design::caption(text)
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .wrapping(iced::widget::text::Wrapping::None)
        };
        let both = started.is_some() && touched.is_some();
        let mut dates: Vec<Element<'a, Action>> = Vec::with_capacity(3);
        for moment in started.into_iter().chain(touched) {
            if both && !dates.is_empty() {
                dates.push(quiet("→".to_owned()).into());
            }
            dates.push(tooltip(
                quiet(moment.short),
                RichTip::new(moment.said).note(moment.full),
            ));
        }
        if !dates.is_empty() {
            title.push(
                widget::row::with_children(dates)
                    .spacing(space::XS)
                    .align_y(Alignment::Center)
                    .into(),
            );
        }

        let mut about = Vec::with_capacity(8);
        if self.names_project(row) && state.facts.avatars.contains_key(&row.card.project) {
            about.push(tooltip(
                ui_controls::passive_icon(
                    self.picture(&row.card.project),
                    design::COMPACT_ICON_SIZE,
                ),
                state.facts.project_name(&row.card.project),
            ));
        }
        about.push(match words {
            Some(words) => words.line(),
            None => widget::Space::new().width(Length::Fill).into(),
        });
        about.extend(self.size(row));
        if shows(CandidateProperty::Checks) {
            about.push(entry.status());
        }
        if shows(CandidateProperty::Review) {
            about.push(entry.review());
        }
        if shows(CandidateProperty::Number) && state.figures.number > 0 {
            about.push(
                widget::container(quiet(
                    row.number
                        .map(|number| format!("#{number}"))
                        .unwrap_or_default(),
                ))
                .width((f32::from(state.figures.number) + 1.0) * FIGURE_WIDTH)
                .into(),
            );
        }

        let hover = hover_reveal::Region::new();
        let button = widget::button::custom(widget::row::with_children(vec![
            row_mark(entry.glyph(), selected, format!("Select {}", row.title))
                .region(&hover)
                .line_center(TITLE_CENTER)
                .width(MARK_WIDTH)
                .on_press_maybe(
                    row.selectable()
                        .then(|| Action::Check(row.card.clone()))
                        .and_then(|action| self.gated(action)),
                )
                .sweep(sweep, Action::CheckTo(row.card.clone()))
                .into(),
            widget::column::with_children(vec![
                widget::row::with_children(title)
                    .spacing(space::M)
                    .align_y(Alignment::Center)
                    .height(design::LINE_BODY)
                    .into(),
                widget::row::with_children(about)
                    .spacing(space::S)
                    .align_y(Alignment::Center)
                    .height(design::LINE_CAPTION)
                    .into(),
            ])
            .spacing(space::XXS)
            .padding(Padding::ZERO.top(ROW_TOP))
            .width(Length::Fill)
            .into(),
            widget::Space::new().width(space::S).into(),
            widget::container(self.agent(&entry))
                .center_x(AGENT_WIDTH)
                .center_y(Length::Fill)
                .into(),
        ]))
        .name(name)
        .id(row_id(&row.card))
        .class(row_style(current, selected))
        .padding(Padding::ZERO.right(space::S))
        .width(Length::Fill)
        .height(ROW_HEIGHT)
        .on_press_maybe(self.gated(Action::Click(row.card.clone())));
        place.option(
            owned(row.card.clone(), hover_reveal::region(button, &hover)),
            selected,
        )
    }

    /// Whether a row says which project it is of, being apart from its
    /// project's others.
    fn names_project(&self, row: &Row) -> bool {
        self.state.several_projects
            && (row.old || row.merged || self.state.display.group != CandidateGroup::Project)
    }

    /// Everything a row says, looked up.
    fn entry(&self, row: &'a Row) -> Entry<'a> {
        let state = self.state;
        let item = state.item(row);
        let filed = row.filed.and_then(|filed| state.candidates.get(filed));
        let pull_request = item
            .and_then(|item| Some((item, row.stands_for(item)?)))
            .map(|(item, pull_request)| {
                let (holds, evidence) = self.work.card_holds(&row.card, item);
                Known::new(pull_request.number, Some(pull_request), holds, evidence)
            })
            .or_else(|| {
                let listed = state.listed(row)?;
                let holds = self.work.holds_since(listed.observed_at_unix_ms);
                Some(Known::new(
                    listed.number,
                    listed.pull_request.as_ref(),
                    holds,
                    holds,
                ))
            });
        Entry {
            row,
            item,
            filed,
            pull_request,
        }
    }

    /// The latest thing that matters about a row's work: an agent there that
    /// waits for the person, what they left unsent, what stands in the way of
    /// landing it, and otherwise what it is about. Work that shares its title
    /// with other work says which it is first.
    fn words(&self, entry: &Entry<'a>) -> Option<Words<'a>> {
        let state = self.state;
        let row = entry.row;
        let mut lead = Vec::new();
        if self.names_project(row) && !state.facts.avatars.contains_key(&row.card.project) {
            lead.push(state.facts.project_name(&row.card.project).into_owned());
        }
        if (row.namesake || state.display.shows(CandidateProperty::Branch))
            && let Some(item) = entry.item
        {
            lead.push(work_ui::name(item).to_owned());
        }
        if state.display.shows(CandidateProperty::Author) {
            lead.extend(self.maker(entry).map(|maker| maker.label().to_owned()));
        }
        let waiting = entry
            .agent()
            .and_then(|session| AttentionState::of_activity(session.state))
            .filter(|state| state.waits_on_user());
        let unsent = entry
            .filed
            .and_then(|candidate| state.unsent.get(&candidate.id));
        let (text, class): (Cow<'a, str>, TextClass) = if let Some(waiting) = waiting {
            (waiting.look().label.into(), design::warning_text)
        } else if let Some(trouble) = entry.trouble().into_iter().next() {
            (trouble.into(), design::destructive_text)
        } else if let Some(unsent) = unsent {
            let words = if unsent.has_drafts() {
                "You have review comments you haven’t sent"
            } else {
                "You have feedback you haven’t sent"
            };
            (words.into(), design::accent_text)
        } else if matches!(
            entry.filed.map(|candidate| &candidate.state),
            Some(CandidateState::Queued { .. })
        ) {
            ("Queued for stewarding".into(), design::muted_text)
        } else {
            let filed = row
                .filed
                .and_then(|filed| state.summaries.get(filed)?.as_deref());
            (
                rows::summary(entry.item, filed).unwrap_or_default().into(),
                design::muted_text,
            )
        };
        (!lead.is_empty() || !text.is_empty()).then(|| Words {
            lead: lead.join(" · "),
            text,
            class,
        })
    }

    /// Lines added and removed and files changed, each in a column as wide as
    /// the longest number listed. A zero is left blank.
    fn size(&self, row: &Row) -> Vec<Element<'a, Action>> {
        let figures = self.state.figures;
        let size = &row.size;
        let lines = |sign: char, lines: u64, figures: u8, class| {
            (figures > 0).then(|| {
                widget::container(
                    design::caption(match lines {
                        0 => String::new(),
                        lines => format!("{sign}{lines}"),
                    })
                    .class(cosmic::theme::Text::Custom(class))
                    .wrapping(iced::widget::text::Wrapping::None),
                )
                .width((f32::from(figures) + 1.0) * FIGURE_WIDTH)
                .align_x(iced::alignment::Horizontal::Right)
                .into()
            })
        };
        let shows = |property| self.state.display.shows(property);
        let (added, removed) = if shows(CandidateProperty::Lines) {
            (
                lines('+', size.additions, figures.added, design::added_text),
                lines('−', size.deletions, figures.removed, design::removed_text),
            )
        } else {
            (None, None)
        };
        let changed = (figures.files > 0 && shows(CandidateProperty::Files)).then(|| {
            let mut count = Vec::new();
            if size.files > 0 {
                count.push(ui_controls::passive_icon(
                    Icon::Files.handle(),
                    design::COMPACT_ICON_SIZE,
                ));
                count.push(
                    design::caption(size.files.to_string())
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .wrapping(iced::widget::text::Wrapping::None)
                        .into(),
                );
            }
            widget::row::with_children(count)
                .spacing(space::XS)
                .align_y(Alignment::Center)
                .width(
                    f32::from(design::COMPACT_ICON_SIZE)
                        + space::XS
                        + f32::from(figures.files) * FIGURE_WIDTH,
                )
                .into()
        });
        [added, removed, changed].into_iter().flatten().collect()
    }

    /// The agent a row's work is from: the one there now, else whoever filed
    /// it, while they are still around.
    fn maker(&self, entry: &Entry<'a>) -> Option<Provider> {
        match entry.agent() {
            Some(session) => session.provider,
            None => author(entry.filed?, &self.state.sessions)?.provider,
        }
    }

    /// Who is on a row's work: turning while they are at it, asking for the
    /// person when they wait, and faint when they are done, where the list
    /// shows whose work it is.
    fn agent(&self, entry: &Entry<'a>) -> Element<'a, Action> {
        let done = || {
            self.maker(entry)
                .filter(|_| self.state.display.shows(CandidateProperty::Agent))
                .map_or_else(|| widget::Space::new().into(), resting)
        };
        let Some((item, session)) = entry.item.zip(entry.agent()) else {
            return done();
        };
        let mark = match AttentionState::of_activity(session.state) {
            Some(AttentionState::Working) => match session.provider {
                Some(provider) => iced::widget::Stack::with_children(vec![
                    ui_controls::activity_spinner(20.0, design::activity_color),
                    widget::container(provider_mark(provider, 11.0, 1.0))
                        .center(20.0)
                        .into(),
                ])
                .into(),
                None => ui_controls::activity_spinner(20.0, design::activity_color),
            },
            Some(state) => crate::sidebar::attention_mark(state, design::LEADING_ICON_SIZE),
            None => done(),
        };
        tooltip(mark, self.work.sessions_tip(item))
    }

    /// What a screen reader announces for a row: what pressing it opens, and
    /// what the row draws.
    fn name(
        &self,
        entry: &Entry<'a>,
        words: Option<&Words<'a>>,
        started: Option<&Moment>,
        touched: Option<&Moment>,
    ) -> String {
        let state = self.state;
        let row = entry.row;
        let mut name = vec![format!("Open {}", row.title)];
        if state.several_projects {
            name.push(state.facts.project_name(&row.card.project).into_owned());
        }
        match &entry.pull_request {
            Some(known) => name.push(known.said()),
            None => name.push("local".to_owned()),
        }
        if row.worked_on
            && let Some(AttentionState::Working) = entry
                .agent()
                .and_then(|session| AttentionState::of_activity(session.state))
        {
            name.push("an agent is working".to_owned());
        }
        if let Some(words) = words {
            name.extend((!words.lead.is_empty()).then(|| words.lead.clone()));
            name.extend((!words.text.is_empty()).then(|| words.text.to_string()));
        }
        // What its status mark says, but for what the line about it does.
        if state.display.shows(CandidateProperty::Checks) {
            name.extend(
                entry
                    .said()
                    .into_iter()
                    .filter(|said| words.is_none_or(|words| words.text != *said)),
            );
        }
        if state.display.shows(CandidateProperty::Review) {
            let review = entry.standing_review();
            name.extend(review.map(|review| ui_controls::review_label(review).to_owned()));
        }
        name.extend(size_words(&row.size, &state.display));
        name.extend(
            started
                .into_iter()
                .chain(touched)
                .map(|moment| moment.said.clone()),
        );
        name.join(", ")
    }

    /// What can be done with the work selected, at the foot of the list.
    pub(super) fn selection_bar(&self) -> Option<Element<'a, Action>> {
        let state = self.state;
        if state.selection.is_empty() {
            return None;
        }
        let count = state.selection.len();
        let mut selected = vec![
            design::body(format!("{count} selected"))
                .font(cosmic::font::semibold())
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
        ];
        if !state.selection.covers(&state.shown) {
            let all = format!("Select all {}", state.shown.len());
            selected.push(tooltip(
                widget::button::custom(
                    design::body(all.clone())
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .wrapping(iced::widget::text::Wrapping::None),
                )
                .name(all)
                .class(ui_controls::control_style(false, None))
                .padding([space::XS, space::S])
                .on_press_maybe(self.gated(Action::SelectAll)),
                RichTip::new("Select every row listed").shortcut("Ctrl+A"),
            ));
        }
        let mut toolbar = ui_controls::pane_toolbar(
            widget::row::with_children(selected)
                .spacing(space::XS)
                .align_y(Alignment::Center),
        );
        let dismissable = state.targets(rows::is_open).len();
        if state.dismissing {
            toolbar = toolbar.push(
                widget::row::with_children(vec![
                    ui_controls::activity_spinner(14.0, design::muted_color),
                    design::caption("Dismissing…")
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .into(),
                ])
                .spacing(space::XS)
                .align_y(Alignment::Center),
            );
        } else if dismissable > 0 {
            toolbar = toolbar.push(
                icon_button(
                    Icon::Delete,
                    if dismissable == count {
                        "Dismiss…".to_owned()
                    } else {
                        format!("Dismiss the {dismissable} filed for review…")
                    },
                )
                .on_press_maybe(self.gated(Action::DismissSelected)),
            );
        }
        let toolbar = toolbar
            .push(
                icon_button(Icon::Close, "Clear selection")
                    .chord(Some("Escape"))
                    .on_press_maybe(self.gated(Action::ClearSelection)),
            )
            .spacing(space::XS)
            .line_spacing(space::XS)
            .line_height(design::PRIMARY_CONTROL_SIZE);
        Some(crate::interaction::space_presses(
            widget::container(toolbar)
                .padding(Padding::from([space::XS, space::S]).left(space::L))
                .width(Length::Fill),
        ))
    }
}

/// A pull request, and how far what GitHub last said of it still holds.
struct Known<'a> {
    number: u64,
    /// What GitHub said, once anyone has asked.
    pull_request: Option<&'a PullRequest>,
    state: Option<WorktreePullRequestState>,
    holds: Holds,
    /// Whether it is open, and its checks and whether it merges are known as
    /// of now.
    confirmed: bool,
}

impl<'a> Known<'a> {
    fn new(
        number: u64,
        pull_request: Option<&'a PullRequest>,
        holds: Holds,
        evidence: Holds,
    ) -> Self {
        let state = pull_request.map(WorktreePullRequestState::from_work);
        let open =
            pull_request.is_some_and(|pull_request| pull_request.state == PullRequestState::Open);
        Self {
            number,
            pull_request,
            state,
            holds,
            confirmed: open
                && state.is_some_and(|state| holds.shows(state) && evidence.shows(state)),
        }
    }

    /// Which it is and what state it is in, as a sentence has it.
    fn said(&self) -> String {
        let words = match self.state {
            Some(state) => Cow::Owned(work_ui::pull_request_words_in_sentence(state, self.holds)),
            None => Cow::Borrowed("pull request"),
        };
        format!("{words} #{}", self.number)
    }
}

/// A row with what it is about looked up.
struct Entry<'a> {
    row: &'a Row,
    item: Option<&'a Item>,
    filed: Option<&'a Candidate>,
    /// Its pull request, unless that closed and work went on since.
    pull_request: Option<Known<'a>>,
}

impl<'a> Entry<'a> {
    /// Whether it was filed for review and the person hasn't opened it since
    /// it last changed.
    fn unseen(&self) -> bool {
        self.filed.is_some_and(|candidate| {
            rows::is_open(&candidate.state) && Seen::of(candidate) != Seen::Current
        })
    }

    /// The agent on it that most needs a look. A terminal without one is
    /// nobody.
    fn agent(&self) -> Option<&'a crate::work::Session> {
        work_ui::urgent_sessions(self.item?)
            .into_iter()
            .find(|session| session.is_agent())
    }

    fn glyph(&self) -> Element<'a, Action> {
        match &self.pull_request {
            Some(known) => ui_controls::pull_request_state_glyph(
                known.state.and_then(|state| known.holds.shown(Some(state))),
                design::LEADING_ICON_SIZE,
            ),
            None => branch_glyph(),
        }
    }

    /// What its reviewers said, while GitHub's word on them holds.
    fn standing_review(&self) -> Option<Review> {
        self.pull_request
            .as_ref()
            .filter(|known| known.confirmed)?
            .pull_request?
            .review
    }

    fn review(&self) -> Element<'a, Action> {
        widget::container(match self.standing_review() {
            Some(review) => {
                let (icon, tone) = ui_controls::review_look(review);
                tooltip(
                    sized_glyph(icon, tone, design::COMPACT_ICON_SIZE),
                    ui_controls::review_label(review),
                )
            }
            None => widget::Space::new().into(),
        })
        .center_x(f32::from(design::LEADING_ICON_SIZE))
        .into()
    }

    /// Its checks, while GitHub's word on them holds.
    fn checks(&self) -> Option<crate::work::Checks> {
        self.pull_request
            .as_ref()
            .filter(|known| known.confirmed)?
            .pull_request?
            .checks
    }

    /// What keeps it from landing, but for its checks.
    fn blocked(&self) -> Vec<String> {
        let mut blocked = Vec::new();
        match self.item.and_then(|item| item.dirty.as_ref()) {
            Some(dirty) if dirty.conflicted == 1 => blocked.push("1 conflicted file".to_owned()),
            Some(dirty) if dirty.conflicted > 1 => {
                blocked.push(format!("{} conflicted files", dirty.conflicted));
            }
            _ => {}
        }
        if self
            .pull_request
            .as_ref()
            .filter(|known| known.confirmed)
            .and_then(|known| known.pull_request)
            .is_some_and(|pull_request| pull_request.mergeable == Some(false))
        {
            blocked.push("Has merge conflicts".to_owned());
        }
        if let Some(error) = self.item.and_then(|item| item.error.as_ref()) {
            blocked.push(format!("Its status could not be read: {error}"));
        }
        blocked
    }

    /// What keeps it from landing, the worst first.
    fn trouble(&self) -> Vec<String> {
        let mut trouble = self.blocked();
        match self.checks().map_or(0, |checks| checks.failed) {
            0 => {}
            1 => trouble.push("1 check fails".to_owned()),
            failed => trouble.push(format!("{failed} checks fail")),
        }
        trouble
    }

    fn checks_summary(&self) -> Option<ChecksSummary> {
        self.checks().and_then(ChecksSummary::of_counts)
    }

    /// How many files have changes nobody committed.
    fn uncommitted(&self) -> Option<u32> {
        self.item
            .and_then(|item| item.dirty.as_ref())
            .map(|dirty| dirty.paths)
            .filter(|paths| *paths > 0)
    }

    /// All its status mark stands for: what keeps the work from landing, how
    /// its checks went, and changes nobody committed.
    fn said(&self) -> Vec<String> {
        let mut said = self.blocked();
        said.extend(self.checks_summary().map(|checks| checks.name()));
        said.extend(
            self.uncommitted()
                .map(|paths| ui_controls::uncommitted_label(u64::from(paths), "")),
        );
        said
    }

    /// The one mark that most needs a look, saying all there is on hover:
    /// what keeps the work from landing, checks still running, changes nobody
    /// committed, or that its checks passed.
    fn status(&self) -> Element<'a, Action> {
        let look = if !self.blocked().is_empty() {
            Some((Icon::Warning, design::destructive_color as Toned))
        } else {
            let uncommitted = self.uncommitted();
            match (&self.checks_summary(), uncommitted) {
                (Some(checks), Some(_))
                    if !matches!(checks.worst, CheckState::Failed | CheckState::Pending) =>
                {
                    None
                }
                (Some(checks), _) => Some(ui_controls::check_state_look(checks.worst)),
                (None, _) => None,
            }
            .or(uncommitted.map(|_| (Icon::Changes, design::muted_icon_color as Toned)))
        };
        let slot = widget::container(match look {
            Some((icon, tone)) => tooltip(
                sized_glyph(icon, tone, design::COMPACT_ICON_SIZE),
                self.said().join("\n"),
            ),
            None => widget::Space::new().into(),
        });
        slot.center_x(f32::from(design::LEADING_ICON_SIZE)).into()
    }

    /// When it last changed, and what that was.
    fn touched(&self, calendar: &Calendar) -> Option<Moment> {
        let at = ui_controls::recorded_ms(self.row.touched_ms)?;
        let what = match self.item {
            Some(item) => item
                .last_activity
                .filter(|activity| activity.at_unix_ms == self.row.touched_ms)
                .map_or("PR updated", |activity| {
                    work_ui::activity_label(activity.source)
                }),
            None => "Updated",
        };
        Some(Moment::of(what, at, calendar))
    }

    /// When it was started, as far as anyone recorded.
    fn started(&self, calendar: &Calendar) -> Option<Moment> {
        let at = ui_controls::recorded_ms(self.row.created_ms)?;
        Some(Moment::of("Started", at, calendar))
    }
}

/// Where a line is among those the keyboard stops on, and whether it is the
/// one Tab reaches.
#[derive(Clone, Copy)]
struct Place {
    index: usize,
    count: usize,
    stop: bool,
}

impl Place {
    fn option<'a>(
        self,
        content: impl Into<Element<'a, Action>>,
        selected: bool,
    ) -> Element<'a, Action> {
        walked_option_of(content, selected, self.stop, self.index, self.count)
    }
}

/// How much there is to read, in words: what the columns' figures show.
fn size_words(size: &Size, display: &CandidatesDisplay) -> Vec<String> {
    let lines = |count: u64, how: &str| {
        (count > 0 && display.shows(CandidateProperty::Lines)).then(|| match count {
            1 => format!("1 line {how}"),
            count => format!("{count} lines {how}"),
        })
    };
    let changed =
        (size.files > 0 && display.shows(CandidateProperty::Files)).then(|| files(size.files));
    changed
        .into_iter()
        .chain(lines(size.additions, "added"))
        .chain(lines(size.deletions, "removed"))
        .collect()
}

/// When something happened to a row's work: as its column has it, as a
/// sentence has it, and in full.
struct Moment {
    short: String,
    said: String,
    full: String,
}

impl Moment {
    fn of(what: &str, at: jiff::Timestamp, calendar: &Calendar) -> Self {
        Self {
            short: calendar.compact(at).text,
            said: format!("{what} {}", calendar.recent(at).in_sentence()),
            full: calendar.full(at),
        }
    }
}

/// The mark of work that is only here.
fn branch_glyph<'a>() -> Element<'a, Action> {
    sized_glyph(Icon::Branch, design::muted_color, design::LEADING_ICON_SIZE)
}

/// What a row's second line says: which work it is, where its title doesn't
/// tell, then the latest thing that matters about it, in that thing's tone.
struct Words<'a> {
    lead: String,
    text: Cow<'a, str>,
    class: TextClass,
}

/// How a run of text is drawn, read from the drawing theme.
type TextClass = fn(&Theme) -> iced::widget::text::Style;

impl<'a> Words<'a> {
    fn line(self) -> Element<'a, Action> {
        let class = cosmic::theme::Text::Custom(self.class);
        let line = match (self.lead.as_str(), self.text) {
            ("", text) => FadeText::caption(text).class(class),
            (lead, text) if text.is_empty() => FadeText::caption(lead.to_owned()),
            (lead, text) => {
                let line = format!("{lead} · {text}");
                let said = line.len() - text.len()..line.len();
                FadeText::caption(line).tint(said, class)
            }
        };
        line.size(design::TEXT_DESCRIPTION)
            .line_height(iced::widget::text::LineHeight::Absolute(
                design::LINE_CAPTION.into(),
            ))
            .width(Length::Fill)
            .into()
    }
}

/// An agent that isn't at work, or whoever filed this: there, and quiet.
fn resting<'a>(provider: Provider) -> Element<'a, Action> {
    provider_mark(provider, 13.0, 0.55)
}

fn provider_mark<'a>(provider: Provider, size: f32, opacity: f32) -> Element<'a, Action> {
    widget::container(
        widget::icon(ui_controls::provider_icon(provider))
            .width(Length::Fixed(size))
            .height(Length::Fixed(size))
            .opacity(opacity),
    )
    .class(cosmic::theme::Container::custom(|theme| {
        iced::widget::container::Style {
            icon_color: Some(theme.current_container().on.into()),
            ..Default::default()
        }
    }))
    .into()
}

/// A line's look: nothing at rest, a little of the surface's ink under the
/// pointer, more where the keyboard is, and the accent once it is selected.
fn row_style(current: bool, selected: bool) -> cosmic::theme::Button {
    fn appearance<const CURRENT: bool, const SELECTED: bool>(
        theme: &Theme,
        focused: bool,
        hovered: bool,
    ) -> widget::button::Style {
        let fill = match (SELECTED, CURRENT) {
            (true, current) => {
                let mut accent = design::accent_color(theme);
                accent.a *= if current { 0.24 } else { 0.10 };
                Some(accent)
            }
            (false, true) => Some(design::ink_tint(theme, 0.08)),
            (false, false) => hovered.then(|| design::ink_tint(theme, 0.05)),
        };
        ui_controls::focus_ring(
            widget::button::Style {
                background: fill.map(iced::Background::Color),
                border_radius: design::RADIUS_S.into(),
                text_color: Some(theme.current_container().on.into()),
                ..design::button_style()
            },
            focused,
            theme,
        )
    }
    fn class<const CURRENT: bool, const SELECTED: bool>() -> cosmic::theme::Button {
        cosmic::theme::Button::Custom {
            active: Box::new(|focused, theme| {
                appearance::<CURRENT, SELECTED>(theme, focused, false)
            }),
            disabled: Box::new(|theme| appearance::<CURRENT, SELECTED>(theme, false, false)),
            hovered: Box::new(|focused, theme| {
                appearance::<CURRENT, SELECTED>(theme, focused, true)
            }),
            pressed: Box::new(|focused, theme| {
                appearance::<CURRENT, SELECTED>(theme, focused, true)
            }),
        }
    }
    match (current, selected) {
        (false, false) => class::<false, false>(),
        (false, true) => class::<false, true>(),
        (true, false) => class::<true, false>(),
        (true, true) => class::<true, true>(),
    }
}

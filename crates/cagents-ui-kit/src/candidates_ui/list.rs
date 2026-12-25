//! Draws the Candidates list: what to look for, the work to go through, and
//! what can be done with the work selected.
//!
//! A row is read as a short paragraph: what the work does, then in sentences
//! what stands in its way or was done about it, then what it is about. One mark
//! before it says how it stands, and only what needs the person has a colour.
//! Rows are as tall as their words, and built only near what is on screen;
//! everything that costs more than a lookup was worked out in [`super::rows`]
//! when the work changed.

use std::{borrow::Cow, collections::HashMap, path::PathBuf};

use cosmic::{
    Element, Theme,
    iced::{self, Alignment, Length, Padding},
    widget::{self, menu},
};

use super::{
    Action, CHAT_KEY, Cursor, Elsewhere, FILTER_ID, Halt, LIST_ID, PROJECT_CONTROL_ID, RowCommand,
    STEWARD_KEY, State, candidates, files, fold_id,
    outbox::{self, Standing},
    row_id,
    rows::{self, Fold, Group, Line, Row},
};
use crate::{
    candidates::{
        Candidate, CommentOutcome,
        steward::{Mode, State as Stage},
    },
    design::{self, space},
    interaction::{RichTip, context_menu_lazy, focused_unclaimed_key, is_space, tooltip},
    model::TerminalId,
    settings::PullRequestFilter,
    sidebar::{
        AttentionState, MARK_DONE_LABEL, RowDeletion, WorktreePullRequestState, attention_mark,
        sidebar_button_style,
    },
    steward_ui,
    ui_controls::{
        self, Calendar, CheckState as Checked, ChecksSummary, Close, FadeText, Holds, Icon,
        MarkSweep, RowFill, hover_reveal, icon_button,
        listbox::{listbox, option_id, walked_option_of},
        mark_sweep, owned, placeholder, pointer_moves_focus, popover, popover_choice, row_mark,
    },
    work::{CheckState, Item, PullRequest, Review, Size, WorkSession as _, holders::SendBack},
    work_ui::{self, Toned, sized_glyph},
};

/// The narrowest the filter field may be before the controls after it wrap
/// beneath, and the widest it grows: a longer line only parts it from the tabs.
const FILTER_MIN_WIDTH: f32 = 176.0;
const FILTER_MAX_WIDTH: f32 = 280.0;
const MENU_WIDTH: f32 = 280.0;

/// A list this wide has how much there is to read at the end of each row. One
/// beside another pane keeps that room for the words, over a line more of them.
const WIDE: f32 = 720.0;
const WIDE_LINES: usize = 2;
/// How much of what stands in the way of the work is said before what it is
/// about, which would have no room after more.
const DRAWN_SENTENCES: usize = 2;
const SLIM_LINES: usize = 3;

/// The room around a row's words.
const ROW_TOP: f32 = 10.0;
const ROW_BOTTOM: f32 = 11.0;
/// The line a row's title has, over those about it.
const TITLE_LINE: f32 = 20.0;
const ABOUT_LINE: f32 = 19.0;
/// From a row's top to the middle of its title, where its mark is.
const TITLE_CENTER: f32 = ROW_TOP + TITLE_LINE / 2.0;
/// The line that names a project over its rows.
const HEADING_HEIGHT: f32 = 34.0;
/// A line that folds rows away.
const FOLD_HEIGHT: f32 = 32.0;
/// Between one line and the next.
const LINE_GAP: f32 = design::BORDER_WIDTH;

/// How tall a row with this many lines about its work is.
const fn row_height(about: usize) -> f32 {
    ROW_TOP + TITLE_LINE + space::XXS + about as f32 * ABOUT_LINE + ROW_BOTTOM
}

/// The most room `lines`, one after another, can take in a list of any width.
pub(super) fn height_of(lines: &[Line]) -> f32 {
    let tall: f32 = lines
        .iter()
        .map(|line| match line {
            Line::Project(_) => HEADING_HEIGHT,
            Line::Row(_) => row_height(WIDE_LINES.max(SLIM_LINES)),
            Line::Fold(_) => FOLD_HEIGHT,
        })
        .sum();
    tall + lines.len().saturating_sub(1) as f32 * LINE_GAP
}

/// A row's leading edge, which holds its mark and is where it is selected.
/// The mark keeps to the list grid's icon column, and what follows starts on
/// its label column.
const MARK_WIDTH: f32 = design::list::INSET + design::list::TEXT_INDENT;
/// The most a figure or a sign takes at the caption size.
const FIGURE_WIDTH: f32 = 7.0;
/// The word after a row's count of files.
const FILES_WORD_WIDTH: f32 = 32.0;
/// When a row's work last changed, as briefly as the calendar has it.
const TOUCHED_WIDTH: f32 = 48.0;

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

    /// The kinds of work there are, what to look for among them and where, and
    /// what of it could not be read.
    pub(super) fn header(&self) -> Element<'a, Action> {
        let state = self.state;
        let mut toolbar = if state.ready() && !state.rows.is_empty() {
            let mut toolbar = ui_controls::pane_toolbar(self.tabs());
            toolbar = match self.project_picker() {
                Some(picker) => toolbar.push(picker),
                None => toolbar,
            };
            toolbar.push_flexible(
                widget::container(
                    widget::container(self.filter_field()).max_width(FILTER_MAX_WIDTH),
                )
                .align_right(Length::Fill),
                FILTER_MIN_WIDTH,
            )
        } else {
            ui_controls::field_toolbar(self.filter_field(), FILTER_MIN_WIDTH)
        };
        toolbar = toolbar
            .spacing(space::S)
            .line_spacing(space::XS)
            .line_height(design::PRIMARY_CONTROL_SIZE);
        let mut header = vec![toolbar.into()];
        header.extend(self.notice());
        header.extend(self.comment_without_row());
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

    /// Work with a pull request, and work that is only a branch yet.
    fn tabs(&self) -> Element<'a, Action> {
        let state = self.state;
        let tab = |label: &'static str, description: Cow<'static, str>, count: usize, tab| {
            ui_controls::ViewTab {
                label: label.into(),
                description,
                count: Some((count.to_string().into(), ui_controls::CountTone::Neutral)),
                selected: state.filter.pull_requests == tab,
                id: None,
                on_press: self.gated(Action::PullRequests(tab)),
            }
        };
        // The figure is of work, so the rest of what is there is said.
        let branches = match state.counts.finished {
            0 => "Branches without a pull request".to_owned(),
            finished => format!(
                "Branches without a pull request, and {} not counted",
                finished_worktrees(finished)
            ),
        };
        ui_controls::view_tabs(
            vec![
                tab(
                    PULL_REQUESTS,
                    PULL_REQUESTS.into(),
                    state.counts.pull_requests,
                    PullRequestFilter::With,
                ),
                tab(
                    BRANCHES,
                    branches.into(),
                    state.counts.local,
                    PullRequestFilter::Without,
                ),
            ],
            false,
        )
    }

    fn filter_field(&self) -> Element<'a, Action> {
        let state = self.state;
        let name = match state.filter.pull_requests {
            PullRequestFilter::With => "Filter pull requests",
            PullRequestFilter::Without => "Filter branches",
            PullRequestFilter::Any => "Filter candidates",
        };
        let mut field = ui_controls::field::search(name, state.filter.query.as_str())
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
        crate::interaction::focused_escape(field, || Action::ClearFilter)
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

    /// Keeps the text of a comment that didn't surely arrive within reach
    /// once its pull request has left the list.
    fn comment_without_row(&self) -> Option<Element<'a, Action>> {
        let comment = self.state.comment_without_row()?;
        let place = outbox::name(&comment.pull_request);
        let said = match &comment.outcome {
            CommentOutcome::NotSent(why) => format!("Your comment on {place} wasn’t sent: {why}"),
            _ => format!("Your comment on {place} may not have arrived."),
        };
        let words = widget::column::with_capacity(2)
            .push(
                design::caption(said)
                    .class(cosmic::theme::Text::Custom(design::warning_text))
                    .wrapping(iced::widget::text::Wrapping::Word),
            )
            .push(ui_controls::fade_text(comment.text.as_str()))
            .width(Length::Fill);
        Some(
            widget::row::with_capacity(3)
                .push(words)
                .push(
                    ui_controls::button::quiet("Copy")
                        .on_press_maybe(self.gated(Action::CopyComment(comment.id))),
                )
                .push(
                    ui_controls::button::quiet("Discard")
                        .on_press_maybe(self.gated(Action::DiscardComment(comment.id))),
                )
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into(),
        )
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
            return work_ui::reading();
        }
        if state.lines.is_empty() {
            return self.empty();
        }
        let view = *self;
        ui_controls::responsive(move |size| view.list(size.width >= WIDE))
            .only_by_size()
            .into()
    }

    /// The rows, `wide` enough or not to end in how much there is to read.
    fn list(self, wide: bool) -> Element<'a, Action> {
        let state = self.state;
        let view = self;
        let calendar = Calendar::at_unix_ms(state.now_ms.max(1));
        // What a row says has a colour for each sentence, which one text can
        // only take as they are now.
        let theme = cosmic::theme::active();
        // The rows are the options of a list box, which the keyboard moves
        // focus through. Only those near view are built, so each says where
        // it is among them all, not counting the projects' names.
        let headings: Vec<usize> = state
            .lines
            .iter()
            .enumerate()
            .filter(|(_, line)| matches!(line, Line::Project(_)))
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
                    Line::Project(group) => view.heading(&state.listing.groups[group]),
                    Line::Row(row) => {
                        view.row(&state.rows[row], wide, option, &calendar, &theme, &marks)
                    }
                    Line::Fold(fold) => view.fold(fold, option),
                }
            })
            .spacing(LINE_GAP)
            .estimate(row_height(1))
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
                &state.scroll,
                &state.scrolled,
            ),
            design::base,
        ))
    }

    /// Why nothing is listed. Work under the other tab or in another project is
    /// one press away.
    fn empty(&self) -> Element<'a, Action> {
        let state = self.state;
        let lists_pull_requests = state.filter.pull_requests != PullRequestFilter::Without;
        if lists_pull_requests && state.reads_pull_requests() {
            return work_ui::reading();
        }
        let unread = lists_pull_requests && state.misses_pull_requests();
        let query = state.filter.query.trim();
        if state.rows.is_empty() && query.is_empty() && !unread {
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
                    .action(ui_controls::open_folder(
                        self.gated(Action::Work(Box::new(work_ui::Action::OpenFolder))),
                    ))
                    .into();
            }
            return placeholder("No candidates")
                .icon(Icon::DraftPullRequest.handle())
                .detail(
                    "Branches with changes of their own and your open pull requests appear here.",
                )
                .into();
        }
        let mut nothing = if query.is_empty() {
            placeholder(self.nothing(unread)).icon(Icon::Inbox.handle())
        } else {
            placeholder(format!("Nothing matches “{query}”")).icon(Icon::Search.handle())
        };
        if unread && !query.is_empty() {
            nothing = nothing.detail("The pull requests couldn’t be read.");
        }
        if let Some(Elsewhere {
            place,
            found,
            finished,
        }) = state.elsewhere()
        {
            let show = if place.project != state.filter.project {
                "Look in all projects".to_owned()
            } else if finished {
                format!("Show {}", finished_worktrees(found))
            } else if place.pull_requests == PullRequestFilter::With {
                format!("Show {found} in {PULL_REQUESTS}")
            } else {
                format!("Show {found} in {BRANCHES}")
            };
            nothing = nothing.action(
                ui_controls::button::secondary(show)
                    .on_press_maybe(self.gated(Action::ShowElsewhere)),
            );
        }
        crate::interaction::space_presses(nothing)
    }

    /// What the list has none of, in words, or that it couldn't be read.
    fn nothing(&self, unread: bool) -> Cow<'static, str> {
        let state = self.state;
        let nothing = match state.filter.pull_requests {
            _ if unread => "Couldn’t read the pull requests",
            PullRequestFilter::With => "No open pull requests",
            PullRequestFilter::Without => "No branches without a pull request",
            PullRequestFilter::Any => "No candidates",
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

    /// A project's name over its rows. The room before it selects them all.
    fn heading(&self, group: &'a Group) -> Element<'a, Action> {
        let state = self.state;
        let name = state.facts.project_name(&group.project);
        let total = group.rows.len();
        let picked = group
            .rows
            .iter()
            .filter(|row| state.selection.contains(&state.rows[**row].card))
            .count();
        let words = |text: String, class: TextClass| {
            design::caption(text)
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
                widget::Space::new(),
                Checked::of(picked, total),
                format!("Select all of {name}"),
            )
            .width(MARK_WIDTH)
            .on_press_maybe(self.gated(Action::CheckProject(group.project.clone())))
            .into(),
            words(name.into_owned(), design::muted_text)
                .font(cosmic::font::semibold())
                .into(),
            widget::Space::new().width(space::S).into(),
            count,
        ])
        .align_y(Alignment::Center)
        .height(HEADING_HEIGHT)
        .into()
    }

    /// How many rows are apart from the rest and why, listing them below or
    /// folding them away. Finished worktrees are there to be cleared away
    /// together, so the room before theirs selects them all.
    fn fold(&self, fold: Fold, place: Place) -> Element<'a, Action> {
        let state = self.state;
        let unfolded = state.unfolds(fold);
        let folded = state.listing.folded(fold);
        let number = folded.len();
        let words = match (fold, number) {
            (Fold::Old, number) => format!("{number} older"),
            (Fold::Finished, 1) => "1 worktree with nothing left to review".to_owned(),
            (Fold::Finished, number) => {
                format!("{number} worktrees with nothing left to review")
            }
        };
        let lead: Element<'a, Action> = match fold {
            Fold::Old => widget::Space::new().width(MARK_WIDTH).into(),
            Fold::Finished => {
                let picked = (state.pickable(fold))
                    .filter(|card| state.selection.contains(card))
                    .count();
                row_mark(
                    widget::Space::new(),
                    Checked::of(picked, state.pickable(fold).count()),
                    format!("Select all {words}"),
                )
                .width(MARK_WIDTH)
                .always_shown()
                .on_press_maybe(self.gated(Action::CheckFold(fold)))
                .into()
            }
        };
        let button = widget::button::custom(
            widget::row::with_children(vec![
                lead,
                design::body(words.clone())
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
            "{} {words}",
            if unfolded { "Hide" } else { "Show" }
        ))
        .id(fold_id(fold))
        .class(sidebar_button_style(
            state.cursor == Some(Cursor::Fold(fold)),
        ))
        .padding(0)
        .width(Length::Fill)
        .height(FOLD_HEIGHT)
        .on_press_maybe(self.gated(Action::Fold(fold, !unfolded)));
        place.option(button, false)
    }

    /// A row: its mark, what the work does, what the person should know about
    /// it, and at the end how much there is to read. Where the pointer or the
    /// keyboard is, what can be done with the row takes that end.
    fn row(
        &self,
        row: &'a Row,
        wide: bool,
        place: Place,
        calendar: &Calendar,
        theme: &Theme,
        sweep: &MarkSweep,
    ) -> Element<'a, Action> {
        let state = self.state;
        let entry = self.entry(row);
        let selected = state.selection.contains(&row.card);
        let current = matches!(&state.cursor, Some(Cursor::Card(card)) if *card == row.card);
        let halt = state.halt(row);
        let said = self.said(&entry, halt.map(|(_, halt)| halt), calendar);
        let unsaid = entry.unsaid(&said, halt.is_none());
        let touched = entry.touched(calendar);
        let name = self.name(&entry, &said, &unsaid, touched.as_ref());

        let title = widget::container(
            // What the person hasn't opened as it is now stands out.
            if state.unread.contains(&row.card) {
                FadeText::heading(row.title.as_str()).font(cosmic::font::semibold())
            } else {
                ui_controls::fade_text(row.title.as_str())
            }
            .width(Length::Fill),
        )
        .class(design::transparent())
        .center_y(TITLE_LINE);
        let hover = hover_reveal::Region::new();
        // While rows are selected, the bar at the foot has the actions, which
        // are about those.
        let actions = state
            .selection
            .is_empty()
            .then(|| self.actions(&entry, halt))
            .flatten();
        // Beside another pane they would leave no room for the title of the
        // row being read, which keeps them until the pointer or Tab is there.
        let (shown, revealed) = if current && wide {
            (actions, None)
        } else {
            (None, actions)
        };
        let mut title =
            ui_controls::row_end(title, shown.or_else(|| wide.then(|| self.figures(row))))
                .gap(space::M)
                .height(TITLE_LINE);
        if let Some(actions) = revealed {
            title = title.actions(
                actions,
                &hover,
                RowFill {
                    ground: design::base,
                    selected: false,
                },
            );
        }
        let mut first = vec![title.into()];
        first.extend(touched.map(|touched| time(touched, unsaid, wide)));
        let first = widget::row::with_children(first)
            .width(Length::Fill)
            .spacing(space::S)
            .align_y(Alignment::Center);
        let mut lines = vec![first.into()];
        lines.extend(self.about(&entry, &said, wide, theme).map(|about| {
            match self.tip(&entry, halt.map(|(_, halt)| halt), &said) {
                Some(tip) => tooltip(about, tip),
                None => about,
            }
        }));

        let button = widget::button::custom(
            widget::row::with_children(vec![
                row_mark(
                    self.mark(&entry, halt.map(|(_, halt)| halt)),
                    selected,
                    format!("Select {}", row.title),
                )
                .region(&hover)
                .line_center(TITLE_CENTER)
                .width(MARK_WIDTH)
                .on_press_maybe(self.gated(Action::Check(row.card.clone())))
                .sweep(sweep, Action::CheckTo(row.card.clone()))
                .into(),
                widget::column::with_children(lines)
                    .spacing(space::XXS)
                    .padding(Padding::ZERO.top(ROW_TOP).bottom(ROW_BOTTOM))
                    .width(Length::Fill)
                    .into(),
            ])
            .height(Length::Shrink),
        )
        .name(name)
        .id(row_id(&row.card))
        .class(if selected {
            picked_style(current)
        } else {
            sidebar_button_style(current)
        })
        .padding(Padding::ZERO.right(space::M))
        .width(Length::Fill)
        .height(Length::Shrink)
        .on_press_maybe(self.gated(Action::Click(row.card.clone())));
        let mut button = owned(row.card.clone(), hover_reveal::region(button, &hover));
        if let Some(item) = entry.item {
            button = context_menu_lazy(button, move || {
                let mut choices = row_choices(state, row);
                let queue = state.steward.as_deref().filter(|_| row.is_work());
                if queue.is_some() && !choices.is_empty() {
                    choices.push(menu::Item::Divider);
                }
                let mut entries = menu::items(&HashMap::new(), choices);
                if let Some(queue) = queue {
                    let choices = state.steward_choices(queue, item, selected);
                    entries.extend(steward_ui::menu_choices(&choices, Action::Steward));
                }
                entries
            });
        }
        // Space selects the row, as it does wherever the keyboard is in the
        // list, rather than pressing it, which opens it.
        let toggle = self.gated(Action::ToggleRow(row.card.clone()));
        let button = focused_unclaimed_key(button, move |event| {
            is_space(event).then(|| toggle.clone()).flatten()
        });
        place.option(button, selected)
    }

    /// What can be done with one row where it stands.
    fn actions(
        &self,
        entry: &Entry<'a>,
        halt: Option<(TerminalId, &'a Halt)>,
    ) -> Option<Element<'a, Action>> {
        let row = entry.row;
        let button = |label: &'static str, tip: &'static str, key: &'static str, action| {
            tooltip(
                ui_controls::button::secondary(label)
                    .name(format!("{label}: {}", row.title))
                    .compact()
                    .on_press_maybe(self.gated(action)),
                RichTip::new(tip).shortcut(key),
            )
        };
        let mut actions = Vec::with_capacity(2);
        // The person can help an agent that can't go on in its chat.
        let tip = if halt.is_some() {
            "Go to the agent that stopped"
        } else {
            "Go to the agent that waits for you"
        };
        actions.extend(
            (self.state.chat_to_help(row))
                .map(|chat| button("Open chat", tip, CHAT_KEY, Action::OpenChat(chat))),
        );
        actions.extend(self.state.steward_toggle(row).map(|command| {
            let again = self.state.stewarded(&row.card).is_some();
            let (label, tip) = steward_ui::toggle_words(&command, again);
            button(label, tip, STEWARD_KEY, Action::Steward(command))
        }));
        // A Space on one presses it, and selects the row anywhere else in it.
        (!actions.is_empty()).then(|| {
            crate::interaction::space_presses(
                widget::row::with_children(actions).spacing(space::XS),
            )
        })
    }

    /// Everything a row says, looked up.
    fn entry(&self, row: &'a Row) -> Entry<'a> {
        let state = self.state;
        let item = row
            .item
            .and_then(|item| state.board.as_ref()?.items.get(item));
        let filed = row.filed.and_then(|filed| state.candidates.get(filed));
        let pull_request = item
            .and_then(|item| Some((item, item.pull_request.as_ref()?)))
            .filter(|_| row.pull_request)
            .map(|(item, pull_request)| {
                let state = WorktreePullRequestState::from_work(pull_request);
                let (holds, evidence) = self.work.card_holds(&row.card, item);
                Known {
                    pull_request,
                    state,
                    holds,
                    confirmed: holds.shows(state) && evidence.shows(state),
                }
            });
        Entry {
            row,
            item,
            filed,
            pull_request,
        }
    }

    /// What became of sending the problems of a row's pull request back to its
    /// agent, unless the agent itself or stewarding says as much, or says
    /// otherwise.
    fn sent_back(&self, entry: &Entry<'a>, halt: Option<&Halt>) -> Option<Said<'a>> {
        let became = self.work.sent_back(entry.item?)?;
        let stewarded = (self.state.stewarded(&entry.row.card)).map(|stewarded| stewarded.state);
        let already = if became.needs_you() {
            let asks = (entry.attention()).is_some_and(AttentionState::waits_on_user);
            let stopped = matches!(became, SendBack::AgentStopped | SendBack::AgentCutOff)
                && matches!(halt, Some(Halt::Stopped(_)));
            // Work that is being stewarded, or will be, needs nothing of the
            // person yet.
            let taken = matches!(
                stewarded,
                Some(Stage::Queued | Stage::Running | Stage::NeedsMe)
            );
            asks || stopped || taken
        } else {
            *became == SendBack::Sent && stewarded == Some(Stage::Running)
        };
        if already {
            return None;
        }
        Some(Said {
            text: became.label()?.into(),
            class: if became.needs_you() {
                design::warning_text
            } else {
                design::muted_text
            },
            drawn: true,
        })
    }

    /// What the person should know about a row's work, each as a sentence, what
    /// needs them most first: an agent there that waits for them or can't go
    /// on, what stands in the way of landing it, commits left behind, what
    /// became of an earlier pull request, what they wrote and didn't send, and
    /// what came of stewarding it.
    fn said(
        &self,
        entry: &Entry<'a>,
        halt: Option<&'a Halt>,
        calendar: &Calendar,
    ) -> Vec<Said<'a>> {
        let state = self.state;
        let mut said: Vec<Said<'a>> = Vec::new();
        let mut say = |text: Cow<'a, str>, class: TextClass| {
            said.push(Said {
                drawn: said.len() < DRAWN_SENTENCES,
                text,
                class,
            });
        };
        match state.deletion(entry.row) {
            Some(RowDeletion::Deleting) => say("Deleting its worktree…".into(), design::muted_text),
            // Kept on purpose, for it is no longer what the person confirmed.
            Some(RowDeletion::Failed {
                reason,
                review: true,
                ..
            }) => say(
                format!("Its worktree was kept: {}", reason.trim_end_matches('.')).into(),
                design::warning_text,
            ),
            Some(RowDeletion::Failed { reason, .. }) => say(
                format!(
                    "Its worktree couldn’t be deleted: {}",
                    reason.trim_end_matches('.')
                )
                .into(),
                design::destructive_text,
            ),
            None => {}
        }
        if let Some(because) = (entry.item)
            .filter(|_| entry.row.is_finished())
            .and_then(rows::finished_because)
        {
            say(because.into(), design::muted_text);
        }
        let agent = entry.attention();
        if let Some(waiting) = agent.filter(|agent| agent.waits_on_user()) {
            say(waiting.look().label.into(), design::warning_text);
        }
        if let Some(halt) = halt {
            say(
                halt_words(halt, calendar).into(),
                match halt {
                    // It goes on without the person once there is usage again.
                    Halt::OutOfUsage(_) => design::muted_text,
                    Halt::Stopped(_) => design::warning_text,
                },
            );
        }
        for trouble in entry.trouble() {
            say(trouble.into(), design::destructive_text);
        }
        if entry.unread_status().is_some() {
            say(
                "Its status couldn’t be read".into(),
                design::destructive_text,
            );
        }
        if entry.unpushed() {
            say(
                "Has commits that aren’t pushed".into(),
                design::warning_text,
            );
        }
        if let Some(earlier) = (entry.item)
            .filter(|_| entry.row.is_work())
            .and_then(rows::earlier_pull_request)
        {
            say(earlier.into(), design::muted_text);
        }
        if let Some(unsent) = entry
            .filed
            .and_then(|candidate| state.unsent.get(&candidate.id))
        {
            let words = if unsent.is_sending() {
                "Sending your feedback…"
            } else if unsent.has_drafts() {
                "You have review comments you haven’t sent"
            } else {
                "You have feedback you haven’t sent"
            };
            say(words.into(), design::accent_text);
        }
        // Told whatever else is, as what came of the person's own steps is.
        said.extend(self.sent_back(entry, halt));
        // What came of the person's own comment is told whatever else is.
        let comment = entry
            .item
            .filter(|_| entry.row.pull_request)
            .and_then(|item| state.outbox.standing(&item.pull_request.as_ref()?.url));
        if let Some(comment) = comment {
            let (text, class): (Cow<'a, str>, TextClass) = match comment {
                Standing::Sending => ("Sending your comment…".into(), design::muted_text),
                Standing::NotSent(why) => (
                    format!("Your comment wasn’t sent: {why}").into(),
                    design::destructive_text,
                ),
                Standing::Unsure => (
                    "Your comment may not have arrived".into(),
                    design::warning_text,
                ),
                Standing::WaitsForSlot => (
                    "Your comment goes out once an agent slot is free".into(),
                    design::muted_text,
                ),
                Standing::Arrived => ("Your comment was sent".into(), design::muted_text),
            };
            said.push(Said {
                text,
                class,
                drawn: true,
            });
        }
        // The agent that waits there is the one that stewards it, or else
        // keeps the one that does from going on.
        let asks = agent.is_some_and(AttentionState::waits_on_user);
        if let Some(stewarded) = state
            .stewarded(&entry.row.card)
            .filter(|stewarded| !(asks && stewarded.state == Stage::NeedsMe))
        {
            let landing = state.landing(entry.row, stewarded);
            // Only what needs the person has a colour.
            let class = match stewarded.state {
                Stage::NeedsMe | Stage::Failed => steward_ui::text_class(stewarded, landing),
                Stage::Queued | Stage::Running | Stage::Done => design::muted_text,
            };
            // What came of the person's own mark is told whatever else is.
            said.push(Said {
                text: steward_ui::sentence(stewarded, landing),
                class,
                drawn: true,
            });
        }
        // Drawn after what the work is about, where there is room, and so told
        // on hover too: nearly every branch has some of it.
        if let Some(gone) = entry.from_base() {
            said.push(Said {
                drawn: false,
                text: gone.into(),
                class: design::muted_text,
            });
        }
        said
    }

    /// Which work a row is, where its title and place don't tell.
    fn lead(&self, entry: &Entry<'a>) -> Option<String> {
        let state = self.state;
        let row = entry.row;
        let project = (row.fold.is_some() && state.several_projects)
            .then(|| state.facts.project_name(&row.card.project).into_owned());
        let branch = entry
            .item
            .filter(|_| row.namesake)
            .map(|item| work_ui::name(item).to_owned());
        let lead: Vec<_> = project.into_iter().chain(branch).collect();
        (!lead.is_empty()).then(|| lead.join(" · "))
    }

    /// The lines under a row's title: what there is to know, and then what the
    /// work is about in the words of whoever wrote it.
    fn about(
        &self,
        entry: &Entry<'a>,
        said: &[Said<'a>],
        wide: bool,
        theme: &Theme,
    ) -> Option<Element<'a, Action>> {
        type Span<'a> = iced::widget::text::Span<'a, ()>;
        let span = |text: Cow<'a, str>, class: TextClass| -> Span<'a> {
            Span::new(text).color_maybe(class(theme).color)
        };
        let filed = (entry.row.filed).and_then(|filed| self.state.summaries.get(filed)?.as_deref());
        let summary = rows::summary(entry.item, filed).filter(|summary| !summary.is_empty());
        let lead = self.lead(entry);
        let mut spans = Vec::with_capacity(said.len() + 2);
        let from_base = entry.from_base();
        let follows = !said.is_empty() || summary.is_some() || from_base.is_some();
        spans.extend(lead.map(|lead| {
            let lead = if follows { format!("{lead} · ") } else { lead };
            span(lead.into(), design::muted_text)
        }));
        for said in said.iter().filter(|said| said.drawn) {
            let stop = if said.text.ends_with(['.', '…', '!', '?']) {
                " "
            } else {
                ". "
            };
            spans.push(span(format!("{}{stop}", said.text).into(), said.class));
        }
        if let Some(summary) = summary {
            spans.push(span(summary.into(), design::timeline_text));
            if from_base.is_some() {
                spans.push(span(" · ".into(), design::muted_text));
            }
        }
        spans.extend(from_base.map(|gone| span(gone.into(), design::muted_text)));
        (!spans.is_empty()).then(|| {
            widget::container(
                iced::widget::rich_text(spans)
                    .size(design::TEXT_BODY)
                    .line_height(iced::widget::text::LineHeight::Absolute(ABOUT_LINE.into()))
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .ellipsize(iced::advanced::text::Ellipsize::End(
                        iced::advanced::text::EllipsizeHeightLimit::Lines(if wide {
                            WIDE_LINES
                        } else {
                            SLIM_LINES
                        }),
                    ))
                    .width(Length::Fill),
            )
            .class(design::transparent())
            .max_width(design::READABLE_MEASURE)
            .into()
        })
    }

    /// What is known of a row's work beyond what it says.
    fn tip(
        &self,
        entry: &Entry<'a>,
        halt: Option<&'a Halt>,
        said: &[Said<'a>],
    ) -> Option<RichTip<'static>> {
        let state = self.state;
        let mut notes = Vec::new();
        if let Some(Halt::Stopped(fact)) = halt {
            notes.extend(fact.detail.clone());
        }
        notes.extend(
            said.iter()
                .filter(|said| !said.drawn)
                .map(|said| said.text.to_string()),
        );
        notes.extend(entry.unread_status().map(str::to_owned));
        notes.extend(
            (entry.item)
                .filter(|_| entry.agent().is_some())
                .map(|item| self.work.sessions_tip(item)),
        );
        let stewarded = state
            .stewarded(&entry.row.card)
            .map(|stewarded| steward_ui::tip(stewarded, state.landing(entry.row, stewarded)));
        let mut notes = notes.into_iter();
        let first = stewarded.or_else(|| notes.next().map(RichTip::new))?;
        Some(notes.fold(first, RichTip::note))
    }

    /// The one mark that says how a row's work stands: what most needs a look,
    /// or else what it is.
    fn mark(&self, entry: &Entry<'a>, halt: Option<&'a Halt>) -> Element<'a, Action> {
        let glyph =
            |(icon, tone): (Icon, Toned)| sized_glyph(icon, tone, design::LEADING_ICON_SIZE);
        let agent = entry.attention();
        if let Some(waiting) = agent.filter(|agent| agent.waits_on_user()) {
            return attention_mark(waiting, design::LEADING_ICON_SIZE);
        }
        if let Some(halt) = halt {
            let state = match halt {
                Halt::OutOfUsage(_) => AttentionState::Limited,
                Halt::Stopped(fact) => AttentionState::of_left(fact),
            };
            return attention_mark(state, design::LEADING_ICON_SIZE);
        }
        if !entry.blocked().is_empty() || entry.unread_status().is_some() {
            return glyph((Icon::Warning, design::destructive_color));
        }
        let checks = entry.checks_summary().map(|checks| checks.worst);
        if checks == Some(CheckState::Failed) {
            return glyph(ui_controls::check_state_look(CheckState::Failed));
        }
        if entry.unpushed() {
            return glyph((Icon::Push, design::warning_color));
        }
        if agent.is_some() {
            return ui_controls::activity_spinner(
                f32::from(design::LEADING_ICON_SIZE),
                design::activity_color,
            );
        }
        match &entry.pull_request {
            Some(known) => match checks {
                Some(CheckState::Pending) => {
                    glyph(ui_controls::check_state_look(CheckState::Pending))
                }
                Some(CheckState::Passed) if !known.pull_request.draft => {
                    glyph(ui_controls::check_state_look(CheckState::Passed))
                }
                _ => ui_controls::pull_request_state_glyph(
                    known.holds.shown(Some(known.state)),
                    design::LEADING_ICON_SIZE,
                ),
            },
            None => glyph((Icon::Branch, design::muted_color)),
        }
    }

    /// How much there is to read. The figures are each in a column as wide as
    /// the longest listed, and a zero is left blank.
    fn figures(&self, row: &Row) -> Element<'a, Action> {
        let column = |text: String, width: f32| -> Element<'a, Action> {
            widget::container(
                design::caption(text)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::None),
            )
            .width(width)
            .align_x(iced::alignment::Horizontal::Right)
            .into()
        };
        let figures = self.state.figures;
        let size = &row.size;
        let lines = |sign: char, lines: u64, figures: u8| {
            (figures > 0).then(|| {
                let text = match lines {
                    0 => String::new(),
                    lines => format!("{sign}{lines}"),
                };
                column(text, (f32::from(figures) + 1.0) * FIGURE_WIDTH)
            })
        };
        let changed = (figures.files > 0).then(|| {
            column(
                match size.files {
                    0 => String::new(),
                    count => files(count),
                },
                f32::from(figures.files) * FIGURE_WIDTH + FILES_WORD_WIDTH,
            )
        });
        let columns: Vec<_> = changed
            .into_iter()
            .chain(lines('+', size.additions, figures.added))
            .chain(lines('−', size.deletions, figures.removed))
            .collect();
        widget::row::with_children(columns)
            .spacing(space::S)
            .align_y(Alignment::Center)
            .into()
    }

    /// What a screen reader announces for a row: what the work is called and
    /// how it stands, then the rest of what the row says.
    fn name(
        &self,
        entry: &Entry<'a>,
        said: &[Said<'a>],
        unsaid: &[String],
        touched: Option<&Touched>,
    ) -> String {
        let state = self.state;
        let row = entry.row;
        let mut name = vec![row.title.clone()];
        if state.unread.contains(&row.card) {
            name.push("unread".to_owned());
        }
        match &entry.pull_request {
            Some(known) => name.push(format!(
                "{} #{}",
                work_ui::pull_request_words_in_sentence(known.state, known.holds),
                known.pull_request.number
            )),
            None => name.push("local".to_owned()),
        }
        if state.several_projects {
            name.push(state.facts.project_name(&row.card.project).into_owned());
        }
        if let Some(item) = entry.item.filter(|_| row.namesake) {
            name.push(work_ui::name(item).to_owned());
        }
        name.extend(said.iter().map(|said| said.text.to_string()));
        name.extend(unsaid.iter().cloned());
        let filed = row
            .filed
            .and_then(|filed| state.summaries.get(filed)?.as_deref());
        name.extend(
            rows::summary(entry.item, filed)
                .filter(|summary| !summary.is_empty())
                .map(|summary| summary.trim_end_matches('.').to_owned()),
        );
        name.extend(size_words(&row.size));
        name.extend(touched.map(|touched| touched.said.clone()));
        name.join(", ")
    }

    /// What can be done with the work selected, at the foot of the list.
    pub(super) fn selection_bar(&self) -> Option<Element<'a, Action>> {
        let state = self.state;
        if state.selection.is_empty() {
            return None;
        }
        let selected_rows = state.selected_rows();
        let listed = selected_rows.len();
        let hidden = state.selection.len() - listed;
        let count = |words: String| {
            design::body(words)
                .font(cosmic::font::semibold())
                .wrapping(iced::widget::text::Wrapping::None)
        };
        let all = format!("{} selected", state.selection.len());
        let mut selected = vec![if hidden == 0 {
            count(all).into()
        } else {
            tooltip(
                count(format!("{all}, {hidden} hidden")),
                "Only the selected rows in the list are acted on",
            )
        }];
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
                RichTip::new("Select every row listed").shortcut(format!(
                    "{}+A",
                    crate::settings::ModifierNames::CURRENT.primary
                )),
            ));
        }
        let mut toolbar = ui_controls::pane_toolbar(
            widget::row::with_children(selected)
                .spacing(space::XS)
                .align_y(Alignment::Center),
        );
        // Nothing is offered for these, which says why.
        if listed > 0 && selected_rows.iter().all(|row| row.waits) {
            let why = if listed == 1 {
                "An agent there waits for you"
            } else {
                "Agents there wait for you"
            };
            toolbar = toolbar
                .push(design::caption(why).class(cosmic::theme::Text::Custom(design::muted_text)));
        }
        // Each says how many it is about where that isn't all of them.
        let some = |count: usize,
                    all: &'static str,
                    some: &dyn Fn(usize) -> String|
         -> Cow<'static, str> {
            if count == listed {
                all.into()
            } else {
                some(count).into()
            }
        };
        let act = |words: Cow<'static, str>, action| {
            ui_controls::button::secondary(words).on_press_maybe(self.gated(action))
        };
        let unread = state.selected_unread().count();
        if unread > 0 {
            toolbar = toolbar.push(act(
                some(unread, "Mark as read", &|count| {
                    format!("Mark {count} as read")
                }),
                Action::ReadSelected,
            ));
        }
        let stopped = state.selected_stopped().len();
        if stopped > 0 {
            toolbar = toolbar.push(act(
                some(stopped, MARK_DONE_LABEL, &|count| {
                    format!("Mark {count} as done")
                }),
                Action::SettleSelected,
            ));
        }
        let stewardable = state.stewardable().count();
        if state.steward.is_some() && stewardable > 0 {
            for mode in [Mode::Soft, Mode::Merge] {
                toolbar = toolbar.push(act(
                    some(stewardable, mode.label(), &|count| {
                        format!("{} {count}", mode.label())
                    }),
                    Action::StewardSelected(mode),
                ));
            }
        }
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
            toolbar = toolbar.push(act(
                some(dismissable, "Dismiss…", &|count| {
                    format!("Dismiss {count}…")
                }),
                Action::DismissSelected,
            ));
        }
        let clearable = state.clearable().count();
        if clearable > 0 {
            let all = if clearable == 1 {
                "Delete worktree…"
            } else {
                "Delete worktrees…"
            };
            toolbar = toolbar.push(act(
                some(clearable, all, &|count| match count {
                    1 => "Delete 1 worktree…".to_owned(),
                    count => format!("Delete {count} worktrees…"),
                }),
                Action::DeleteSelected,
            ));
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

/// An open pull request, and how far what GitHub last said of it still holds.
struct Known<'a> {
    pull_request: &'a PullRequest,
    state: WorktreePullRequestState,
    holds: Holds,
    /// Whether its checks, and whether it merges, are known as of now.
    confirmed: bool,
}

/// A row with what it is about looked up.
struct Entry<'a> {
    row: &'a Row,
    item: Option<&'a Item>,
    filed: Option<&'a Candidate>,
    /// Its pull request, while that is open.
    pull_request: Option<Known<'a>>,
}

impl<'a> Entry<'a> {
    /// How far a branch without a pull request is from its base. GitHub says
    /// it of one with.
    fn from_base(&self) -> Option<String> {
        let item = (self.item).filter(|_| !self.row.pull_request && !self.row.is_finished())?;
        work_ui::ahead_and_behind(item.comparison.as_ref()?)
    }

    /// The agent on it that most needs a look. A terminal without one is
    /// nobody.
    fn agent(&self) -> Option<&'a crate::work::Session> {
        work_ui::urgent_sessions(self.item?)
            .into_iter()
            .find(|session| session.is_agent())
    }

    /// What that agent is doing, unless it is done.
    fn attention(&self) -> Option<AttentionState> {
        AttentionState::of_activity(self.agent()?.state)
    }

    /// Whether its worktree has commits its open pull request lacks, so that
    /// what is reviewed isn't all there is.
    fn unpushed(&self) -> bool {
        self.pull_request.is_some()
            && self.item.is_some_and(|item| {
                item.worktree.is_some()
                    && item
                        .head_comparison
                        .is_some_and(|comparison| comparison.unpushed())
            })
    }

    /// Its checks, while GitHub's word on them holds.
    fn checks(&self) -> Option<crate::work::Checks> {
        self.pull_request
            .as_ref()
            .filter(|known| known.confirmed)?
            .pull_request
            .checks
    }

    /// What its reviewers decided, while GitHub's word on it holds.
    fn review(&self) -> Option<Review> {
        self.pull_request
            .as_ref()
            .filter(|known| known.confirmed)?
            .pull_request
            .review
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
            .is_some_and(|known| known.confirmed && known.pull_request.mergeable == Some(false))
        {
            blocked.push("Has merge conflicts".to_owned());
        }
        if let Some(review @ Review::ChangesRequested) = self.review() {
            blocked.push(ui_controls::review_label(review).to_owned());
        }
        blocked
    }

    /// Why its worktree's status is not known.
    fn unread_status(&self) -> Option<&'a str> {
        self.item?.error.as_deref()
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

    /// Whether GitHub is still working out if it conflicts.
    fn awaits_merge_answer(&self) -> bool {
        self.pull_request
            .as_ref()
            .is_some_and(|known| known.confirmed && known.pull_request.awaits_merge_answer())
    }

    /// What is known of how the work stands and `said` leaves out: that an
    /// agent is at it, unless what is said is why it doesn't go on, checks still
    /// running or done, whether it merges, and changes nobody committed.
    fn unsaid(&self, said: &[Said<'_>], goes_on: bool) -> Vec<String> {
        let mut unsaid = Vec::new();
        let works = goes_on
            && matches!(
                self.attention(),
                Some(AttentionState::Working | AttentionState::Background)
            );
        unsaid.extend(works.then(|| "Being worked on".to_owned()));
        unsaid.extend(self.checks_summary().map(|checks| checks.name()));
        unsaid.extend(
            self.awaits_merge_answer()
                .then(|| "Checking for merge conflicts".to_owned()),
        );
        unsaid.extend(
            self.uncommitted()
                .map(|paths| ui_controls::uncommitted_label(u64::from(paths), "")),
        );
        unsaid.retain(|fact| said.iter().all(|said| said.text != *fact));
        unsaid
    }

    /// When it last changed, and what that was.
    fn touched(&self, calendar: &Calendar) -> Option<Touched> {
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
        Some(Touched {
            short: calendar.compact(at).text,
            said: format!("{what} {}", calendar.recent(at).in_sentence()),
            full: calendar.full(at),
        })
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

/// What a row says of an agent that can't go on, and when that was.
fn halt_words(halt: &Halt, calendar: &Calendar) -> String {
    match halt {
        Halt::OutOfUsage(words) => words.clone(),
        Halt::Stopped(fact) => {
            let mut words = fact.words.chars();
            let words: String = words
                .next()
                .into_iter()
                .flat_map(char::to_uppercase)
                .chain(words)
                .collect();
            let when = fact
                .at_ms
                .and_then(ui_controls::recorded_ms)
                .map(|at| format!(" {}", calendar.recent(at).in_sentence()))
                .unwrap_or_default();
            format!("{words}{when}")
        }
    }
}

/// How much there is to read, in words: what the columns' figures show.
fn size_words(size: &Size) -> Vec<String> {
    let lines = |count: u64, how: &str| {
        (count > 0).then(|| match count {
            1 => format!("1 line {how}"),
            count => format!("{count} lines {how}"),
        })
    };
    let changed = (size.files > 0).then(|| files(size.files));
    changed
        .into_iter()
        .chain(lines(size.additions, "added"))
        .chain(lines(size.deletions, "removed"))
        .collect()
}

/// When a row's work last changed: as its column has it, as a sentence has
/// it, and in full.
struct Touched {
    short: String,
    said: String,
    full: String,
}

/// One sentence a row says about its work, without its full stop, in the tone
/// of what it tells.
struct Said<'a> {
    text: Cow<'a, str>,
    class: TextClass,
    /// Whether the row has room for it, or else tells it on hover.
    drawn: bool,
}

/// Where a row's own menu leads, without the places its work doesn't have or
/// is losing.
fn row_choices<'a>(state: &State, row: &'a Row) -> Vec<menu::Item<OnRow<'a>, &'static str>> {
    RowCommand::ALL
        .into_iter()
        .filter(|command| state.row_effect(row, *command).is_some())
        .map(|command| {
            let (label, icon) = match command {
                RowCommand::OpenWorktree => ("Open worktree", Icon::OpenFolder),
                RowCommand::OpenOnGitHub => ("Open on GitHub", Icon::Browser),
                RowCommand::OpenLinearIssue => ("Open Linear issue", Icon::Browser),
                RowCommand::CopyBranch => ("Copy branch name", Icon::Copy),
            };
            menu::Item::Button(label, Some(icon.handle()), OnRow(&row.card, command))
        })
        .collect()
}

/// A choice of a row's menu, as the native menu takes one.
#[derive(Clone, Copy, PartialEq, Eq)]
struct OnRow<'a>(&'a CardRef, RowCommand);

impl menu::Action for OnRow<'_> {
    type Message = Action;

    fn message(&self) -> Action {
        Action::OnRow(self.0.clone(), self.1)
    }
}

/// When a row's work last changed, over which is what else is known of it.
fn time<'a>(touched: Touched, unsaid: Vec<String>, wide: bool) -> Element<'a, Action> {
    let time = design::caption(touched.short)
        .class(cosmic::theme::Text::Custom(design::muted_text))
        .wrapping(iced::widget::text::Wrapping::None);
    let tip = RichTip::new(touched.said).note(touched.full);
    let time = tooltip(time, unsaid.into_iter().fold(tip, RichTip::note));
    if wide {
        widget::container(time)
            .width(TOUCHED_WIDTH)
            .align_x(iced::alignment::Horizontal::Right)
            .into()
    } else {
        time
    }
}

/// How a run of text is drawn, read from the drawing theme.
type TextClass = fn(&Theme) -> iced::widget::text::Style;

/// The look of a row picked for the bar's actions: the accent, stronger where
/// the keyboard is and under the pointer.
fn picked_style(current: bool) -> cosmic::theme::Button {
    fn appearance<const CURRENT: bool>(
        theme: &Theme,
        focused: bool,
        hovered: bool,
    ) -> widget::button::Style {
        let mut accent = design::accent_color(theme);
        accent.a *= match (CURRENT, hovered) {
            (true, _) => 0.24,
            (false, true) => 0.15,
            (false, false) => 0.10,
        };
        ui_controls::focus_ring(
            widget::button::Style {
                background: Some(iced::Background::Color(accent)),
                border_radius: theme.cosmic().corner_radii.radius_s.into(),
                text_color: Some(theme.current_container().on.into()),
                ..design::button_style()
            },
            focused,
            theme,
        )
    }
    fn class<const CURRENT: bool>() -> cosmic::theme::Button {
        cosmic::theme::Button::Custom {
            active: Box::new(|focused, theme| appearance::<CURRENT>(theme, focused, false)),
            disabled: Box::new(|theme| appearance::<CURRENT>(theme, false, false)),
            hovered: Box::new(|focused, theme| appearance::<CURRENT>(theme, focused, true)),
            pressed: Box::new(|focused, theme| appearance::<CURRENT>(theme, focused, true)),
        }
    }
    if current {
        class::<true>()
    } else {
        class::<false>()
    }
}

/// The tabs, as the header and the way to them from an empty list name them.
const PULL_REQUESTS: &str = "Pull requests";
const BRANCHES: &str = "Branches";

fn finished_worktrees(count: usize) -> String {
    match count {
        1 => "1 finished worktree".to_owned(),
        count => format!("{count} finished worktrees"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The daemon's own words, and when it was.
    #[test]
    fn a_stopped_agent_is_said_with_when_it_stopped() {
        const NOW: u64 = 1_800_000_000_000;
        let calendar = Calendar::at_unix_ms(NOW);
        let stopped = |words: &str, at_ms| {
            halt_words(
                &Halt::Stopped(crate::chat::unfinished::Fact {
                    kind: words.into(),
                    words: words.into(),
                    unfinished: true,
                    at_ms,
                    detail: None,
                    restarted_at_ms: None,
                    pull_request: None,
                }),
                &calendar,
            )
        };
        assert_eq!(
            stopped("cut off", Some(NOW - 5 * 60_000)),
            "Cut off 5 min ago"
        );
        assert_eq!(stopped("crashed", None), "Crashed");
        let limited = Halt::OutOfUsage("Out of usage until 17:00".into());
        assert_eq!(halt_words(&limited, &calendar), "Out of usage until 17:00");
    }
}

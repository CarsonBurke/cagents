//! Draws the Candidates list: what to look for, the work to go through, and
//! what can be done with the work selected.
//!
//! A row is read in a glance: what the work does, then the latest thing that
//! matters about it, with how much there is to read in columns that line up
//! down the list. Rows are built only near what is on screen, and everything
//! that costs more than a lookup was worked out in [`super::rows`] when the
//! work changed.

use std::{borrow::Cow, collections::HashMap, path::PathBuf};

use cosmic::{
    Element, Theme,
    iced::{self, Alignment, Length, Padding},
    widget::{self, menu},
};

use super::{
    Action, CHAT_KEY, Cursor, FILTER_ID, Folders, Halt, LIST_ID, PROJECT_CONTROL_ID,
    REVIEWS_CONTROL_ID, RowCommand, SELECTED_CONTROL_ID, State, author, candidates, files, fold_id,
    outbox::{self, Standing},
    row_id,
    rows::{self, Fold, Group, Line, Row},
};
use crate::{
    agent::{Provider, standing::Standing as Doing},
    candidates::{Candidate, CommentOutcome, steward::State as Stage},
    design::{self, space},
    interaction::{
        RichTip, context_menu_lazy, control_key, focused_unclaimed_key, is_space, tooltip,
    },
    model::TerminalId,
    settings::PullRequestFilter,
    sidebar::{AttentionState, MARK_DONE_LABEL, RowDeletion, WorktreePullRequestState},
    steward_ui,
    ui_controls::{
        self, Calendar, CheckState as Checked, ChecksSummary, Close, FadeText, Holds, Icon,
        MarkSweep, hover_reveal, icon_button,
        listbox::{listbox, option_id, walked_option_of},
        mark_sweep, owned, placeholder, pointer_moves_focus, popover_choice, popover_scroll,
        row_mark, scrolling_popover, scrolling_width, trailing_keeping, trailing_yielding,
    },
    work::{CheckState, Item, PullRequest, Review, Size, WorkSession as _, holders::SendBack},
    work_ui::{self, CardRef, Toned, sized_glyph},
};

/// The narrowest the filter field may be before the controls after it wrap
/// beneath.
const FILTER_MIN_WIDTH: f32 = 176.0;
const MENU_WIDTH: f32 = 280.0;
/// Room for the title of most pull requests, which is what tells them apart.
const REVIEWS_WIDTH: f32 = 440.0;

/// The least from the middle of a row's icon to that of its checkbox, which is
/// as large as a row's icon, for a gap between them.
const CHECK_BELOW_ICON: f32 =
    (design::LEADING_ICON_SIZE + design::ROW_ICON_SIZE) as f32 / 2.0 + 1.0;

/// The least a row is tall, which holds its lines at the default text size.
const ROW_MIN_HEIGHT: f32 = 48.0;
const ROW_TOP: f32 = 5.0;
const ROW_BOTTOM: f32 = 6.0;

/// How tall a row is: what the work does, over a line about it.
fn row_height(typography: design::TypographyConfig) -> f32 {
    let lines = typography.line_body() + space::XXS + typography.line_caption();
    (ROW_TOP + lines + ROW_BOTTOM).max(ROW_MIN_HEIGHT)
}

/// From a row's top to the middle of its title, where its icon is.
fn title_center() -> f32 {
    ROW_TOP + design::line_body() / 2.0
}

/// From a row's top to the middle of its checkbox: that of the first line about
/// it, or a little lower where small text would have it touch the icon.
fn check_center() -> f32 {
    let about = ROW_TOP + design::line_body() + space::XXS + design::line_caption() / 2.0;
    about.max(title_center() + CHECK_BELOW_ICON)
}

/// The line that names a project over its rows.
const HEADING_HEIGHT: f32 = 32.0;
/// A line that folds rows away.
const FOLD_HEIGHT: f32 = 26.0;
/// Between one line and the next.
const LINE_GAP: f32 = design::BORDER_WIDTH;
/// A row's leading edge, which holds its icon over its checkbox and is where
/// it is selected. Both keep to the list grid's icon column, and what follows starts on
/// its label column, under the text of the filter field.
const MARK_WIDTH: f32 = design::list::INSET + design::list::TEXT_INDENT;
/// What a row says of its agent that stopped keeps this much room from what
/// blocks the work beside it.
const LEAST_HALT_WIDTH: f32 = 48.0;
/// With less room than this beside what most needs a look, the first words of a
/// summary say nothing, and it is left out.
const LEAST_SUMMARY_WIDTH: f32 = 120.0;
/// Room for the agent on a row's work, whether or not there is one.
const AGENT_WIDTH: f32 = 22.0;
/// The most a figure or a sign takes at the caption size.
fn figure_width() -> f32 {
    7.0 * design::text_caption() / design::TEXT_CAPTION
}

/// How much taller a row may get once it says why its worktree couldn't be
/// deleted: most reasons fit on three lines, even in a narrow list.
pub(super) fn failure_growth() -> f32 {
    2.0 * design::line_caption()
}

/// How much room `lines` take, one after another, where no row has grown.
pub(super) fn height_of(lines: &[Line]) -> f32 {
    let row = row_height(design::typography());
    let tall: f32 = lines
        .iter()
        .map(|line| match line {
            Line::Project(_) => HEADING_HEIGHT,
            Line::Row(_) => row,
            Line::Fold(_) => FOLD_HEIGHT,
        })
        .sum();
    tall + lines.len().saturating_sub(1) as f32 * LINE_GAP
}

pub(super) struct View<'a> {
    pub(super) state: &'a State,
    pub(super) work: &'a work_ui::State,
    pub(super) folders: Folders<'a>,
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
        let parts = vec![
            // A button takes only Enter by itself; here Space would reach
            // the list and select the row behind it.
            crate::interaction::space_presses(self.header()),
            // A row that moved from under the pointer would have another
            // pressed. It is there with nothing listed too, so that the
            // pointer is never thought over rows that are gone.
            widget::mouse_area(self.body())
                .on_enter(Action::Pointed(true))
                .on_exit(Action::Pointed(false))
                .into(),
        ];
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
        let mut toolbar = ui_controls::field_toolbar(self.filter_field(), FILTER_MIN_WIDTH);
        if let Some(picker) = self.project_picker() {
            toolbar = toolbar.push(picker);
        }
        let toolbar = toolbar
            .spacing(space::S)
            .line_spacing(space::XS)
            .line_height(design::PRIMARY_CONTROL_SIZE);
        let mut header = vec![toolbar.into()];
        if state.ready() {
            // One line, so that nothing beneath moves as reviews are asked
            // for and given.
            let kinds = (!state.rows.is_empty()).then(|| self.kinds());
            header.extend(match (kinds, self.reviews()) {
                (Some(kinds), Some(reviews)) => Some(
                    ui_controls::pane_toolbar(kinds)
                        .push(reviews)
                        .spacing(space::S)
                        .line_spacing(space::XS)
                        .into(),
                ),
                (kinds, reviews) => kinds.or(reviews),
            });
        }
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

    fn filter_field(&self) -> Element<'a, Action> {
        let state = self.state;
        let name = match state.counts.all {
            0 => "Filter candidates".to_owned(),
            count => format!("Filter {}", candidates(count)),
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
                menu_list(
                    pointer_moves_focus(widget::column::with_children(items)),
                    MENU_WIDTH,
                )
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
        menu_button(
            id,
            label,
            (name, name),
            open,
            (!self.modal_open).then(|| toggle(!open)),
            open.then(content),
            widget::popover::Position::Bottom,
            toggle(false),
        )
    }

    /// Kinds of work to narrow the list to, each with how much there is.
    fn kinds(&self) -> Element<'a, Action> {
        let state = self.state;
        let counts = state.counts;
        let filter = &state.filter;
        let label = |name: &'static str, count: usize, on: bool| {
            let words = |text: Cow<'static, str>| {
                design::body(text)
                    .class(if on {
                        cosmic::theme::Text::Default
                    } else {
                        cosmic::theme::Text::Custom(design::muted_text)
                    })
                    .wrapping(iced::widget::text::Wrapping::None)
            };
            let mut label = vec![words(name.into()).into()];
            if count > 0 {
                label.push(words(count.to_string().into()).into());
            }
            widget::row::with_children(label).spacing(space::XS)
        };
        let working = {
            let on = filter.worked_on;
            self.toggle(
                label("Working", counts.worked_on, on),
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
        let kind = |name: &'static str, count: usize, choice, only: &'static str, tip| {
            let on = filter.pull_requests == choice;
            self.toggle(
                label(name, count, on),
                on,
                format!("{only}, {}", candidates(count)),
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
            kind(
                "Branches",
                counts.local,
                PullRequestFilter::Without,
                "Only branches without a pull request",
                "Only branches without a pull request",
            ),
            kind(
                "Open",
                counts.open,
                PullRequestFilter::With,
                "Open pull requests and agents at work",
                "Open pull requests and agents at work",
            ),
        ])
        .spacing(space::XXS)
        .align_y(Alignment::Center)
        .wrap()
        .into()
    }

    /// The pull requests of others that wait for the person's review, which
    /// aren't work of theirs to list: how many there are in the projects
    /// shown, opening the one there is or all of them to choose from.
    fn reviews(&self) -> Option<Element<'a, Action>> {
        let state = self.state;
        let reviews: Vec<_> = state.reviews().collect();
        let words = match reviews.len() {
            0 => return None,
            1 => "1 pull request waits for your review".to_owned(),
            count => format!("{count} pull requests wait for your review"),
        };
        let only = match reviews[..] {
            [only] => Some(only.clone()),
            _ => None,
        };
        let open = only.is_none() && state.menu == Some(REVIEWS_CONTROL_ID) && !self.modal_open;
        let mut label = vec![
            sized_glyph(
                Icon::PullRequest,
                design::accent_color,
                design::LEADING_ICON_SIZE,
            ),
            design::body(words.clone())
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
        ];
        if only.is_none() {
            label.push(
                widget::icon(Icon::ChevronDown.handle())
                    .size(design::COMPACT_ICON_SIZE)
                    .into(),
            );
        }
        let anchor = widget::button::custom(
            widget::row::with_children(label)
                .spacing(space::XS)
                .align_y(Alignment::Center),
        )
        .name(words)
        .id(widget::Id::new(REVIEWS_CONTROL_ID))
        .class(ui_controls::control_style(open, None))
        .padding([space::XS, space::S])
        .on_press_maybe(self.gated(match only {
            Some(only) => Action::OpenReview(only),
            None => Action::ReviewsMenu(!open),
        }));
        Some(scrolling_popover(
            anchor,
            open.then(|| self.review_choices(reviews)),
            widget::popover::Position::Bottom,
            Close::new(
                Action::ReviewsMenu(false),
                widget::Id::new(REVIEWS_CONTROL_ID),
                Action::Dismiss,
            ),
        ))
    }

    /// The pull requests that wait for the person's review, to choose from.
    pub(super) fn review_choices(&self, reviews: Vec<&'a super::Review>) -> Element<'a, Action> {
        let items = reviews.into_iter().map(|review| {
            let project = self.state.facts.project_name(&review.project);
            ui_controls::popover_item(
                Icon::PullRequest.handle(),
                review.title.as_str(),
                format!("{project} #{}", review.number),
                Action::OpenReview(review.clone()),
            )
            .description(format!("{project} #{}", review.number))
            .into()
        });
        menu_list(
            pointer_moves_focus(widget::column::with_children(items)),
            REVIEWS_WIDTH,
        )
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
        let calendar = Calendar::at_unix_ms(state.now_ms.max(1));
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
                    Line::Row(row) => view.row(&state.rows[row], option, &calendar, &marks),
                    Line::Fold(fold) => view.fold(fold, option),
                }
            })
            .spacing(LINE_GAP)
            .estimate(row_height(design::typography()))
            .keep_built(stop.map(|line| state.keys[line]))
            .note_places(&state.row_places),
            option_id(LIST_ID),
            "Candidates",
        );
        let list = mark_sweep(list, &sweep).on_end(Action::CheckEnd);
        // A row the keyboard moves to scrolls into view as it takes focus.
        crate::interaction::reveal_focus(crate::interaction::overflow_fade_y(
            crate::interaction::track_scroll_y_changes(
                ui_controls::keep_in_place(
                    widget::scrollable(
                        widget::container(list)
                            .padding(design::list::scroll_padding(0.0).bottom(space::L)),
                    )
                    .id(widget::Id::new(LIST_ID))
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        design::scrollbar(),
                    ))
                    .width(Length::Fill)
                    .height(Length::Fill),
                ),
                &state.scroll,
            ),
            design::base,
        ))
    }

    /// Why nothing is listed. Work that only the choices in the header hide
    /// is one press away.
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
        if let Some((place, found)) = state.elsewhere() {
            let show = if place.project != state.filter.project {
                "Look in all projects".to_owned()
            } else {
                let what = match (place.pull_requests, found) {
                    (PullRequestFilter::With, _) => "open",
                    (PullRequestFilter::Without, 1) => "branch",
                    (PullRequestFilter::Without, _) => "branches",
                    (PullRequestFilter::Any, 1) => "candidate",
                    (PullRequestFilter::Any, _) => "candidates",
                };
                if place.worked_on == state.filter.worked_on {
                    format!("Show {found} {what}")
                } else {
                    format!("Show {found} {what} without an agent")
                }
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
        let nothing = match (state.filter.pull_requests, state.filter.worked_on) {
            _ if unread => "Couldn’t read the pull requests",
            (PullRequestFilter::With, false) => "No open pull requests",
            (PullRequestFilter::Without, false) => "No branches without a pull request",
            (PullRequestFilter::Without, true) => "No agent is on a branch without a pull request",
            (PullRequestFilter::Any, false) => "No candidates",
            (PullRequestFilter::With | PullRequestFilter::Any, true) => "No agent is at work",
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

    /// A project's picture and name over its rows. The checkbox that selects
    /// them all keeps to the column of theirs.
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
        let hover = hover_reveal::Region::new();
        let heading = widget::row::with_children(vec![
            row_mark(Checked::of(picked, total), format!("Select all of {name}"))
                .region(&hover)
                .shown(!state.selection.is_empty())
                .width(MARK_WIDTH)
                .on_press_maybe(self.gated(Action::CheckProject(group.project.clone())))
                .into(),
            ui_controls::passive_icon(self.picture(&group.project), design::LEADING_ICON_SIZE),
            widget::Space::new().width(space::S).into(),
            design::body(name)
                .font(cosmic::font::semibold())
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
            widget::Space::new().width(space::S).into(),
            count,
        ])
        .align_y(Alignment::Center)
        .height(HEADING_HEIGHT);
        hover_reveal::region(heading, &hover)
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
            Fold::Old => widget::container(ui_controls::passive_icon(
                Icon::History.handle(),
                design::LEADING_ICON_SIZE,
            ))
            .center_x(MARK_WIDTH)
            .into(),
            Fold::Finished => {
                let picked = (state.pickable(fold))
                    .filter(|card| state.selection.contains(card))
                    .count();
                row_mark(
                    Checked::of(picked, state.pickable(fold).count()),
                    format!("Select all {words}"),
                )
                .width(MARK_WIDTH)
                .shown(true)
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
        .class(crate::sidebar::sidebar_button_style(
            state.cursor == Some(Cursor::Fold(fold)),
        ))
        .padding(0)
        .width(Length::Fill)
        .height(FOLD_HEIGHT)
        .on_press_maybe(self.gated(Action::Fold(fold, !unfolded)));
        place.option(button, false)
    }

    /// A row: its icon and checkbox, what the work does and when it last changed, the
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
        let halt = state.halt(row);
        let words = self.words(&entry, halt.map(|(_, halt)| halt), calendar);

        let mut title = vec![
            ui_controls::fade_text(row.title.as_str())
                .width(Length::Fill)
                .into(),
        ];
        let touched = entry.touched(calendar);
        let name = self.name(&entry, halt.is_some(), words.as_ref(), touched.as_ref());
        title.extend(touched.map(|touched| {
            tooltip(
                design::caption(touched.short)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::None),
                RichTip::new(touched.said).note(touched.full),
            )
        }));

        let mut about = Vec::with_capacity(6);
        if row.fold.is_some()
            && state.listing.names_projects
            && state.facts.avatars.contains_key(&row.card.project)
        {
            about.push(tooltip(
                ui_controls::passive_icon(
                    self.picture(&row.card.project),
                    design::COMPACT_ICON_SIZE,
                ),
                state.facts.project_name(&row.card.project),
            ));
        }
        // Why its worktree is still there is all there is to go by, so it is
        // read to its end however narrow the list, and the row grows with it.
        let whole = matches!(state.deletion(row), Some(RowDeletion::Failed { .. }));
        let words = match words {
            Some(words) if whole => words.paragraph(),
            Some(words) => words.line(),
            None => widget::Space::new().width(Length::Fill).into(),
        };
        let mut beside = self.size(row);
        let steward = state.steward.as_deref();
        let stewarded = steward.zip(state.stewarded(&row.card));
        beside.extend(stewarded.map(|(queue, stewarded)| {
            let landing = state.landing(row, stewarded);
            steward_ui::state_text(
                steward_ui::words(queue, stewarded, landing),
                stewarded,
                landing,
            )
        }));
        beside.push(entry.status());
        // What stands beside the words keeps to their first line.
        let on_first_line = |items: Vec<Element<'a, Action>>| {
            widget::row::with_children(items)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .height(design::line_caption())
        };
        if !about.is_empty() {
            about = vec![on_first_line(about).into()];
        }
        about.extend([words, on_first_line(beside).into()]);

        let tall = row_height(design::typography());
        let hover = hover_reveal::Region::new();
        let button = widget::button::custom(
            widget::row::with_children(vec![
                row_mark(selected, format!("Select {}", row.title))
                    .beneath(entry.glyph(), title_center(), check_center())
                    .region(&hover)
                    .shown(!state.selection.is_empty())
                    .width(MARK_WIDTH)
                    .on_press_maybe(self.gated(Action::Check(row.card.clone())))
                    .sweep(sweep, Action::CheckTo(row.card.clone()))
                    .into(),
                widget::column::with_children(vec![
                    widget::row::with_children(title)
                        .spacing(space::M)
                        .align_y(Alignment::Center)
                        .height(design::line_body())
                        .into(),
                    widget::row::with_children(about).spacing(space::S).into(),
                ])
                .spacing(space::XXS)
                .padding(Padding::ZERO.top(ROW_TOP).bottom(ROW_BOTTOM))
                .width(Length::Fill)
                .into(),
                // No row is lower than the others.
                widget::Space::new().width(space::S).height(tall).into(),
                // Its button is pressed by a Space on it, which selects the row
                // anywhere else in it.
                widget::container(crate::interaction::space_presses(
                    self.agent(&entry, halt, calendar),
                ))
                .center_x(AGENT_WIDTH)
                .center_y(tall)
                .into(),
            ])
            .height(Length::Shrink),
        )
        .name(name)
        .id(row_id(&row.card))
        .class(crate::sidebar::sidebar_button_style(current))
        .padding(Padding::ZERO.right(space::S))
        .width(Length::Fill)
        .height(if whole {
            Length::Shrink
        } else {
            Length::Fixed(tall)
        })
        .on_press_maybe(self.gated(Action::Click(row.card.clone())));
        let mut button = owned(row.card.clone(), hover_reveal::region(button, &hover));
        if let Some(item) = entry.item {
            let queue = steward.filter(|_| state.item_to_steward(row).is_some());
            let view = *self;
            button = context_menu_lazy(button, move || {
                let steward = queue.map_or_else(Vec::new, |queue| {
                    let choices = state.steward_choices(queue, item, selected);
                    steward_ui::menu_choices(&choices, Action::Steward)
                });
                view.row_menu(row, item, steward)
            });
        }
        // Space selects the row, as it does wherever the keyboard is in the
        // list, rather than pressing it, which opens it.
        let toggle = self.gated(Action::ToggleRow(row.card.clone()));
        let button = focused_unclaimed_key(button, move |event| {
            is_space(event).then(|| toggle.clone()).flatten()
        });
        // With work selected, Enter on the row goes on to the message about
        // it. The button in it is still pressed.
        let view = *self;
        let button = control_key(row_id(&row.card), button, move |event| {
            let text = state.typed_about_selection(event)?;
            text.is_empty()
                .then(|| view.gated(Action::Write(text)))
                .flatten()
        });
        place.option(button, selected)
    }

    /// A row's menu: where it leads and what `steward` offers, a line between
    /// one group and the next.
    pub(super) fn row_menu(
        &self,
        row: &Row,
        item: &Item,
        steward: Vec<menu::Tree<Action>>,
    ) -> Vec<menu::Tree<Action>> {
        let [sessions, open, copy, delete] =
            (self.places(row, item)).map(|group| choices(&row.card, &group));
        let mut entries = Vec::new();
        for group in [sessions, open, copy, steward, delete] {
            if !entries.is_empty() && !group.is_empty() {
                entries.push(choices_divider());
            }
            entries.extend(group);
        }
        entries
    }

    /// Where a row's own menu leads, in groups, without the places its work
    /// doesn't have or is losing: what runs in its worktree, each by name
    /// where there are several, then the worktree and what is written of the
    /// work elsewhere, then what can be copied, and apart from them all what
    /// takes the worktree away.
    fn places(&self, row: &Row, item: &Item) -> [Vec<Choice>; 4] {
        let sessions = match item.sessions.as_slice() {
            [session] => {
                let (label, icon) = match session.provider {
                    Some(_) => ("Open chat", Icon::Chat),
                    None => ("Open terminal", Icon::Terminal),
                };
                vec![Choice::new(
                    label,
                    icon,
                    RowCommand::OpenSession(session.id),
                )]
            }
            _ => (self.work.named_sessions(item).into_iter())
                .map(|(session, name)| Choice {
                    label: name,
                    icon: (session.provider)
                        .map_or_else(|| Icon::Terminal.handle(), ui_controls::provider_icon),
                    command: RowCommand::OpenSession(session.id),
                })
                .collect(),
        };
        let mut open = vec![Choice::new(
            "Open worktree",
            Icon::Worktree,
            RowCommand::OpenWorktree,
        )];
        open.extend(self.folders.editors.iter().map(|editor| Choice {
            label: editor.open_label(),
            icon: crate::external_editor::icon(editor),
            command: RowCommand::OpenEditor(editor.id.clone()),
        }));
        let reveal = match self.folders.device {
            Some(device) => format!("Browse files on {device}"),
            None => "Show in file manager".to_owned(),
        };
        open.extend([
            Choice::new(reveal, Icon::OpenFolder, RowCommand::Reveal),
            Choice::new("Open on GitHub", Icon::Browser, RowCommand::OpenOnGitHub),
            Choice::new(
                "Open Linear issue",
                Icon::Browser,
                RowCommand::OpenLinearIssue,
            ),
        ]);
        let copy = vec![
            Choice::new("Copy branch name", Icon::Copy, RowCommand::CopyBranch),
            Choice::new("Copy path", Icon::CopyPath, RowCommand::CopyPath),
        ];
        let delete = vec![Choice::new(
            "Delete worktree",
            Icon::Delete,
            RowCommand::DeleteWorktree,
        )];
        [sessions, open, copy, delete].map(|mut group| {
            group.retain(|place| self.state.row_effect(row, &place.command).is_some());
            group
        })
    }

    /// What the menu of `row` offers of its own, a list for each group.
    #[cfg(test)]
    pub(super) fn offered(&self, row: &Row) -> Vec<Vec<String>> {
        let groups = self.places(row, self.state.item(row).expect("on the board"));
        (groups.into_iter())
            .filter(|group| !group.is_empty())
            .map(|group| group.into_iter().map(|place| place.label).collect())
            .collect()
    }

    /// What `row` says most stands in the work's way, and its color.
    #[cfg(test)]
    pub(super) fn hindered(
        &self,
        row: &'a Row,
        calendar: &Calendar,
        theme: &Theme,
    ) -> Option<(String, iced::Color)> {
        let halt = self.state.halt(row).map(|(_, halt)| halt);
        let (said, class) = self.words(&self.entry(row), halt, calendar)?.also?;
        Some((said.into_owned(), class(theme).color?))
    }

    /// The color of the status mark of `row`.
    #[cfg(test)]
    pub(super) fn status_color(&self, row: &'a Row, theme: &Theme) -> Option<iced::Color> {
        self.entry(row).look().map(|(_, tone)| tone(theme))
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
    fn sent_back(
        &self,
        entry: &Entry<'a>,
        halt: Option<&Halt>,
    ) -> Option<(Cow<'a, str>, TextClass)> {
        let became = self.work.sent_back(entry.item?)?;
        let stewarded = (self.state.stewarded(&entry.row.card)).map(|stewarded| stewarded.state);
        let said = if became.needs_you() {
            let stopped = matches!(became, SendBack::AgentStopped | SendBack::AgentCutOff)
                && matches!(halt, Some(Halt::Stopped(_)));
            // Work that is being stewarded, or will be, needs nothing of the
            // person yet.
            stopped
                || matches!(
                    stewarded,
                    Some(Stage::Queued | Stage::Running | Stage::NeedsMe)
                )
        } else {
            *became == SendBack::Sent && stewarded == Some(Stage::Running)
        };
        if said {
            return None;
        }
        let class: TextClass = if became.needs_you() {
            design::warning_text
        } else {
            design::muted_text
        };
        Some((became.label()?.into(), class))
    }

    /// A row under a fold has no project heading. Without a picture, its
    /// second line names the project, which the accessible name reads too.
    fn project_in_words(&self, row: &Row) -> bool {
        row.fold.is_some()
            && self.state.listing.names_projects
            && !self.state.facts.avatars.contains_key(&row.card.project)
    }

    /// What a row says beneath its title: what the work is about, and beside
    /// that the one thing that most stands in its way, which is an agent there
    /// that waits for the person, what became of problems sent back to its
    /// agent, what keeps it from landing, or commits left behind.
    ///
    /// Something newer takes the place of what it is about: that its worktree
    /// is being deleted or couldn't be, the person's comment to its agent until
    /// it has arrived, an agent there that can't go on, what they left unsent,
    /// and what became of an earlier pull request. Work that shares its title
    /// with other work says which it is first.
    fn words(
        &self,
        entry: &Entry<'a>,
        halt: Option<&'a Halt>,
        calendar: &Calendar,
    ) -> Option<Words<'a>> {
        let state = self.state;
        let row = entry.row;
        let mut lead = Vec::new();
        if self.project_in_words(row) {
            lead.push(state.facts.project_name(&row.card.project).into_owned());
        }
        if row.namesake
            && let Some(item) = entry.item
        {
            lead.push(work_ui::name(item).to_owned());
        }
        // Why its agent can't go on says more than that it doesn't.
        let needs = (entry.item.and_then(rows::agent_to_help))
            .and_then(|session| AttentionState::of_standing(session.doing()))
            .filter(|needs| needs.waits_on_user() || halt.is_none())
            .map(|needs| (needs, needs.look().label));
        let waiting = needs.filter(|(needs, _)| needs.waits_on_user());
        let unsent = entry
            .filed
            .and_then(|candidate| state.unsent.get(&candidate.id));
        let mut also: Also<'a> = waiting
            .map(|(_, waiting)| (waiting.into(), design::warning_text as _))
            .or_else(|| self.sent_back(entry, halt))
            .or_else(|| {
                let trouble = entry.trouble().into_iter().next()?;
                // Its status mark has the color.
                Some((trouble.into(), design::muted_text as _))
            })
            .or_else(|| {
                let (needs, stopped) = needs?;
                let class: TextClass = match needs {
                    // It goes on without the person once there is usage again.
                    AttentionState::Limited => design::muted_text,
                    _ => design::warning_text,
                };
                Some((stopped.into(), class))
            })
            // Its status mark says so beside any of the others.
            .or_else(|| {
                entry
                    .unpushed()
                    .then(|| (UNPUSHED.into(), design::muted_text as _))
            });
        let comment = entry
            .item
            .filter(|_| row.pull_request)
            .and_then(|item| state.outbox.standing(&item.pull_request.as_ref()?.url));
        let mut arrived = false;
        // Until their comment has arrived, what the person wrote may be lost.
        let comment: Option<(Cow<'a, str>, TextClass)> = match comment {
            Some(Standing::NotSent(why)) => Some((
                format!("Your comment wasn’t sent: {why}").into(),
                design::destructive_text,
            )),
            Some(Standing::Unsure) => Some((
                "Your comment may not have arrived".into(),
                design::warning_text,
            )),
            Some(Standing::Sending) => Some(("Sending your comment…".into(), design::muted_text)),
            Some(Standing::Arrived) => {
                arrived = true;
                None
            }
            None => None,
        };
        let deletion = state.deletion(row);
        let deletion_words: Option<(Cow<'a, str>, TextClass)> = deletion.map(|deletion| {
            match deletion {
                RowDeletion::Deleting => ("Deleting its worktree…".into(), design::muted_text as _),
                // Kept on purpose, for it is no longer what the person confirmed.
                RowDeletion::Failed {
                    reason,
                    review: true,
                    ..
                } => (
                    format!("Its worktree was kept: {}", reason.trim_end_matches('.')).into(),
                    design::warning_text as _,
                ),
                RowDeletion::Failed { reason, .. } => (
                    format!(
                        "Its worktree couldn’t be deleted: {}",
                        reason.trim_end_matches('.')
                    )
                    .into(),
                    design::destructive_text as _,
                ),
            }
        });
        let mut summary = false;
        let (text, class): (Cow<'a, str>, TextClass) = if let Some(halt) = halt {
            let class: TextClass = match halt {
                // It goes on without the person once there is usage again.
                Halt::OutOfUsage { .. } => design::muted_text,
                Halt::Stopped(_) => design::warning_text,
            };
            (halt_words(halt, also.is_none(), calendar).into(), class)
        } else if let Some(unsent) = unsent {
            let words = if unsent.is_sending() {
                "Sending your feedback…"
            } else if unsent.has_drafts() {
                "You have review comments you haven’t sent"
            } else {
                "You have feedback you haven’t sent"
            };
            (words.into(), design::accent_text)
        } else if arrived {
            ("Your comment was sent".into(), design::muted_text)
        } else if row.default_branch {
            let left = (entry.item).map(rows::left_on_default_branch);
            (left.unwrap_or_default().into(), design::muted_text)
        } else if let Some(because) = (entry.item)
            .filter(|_| !row.is_work())
            .and_then(rows::finished_because)
        {
            (because.into(), design::muted_text)
        } else if let Some(earlier) = (entry.item).and_then(rows::earlier_pull_request) {
            (earlier.into(), design::muted_text)
        } else {
            let filed = row
                .filed
                .and_then(|filed| state.summaries.get(filed)?.as_deref());
            // Beside a branch's name it tells which work this is.
            summary = lead.is_empty();
            let words = rows::summary(entry.item, filed)
                .filter(|summary| !summary.is_empty())
                .map(Cow::from)
                .or_else(|| entry.distance().map(Cow::from))
                .or_else(|| (entry.item).and_then(rows::only_uncommitted).map(Cow::from));
            (words.unwrap_or_default(), design::muted_text)
        };
        // An agent that stopped, or else what stands in the way, is still said
        // beside that, unless the work is about to go.
        let stands = halt.map(|_| (text.clone(), class)).or_else(|| also.clone());
        let stands = stands.filter(|_| deletion != Some(&RowDeletion::Deleting));
        let (text, class) = match (deletion_words, comment) {
            (Some(deletion), comment) => {
                summary = false;
                also = comment.or(stands);
                deletion
            }
            (None, Some(comment)) => {
                summary = false;
                also = stands;
                comment
            }
            // With nothing to say what it is about, that stands alone.
            (None, None) if text.is_empty() && lead.is_empty() => {
                also.take().unwrap_or((text, class))
            }
            (None, None) => (text, class),
        };
        (!lead.is_empty() || !text.is_empty() || also.is_some()).then(|| Words {
            lead: lead.join(" · "),
            text,
            class,
            also,
            yields: summary,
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
                .width((f32::from(figures) + 1.0) * figure_width())
                .align_x(iced::alignment::Horizontal::Right)
                .into()
            })
        };
        let added = lines('+', size.additions, figures.added, design::added_text);
        let removed = lines('−', size.deletions, figures.removed, design::removed_text);
        let changed = (figures.files > 0).then(|| {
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
                        + f32::from(figures.files) * figure_width(),
                )
                .into()
        });
        [added, removed, changed].into_iter().flatten().collect()
    }

    /// Who is on a row's work: turning while they are at it, asking for the
    /// person when they wait, and faint when they are done. One that can't go
    /// on opens its chat, where the person can help it.
    fn agent(
        &self,
        entry: &Entry<'a>,
        halt: Option<(TerminalId, &'a Halt)>,
        calendar: &Calendar,
    ) -> Element<'a, Action> {
        if let Some((chat, halt)) = halt {
            let state = match halt {
                Halt::OutOfUsage { goes_on: true, .. } => AttentionState::UsageWait,
                Halt::OutOfUsage { .. } => AttentionState::Limited,
                Halt::Stopped(fact) => AttentionState::of_left(fact),
            };
            if let Some(icon) = state.glyph() {
                return icon_button(icon, halt_tip(halt, calendar))
                    .compact()
                    .tone(state.look().tone.color())
                    .on_press_maybe(self.gated(Action::OpenChat(chat)))
                    .into();
            }
        }
        let Some((item, session)) = entry.item.zip(entry.agent()) else {
            // Whoever filed it, while they are still around.
            return entry
                .filed
                .and_then(|candidate| author(candidate, &self.state.sessions))
                .and_then(|session| session.provider)
                .map_or_else(|| widget::Space::new().into(), resting);
        };
        let mark = match AttentionState::of_standing(session.doing()) {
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
            None => session
                .provider
                .map_or_else(|| widget::Space::new().into(), resting),
        };
        tooltip(mark, self.work.sessions_tip(item))
    }

    /// What a screen reader announces for a row: what the work is called and
    /// how it stands, then the rest of what the row says.
    fn name(
        &self,
        entry: &Entry<'a>,
        halted: bool,
        words: Option<&Words<'a>>,
        touched: Option<&Touched>,
    ) -> String {
        let state = self.state;
        let row = entry.row;
        let mut name = vec![row.title.clone()];
        match &entry.pull_request {
            Some(known) => name.push(format!(
                "{} #{}",
                work_ui::pull_request_words_in_sentence(known.state, known.holds),
                known.pull_request.number
            )),
            None => name.push("local".to_owned()),
        }
        if state.listing.names_projects && !self.project_in_words(row) {
            name.push(state.facts.project_name(&row.card.project).into_owned());
        }
        // What keeps the agent from going on is among the words.
        if row.worked_on
            && !halted
            && let Some(state @ (AttentionState::Working | AttentionState::Background)) = entry
                .agent()
                .and_then(|session| AttentionState::of_standing(session.doing()))
        {
            name.push(format!("an agent is {}", state.in_sentence()));
        }
        if let Some(words) = words {
            name.extend((!words.lead.is_empty()).then(|| words.lead.clone()));
            name.extend((!words.text.is_empty()).then(|| words.text.to_string()));
            name.extend(words.also.as_ref().map(|(also, _)| also.to_string()));
        }
        // What its status mark says, but for what the line about it does.
        name.extend(entry.said().into_iter().filter(|said| {
            words.is_none_or(|words| {
                words.text != *said && words.also.as_ref().is_none_or(|(also, _)| also != said)
            })
        }));
        if let Some((queue, stewarded)) = state.steward.as_deref().zip(state.stewarded(&row.card)) {
            name.push(format!(
                "{} in the steward queue",
                steward_ui::words(queue, stewarded, state.landing(row, stewarded))
            ));
        }
        name.extend(size_words(&row.size));
        name.extend(touched.map(|touched| touched.said.clone()));
        name.join(", ")
    }
}

/// A button that opens a menu at `position`, saying what it shows now. `names`
/// are what assistive technology and its tooltip call it.
#[allow(clippy::too_many_arguments)]
fn menu_button<'a>(
    id: &'static str,
    label: impl Into<Cow<'a, str>> + 'a,
    (name, tip): (impl Into<Cow<'a, str>>, &'static str),
    open: bool,
    toggle: Option<Action>,
    content: Option<Element<'a, Action>>,
    position: widget::popover::Position,
    close: Action,
) -> Element<'a, Action> {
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
    .on_press_maybe(toggle);
    scrolling_popover(
        tooltip(anchor, tip),
        content,
        position,
        Close::new(close, widget::Id::new(id), Action::Dismiss),
    )
}

/// What the message under the list is about, and what else can be done with
/// it. Everything that needs no agent is quieter than the message.
pub(super) fn selection_row(state: &State, modal_open: bool) -> Element<'_, Action> {
    let gated = |action: Action| (!modal_open).then_some(action);
    let rows = state.selected_rows();
    let listed = rows.len();
    let hidden = state.selection.len() - listed;
    let open = state.menu == Some(SELECTED_CONTROL_ID) && !modal_open;
    let all = candidates(state.selection.len());
    let (count, name, tip) = if hidden == 0 {
        (
            all.clone(),
            format!("{all} selected"),
            "Sent with each one's link, worktree and comments",
        )
    } else {
        (
            format!("{all}, {hidden} hidden"),
            format!("{all} selected, {hidden} hidden"),
            "Only the selected rows in the list are acted on",
        )
    };
    let chip = menu_button(
        SELECTED_CONTROL_ID,
        count,
        (name, tip),
        open,
        gated(Action::SelectedMenu(!open)),
        open.then(|| selected_list(state)),
        widget::popover::Position::Top,
        Action::SelectedMenu(false),
    );
    let mut selected = vec![chip];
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
            .on_press_maybe(gated(Action::SelectAll)),
            RichTip::new("Select every row listed").shortcut(format!(
                "{}+A",
                crate::settings::ModifierNames::CURRENT.primary
            )),
        ));
    }
    selected.push(
        icon_button(Icon::Close, "Clear selection")
            .chord(Some("Escape"))
            .on_press_maybe(gated(Action::ClearSelection))
            .into(),
    );
    let mut toolbar = ui_controls::pane_toolbar(
        widget::row::with_children(selected)
            .spacing(space::XXS)
            .align_y(Alignment::Center),
    );
    if listed > 1 {
        toolbar = toolbar.push(tooltip(
            ui_controls::field::toggle(state.separate())
                .label(format!("{listed} separate chats"))
                .on_toggle_maybe((!modal_open).then_some(Action::Separate)),
            "Give each candidate its own chat",
        ));
    }
    // Each says how many it is about where that isn't all of them.
    let choice = |icon: Icon, all: &'static str, count: usize, some: String, action: Action| {
        let label = if count == listed {
            Cow::Borrowed(all)
        } else {
            some.into()
        };
        icon_button(icon, label).on_press_maybe(gated(action))
    };
    let mut choices: Vec<Element<'_, Action>> = Vec::new();
    let dismissable = state.targets(rows::is_open).len();
    if state.dismissing {
        choices.push(
            ui_controls::activity_button(design::muted_color, "Dismissing…")
                .focus_stop()
                .into(),
        );
    } else if dismissable > 0 {
        choices.push(
            choice(
                Icon::ClosedPullRequest,
                "Dismiss",
                dismissable,
                format!("Dismiss {dismissable} filed for review"),
                Action::DismissSelected,
            )
            .into(),
        );
    }
    let stopped = state.selected_stopped().len();
    if stopped > 0 {
        choices.push(
            choice(
                Icon::CompletedIssue,
                MARK_DONE_LABEL,
                stopped,
                format!("Mark {stopped} that stopped as done"),
                Action::SettleSelected,
            )
            .into(),
        );
    }
    let clearable = state.clearable().count();
    if clearable > 0 {
        let (all, some) = if clearable == 1 {
            ("Delete worktree", "Delete 1 worktree".to_owned())
        } else {
            ("Delete worktrees", format!("Delete {clearable} worktrees"))
        };
        choices.push(choice(Icon::Delete, all, clearable, some, Action::DeleteSelected).into());
    }
    if !choices.is_empty() {
        toolbar = toolbar.push(
            widget::row::with_children(choices)
                .spacing(space::XXS)
                .align_y(Alignment::Center),
        );
    }
    crate::interaction::space_presses(
        toolbar
            .spacing(space::S)
            .line_spacing(space::XS)
            .line_height(design::PRIMARY_CONTROL_SIZE),
    )
}

/// All that is selected, what the filters hide last, each with a way out.
pub(super) fn selected_list(state: &State) -> Element<'_, Action> {
    let listed = state.selected_rows();
    let hidden = (state.rows.iter())
        .filter(|row| state.selection.contains(&row.card))
        .filter(|row| !listed.iter().any(|shown| shown.card == row.card))
        .map(|row| (row, true));
    let entries = listed.iter().map(|row| (*row, false)).chain(hidden);
    let entries = entries.map(|(row, hidden)| {
        let mut place = format!(
            "{} · {}",
            state.facts.project_name(&row.card.project),
            state.name_of(row)
        );
        if hidden {
            place.push_str(", hidden");
        }
        owned(
            row.card.clone(),
            widget::row::with_children(vec![
                widget::column::with_children(vec![
                    ui_controls::fade_text(row.title.as_str())
                        .width(Length::Fill)
                        .into(),
                    FadeText::caption(place)
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .width(Length::Fill)
                        .into(),
                ])
                .width(Length::Fill)
                .into(),
                icon_button(Icon::Close, "Remove")
                    .name(format!("Remove {}", row.title))
                    .on_press(Action::Unselect(row.card.clone()))
                    .into(),
            ])
            .spacing(space::S)
            .padding([space::XXS, space::S])
            .align_y(Alignment::Center),
        )
    });
    menu_list(widget::column::with_children(entries), REVIEWS_WIDTH)
}

/// The `rows` of a menu that [`scrolling_popover`] frames, as wide as a menu
/// of `width`, scrolling where the window is too short.
fn menu_list<'a>(rows: impl Into<Element<'a, Action>>, width: f32) -> Element<'a, Action> {
    widget::container(popover_scroll(
        rows,
        widget::Id::new("candidates-menu-rows"),
        f32::INFINITY,
        space::XS,
    ))
    .width(scrolling_width(width))
    .into()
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
    fn distance(&self) -> Option<String> {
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

    fn glyph(&self) -> Element<'a, Action> {
        match &self.pull_request {
            Some(known) => ui_controls::pull_request_state_glyph(
                known.holds.shown(Some(known.state)),
                design::LEADING_ICON_SIZE,
            ),
            None => sized_glyph(Icon::Branch, design::muted_color, design::LEADING_ICON_SIZE),
        }
    }

    /// Whether its worktree has commits its open pull request lacks, so that
    /// what is reviewed isn't all there is and merging leaves them out.
    fn unpushed(&self) -> bool {
        self.pull_request.is_some()
            && self.item.is_some_and(|item| {
                item.worktree.is_some()
                    && item
                        .head_comparison
                        .is_some_and(|comparison| comparison.unpushed())
            })
    }

    /// Whether those are left for the person to push: no agent there may yet do
    /// so, whether at work or once there is usage again. A draft isn't about to
    /// be merged without them.
    fn left_behind(&self) -> bool {
        self.unpushed()
            && (self.pull_request.as_ref()).is_some_and(|known| known.pull_request.ready())
            && !(self.item.into_iter().flat_map(|item| &item.sessions)).any(|session| {
                session.is_agent() && (session.at_work() || session.doing() == Doing::Limited)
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

    /// Whether GitHub is still working out if it conflicts.
    fn awaits_merge_answer(&self) -> bool {
        self.pull_request
            .as_ref()
            .is_some_and(|known| known.confirmed && known.pull_request.awaits_merge_answer())
    }

    /// All its status mark stands for: what keeps the work from landing, or
    /// may yet, how its checks went, and changes not pushed or committed.
    fn said(&self) -> Vec<String> {
        let mut said = self.blocked();
        said.extend(self.unpushed().then(|| UNPUSHED.to_owned()));
        let awaited = self
            .awaits_merge_answer()
            .then(|| "Checking for merge conflicts".to_owned());
        // In the order the mark goes by.
        match self.checks_summary() {
            Some(checks) if unsettled(checks.worst) => {
                said.push(checks.name());
                said.extend(awaited);
            }
            checks => {
                said.extend(awaited);
                said.extend(checks.map(|checks| checks.name()));
            }
        }
        said.extend(
            self.uncommitted()
                .map(|paths| ui_controls::uncommitted_label(u64::from(paths), "")),
        );
        said
    }

    /// The one mark that most needs a look, saying all there is on hover:
    /// what keeps the work from landing, checks still running, commits not
    /// pushed, changes nobody committed, that GitHub is still checking for
    /// conflicts, or that its checks passed.
    fn status(&self) -> Element<'a, Action> {
        let slot = widget::container(match self.look() {
            Some((icon, tone)) => tooltip(
                sized_glyph(icon, tone, design::COMPACT_ICON_SIZE),
                self.said().join("\n"),
            ),
            None => widget::Space::new().into(),
        });
        slot.center_x(f32::from(design::LEADING_ICON_SIZE)).into()
    }

    /// The glyph and tone of that mark. It alone has the color of what it
    /// stands for: the words beside it are quiet.
    fn look(&self) -> Option<(Icon, Toned)> {
        if !self.blocked().is_empty() {
            Some((Icon::Warning, design::destructive_color as Toned))
        } else {
            match self.checks_summary().map(|checks| checks.worst) {
                Some(worst) if unsettled(worst) => Some(ui_controls::check_state_look(worst)),
                _ if self.unpushed() => Some((
                    Icon::Push,
                    if self.left_behind() {
                        design::warning_color as Toned
                    } else {
                        design::muted_icon_color
                    },
                )),
                _ if self.uncommitted().is_some() => {
                    Some((Icon::Changes, design::muted_icon_color as Toned))
                }
                _ if self.awaits_merge_answer() => {
                    Some(ui_controls::check_state_look(CheckState::Pending))
                }
                worst => worst.map(ui_controls::check_state_look),
            }
        }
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

/// What a row says of commits its pull request lacks.
const UNPUSHED: &str = "Has commits that aren’t pushed";

/// Whether checks that come to `worst` fail or still run.
const fn unsettled(worst: CheckState) -> bool {
    matches!(worst, CheckState::Failed | CheckState::Pending)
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

/// What a row says of an agent that can't go on, when that was, and, with
/// room for `advice`, what the person can do about it.
fn halt_words(halt: &Halt, advice: bool, calendar: &Calendar) -> String {
    match halt {
        Halt::OutOfUsage { words, .. } => words.clone(),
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
            if advice {
                format!("{words}{when}. Open its chat to carry on")
            } else {
                format!("{words}{when}")
            }
        }
    }
}

/// What the mark of an agent that can't go on says on hover. The words beside
/// it fade in a narrow pane, so it says those too.
fn halt_tip<'a>(halt: &'a Halt, calendar: &Calendar) -> RichTip<'a> {
    let tip = RichTip::new("Open its chat")
        .shortcut(CHAT_KEY)
        .note(halt_words(halt, false, calendar));
    match halt {
        Halt::Stopped(crate::chat::unfinished::Fact {
            detail: Some(detail),
            ..
        }) => tip.note(detail.as_str()),
        _ => tip,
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

/// What a row's second line says: which work it is, where its title doesn't
/// tell, then the latest thing that matters about it, in that thing's tone.
struct Words<'a> {
    lead: String,
    text: Cow<'a, str>,
    class: TextClass,
    /// What most stands in the work's way, beside what it is about or what
    /// took the place of that.
    also: Also<'a>,
    /// Whether what it is about is left out where little room is left for it.
    yields: bool,
}

type Also<'a> = Option<(Cow<'a, str>, TextClass)>;

/// A choice of a row's own menu.
#[derive(Debug)]
struct Choice {
    label: String,
    icon: widget::icon::Handle,
    command: RowCommand,
}

impl Choice {
    fn new(label: impl Into<String>, icon: Icon, command: RowCommand) -> Self {
        Self {
            label: label.into(),
            icon: icon.handle(),
            command,
        }
    }
}

/// The entries that lead from `card`'s row to `places`.
fn choices(card: &CardRef, places: &[Choice]) -> Vec<menu::Tree<Action>> {
    let places = places.iter().map(|place| {
        let leads = OnRow(card, &place.command);
        menu::Item::Button(place.label.clone(), Some(place.icon.clone()), leads)
    });
    menu::items(&HashMap::new(), places.collect())
}

/// What stands between two groups of a row's menu.
fn choices_divider() -> menu::Tree<Action> {
    menu::Tree::from(Element::from(widget::divider::horizontal::light()))
}

/// A choice of a row's menu, as the native menu takes one.
#[derive(Clone, Copy, PartialEq, Eq)]
struct OnRow<'a>(&'a CardRef, &'a RowCommand);

impl menu::Action for OnRow<'_> {
    type Message = Action;

    fn message(&self) -> Action {
        Action::OnRow(self.0.clone(), self.1.clone())
    }
}

/// How a run of text is drawn, read from the drawing theme.
type TextClass = fn(&Theme) -> iced::widget::text::Style;

impl<'a> Words<'a> {
    /// All of it, on as many lines as it takes.
    fn paragraph(self) -> Element<'a, Action> {
        let mut parts = Vec::with_capacity(3);
        if !self.lead.is_empty() {
            parts.push((self.lead.into(), None));
        }
        parts.push((self.text, Some(self.class)));
        parts.extend(self.also.map(|(also, class)| (also, Some(class))));
        let lines = parts.into_iter().map(|(text, class): (Cow<'a, str>, _)| {
            design::caption(text)
                .class(class.map_or(cosmic::theme::Text::Default, cosmic::theme::Text::Custom))
                .size(design::text_description())
                .line_height(iced::widget::text::LineHeight::Absolute(
                    design::line_caption().into(),
                ))
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .width(Length::Fill)
                .into()
        });
        widget::column::with_children(lines.collect::<Vec<_>>())
            .width(Length::Fill)
            .into()
    }

    /// The line, which fades where it runs out of room. What the person can
    /// clear stays in view beside an agent that stopped.
    fn line(self) -> Element<'a, Action> {
        let sized = |line: FadeText<'a>| {
            line.size(design::text_description()).line_height(
                iced::widget::text::LineHeight::Absolute(design::line_caption().into()),
            )
        };
        let class = cosmic::theme::Text::Custom(self.class);
        let line = match (self.lead.as_str(), self.text) {
            ("", text) => FadeText::caption(text).class(class),
            (lead, text) if text.is_empty() => FadeText::caption(lead.to_owned()),
            (lead, text) => {
                let mut line = format!("{lead} · ");
                let start = line.len();
                line.push_str(&text);
                let said = start..line.len();
                FadeText::caption(line).tint(said, class)
            }
        };
        let Some((also, class)) = self.also else {
            return sized(line).width(Length::Fill).into();
        };
        let dot = "· ";
        let also = format!("{dot}{also}");
        let said = dot.len()..also.len();
        let also = FadeText::caption(also).tint(said, cosmic::theme::Text::Custom(class));
        let (line, also) = (sized(line), sized(also));
        widget::container(if self.yields {
            trailing_yielding(line, also, space::XS, LEAST_SUMMARY_WIDTH)
        } else {
            trailing_keeping(line, also, space::XS, LEAST_HALT_WIDTH)
        })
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Every line of the list holds its text at the largest interface size,
    /// and a row is as tall as it was at the default.
    #[test]
    fn the_largest_interface_size_fits_the_lists_lines() {
        let default = design::TypographyConfig::DEFAULT;
        assert_eq!(row_height(default), 48.0);
        let largest = design::TypographyConfig {
            interface_size: *crate::settings::INTERFACE_FONT_SIZE_RANGE.end(),
            ..default
        };
        let lines = largest.line_body() + space::XXS + largest.line_caption();
        assert!(ROW_TOP + lines < row_height(largest));
        assert!(largest.line_body() <= FOLD_HEIGHT);
        assert!(largest.line_body() <= HEADING_HEIGHT);
    }

    /// What blocks the work is whole where the stop beside it is cut.
    #[test]
    fn what_blocks_the_work_keeps_its_room_beside_a_stop() {
        use iced::advanced::{layout, widget::Tree};
        let renderer = ui_controls::accessibility_probe::headless_renderer();
        let blocks_at = |width: f32| {
            let mut line = Words {
                lead: "fix/labels".into(),
                text: "Out of usage until tomorrow 17:00".into(),
                class: design::muted_text,
                also: Some(("Has merge conflicts".into(), design::destructive_text)),
                yields: false,
            }
            .line();
            let mut tree = Tree::new(line.as_widget());
            let node = line.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 20.0)),
            );
            node.children()[0].children()[1].bounds()
        };
        let (wide, narrow) = (blocks_at(900.0), blocks_at(220.0));
        assert!(wide.width > 0.0);
        assert_eq!(narrow.width, wide.width);
        assert!(narrow.x + narrow.width <= 220.0, "{narrow:?}");
    }

    /// The daemon's own words, when it was, and what to do about it.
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
                true,
                &calendar,
            )
        };
        assert_eq!(
            stopped("cut off", Some(NOW - 5 * 60_000)),
            "Cut off 5 min ago. Open its chat to carry on"
        );
        assert_eq!(
            stopped("crashed", None),
            "Crashed. Open its chat to carry on"
        );
        let limited = Halt::OutOfUsage {
            words: "Out of usage until 17:00".into(),
            goes_on: false,
        };
        assert_eq!(
            halt_words(&limited, true, &calendar),
            "Out of usage until 17:00"
        );
    }

    /// A narrow pane fades what the row says of the stop, so the mark says it.
    #[test]
    fn a_stopped_agents_mark_says_what_the_row_may_not_have_room_for() {
        const NOW: u64 = 1_800_000_000_000;
        let calendar = Calendar::at_unix_ms(NOW);
        let cut_off = Halt::Stopped(crate::chat::unfinished::Fact {
            kind: "cut off".into(),
            words: "cut off".into(),
            unfinished: true,
            at_ms: Some(NOW - 5 * 60_000),
            detail: Some("The computer restarted".into()),
            restarted_at_ms: None,
            pull_request: None,
        });
        let tip = halt_tip(&cut_off, &calendar);
        assert_eq!(tip.title(), "Open its chat");
        assert_eq!(
            tip.notes().collect::<Vec<_>>(),
            ["Cut off 5 min ago", "The computer restarted"]
        );
        let limited = Halt::OutOfUsage {
            words: "Out of usage until 17:00".into(),
            goes_on: true,
        };
        let tip = halt_tip(&limited, &calendar);
        assert_eq!(
            tip.notes().collect::<Vec<_>>(),
            ["Out of usage until 17:00"]
        );
    }
}

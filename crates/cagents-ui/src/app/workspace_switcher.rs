//! The workspace switcher: recently used workspaces, held open with the
//! modifier of Alt+Tab, and a live look at the highlighted one.
//!
//! The shortcut holds it at once, and its panel comes up [`SHOW_DELAY`]
//! later, or on a second press: a tap back to the last workspace shows
//! nothing. Stepping through it changes nothing but the switcher. The window behind it switches workspace once,
//! when the modifier is released or Enter is pressed, so a step costs a
//! redraw of the list rather than a rebuilt workspace. Only the rows in and
//! near view are built, so a long history costs no more to draw than a short
//! one. The highlighted workspace's focused pane is named at once and shown
//! as it is, from its own conversation or terminal, once the selection rests
//! on it, in room the preview keeps whatever it shows.

use super::*;
use crate::{
    interaction::{Ends, ListStep},
    sidebar::{
        AttentionSummary,
        navigation::{Activation, Current},
    },
};
use cosmic::Theme;

/// How long the hold goes on before the panel shows, as in GNOME's switcher.
/// The keys steer it meanwhile, and nothing about the window changes.
pub(super) const SHOW_DELAY: Duration = Duration::from_millis(150);
/// How long the selection rests on a workspace before its pane is brought up
/// for the preview, so stepping quickly past rows, or tapping the shortcut
/// to go back to the last workspace, brings none of them up.
const PREVIEW_DWELL: Duration = Duration::from_millis(90);
pub(super) const SCROLL_ID: &str = "workspace-switcher.rows";
/// The button of `destination`'s row, the same node in every snapshot: the
/// list names the selected one to a screen reader. The rows name distinct
/// workspaces, so no two share one.
fn row_id(destination: WorkspaceDestination) -> widget::Id {
    crate::ui_controls::listbox::option_id(format!("workspace-switcher.row.{destination:?}"))
}

/// Rows have one height so the list can be scrolled to a row by its index.
const ROW_HEIGHT: f32 = 52.0;
const ROW_GAP: f32 = space::XXS;
const LIST_PADDING: f32 = space::XS;
const LIST_WIDTH: f32 = 340.0;
/// Narrower than this beside the list, the preview would show too little to
/// be worth the room it takes from the list's names.
const DETAIL_MIN_WIDTH: f32 = 300.0;
const PANEL_MAX_WIDTH: f32 = 880.0;
const PANEL_MAX_HEIGHT: f32 = 720.0;
const PANEL_MIN_HEIGHT: f32 = 3.0 * ROW_HEIGHT + FOOTER_HEIGHT + 2.0 * LIST_PADDING;
pub(super) const FOOTER_HEIGHT: f32 = 40.0;
/// The scrim left showing above and below the panel.
const WINDOW_MARGIN: f32 = 2.0 * design::HEADER_HEIGHT;
const TERMINAL_PREVIEW_FONT: f32 = 11.0;
const DIGITS: usize = 9;
/// The column a row's number key sits in.
const ROW_NUMBER_WIDTH: f32 = 20.0;

/// One destination in the workspace switcher, in the order it is listed.
/// What it says is read once, when the hold begins, so a row keeps its name
/// while the list is open; its status is read live.
#[derive(Debug)]
pub(super) struct Row {
    pub(super) destination: WorkspaceDestination,
    pub(super) action: SidebarAction,
    pub(super) project: Option<ProjectId>,
    pub(super) name: String,
    /// Where the workspace is: its project, and a channel's branch.
    pub(super) place: String,
}

impl Row {
    /// Which end of the name gives way: a repository outside any project is
    /// named by its path, which is told apart by its end.
    fn name_edge(&self) -> crate::ui_controls::FadeEdge {
        if self.project.is_none() {
            self.place_edge()
        } else {
            crate::ui_controls::FadeEdge::End
        }
    }

    /// Which end of the place gives way: a repository's place is its path.
    fn place_edge(&self) -> crate::ui_controls::FadeEdge {
        if matches!(self.destination, WorkspaceDestination::Folder(_)) {
            crate::ui_controls::FadeEdge::Start
        } else {
            crate::ui_controls::FadeEdge::End
        }
    }
}

/// Whether the pointer has moved over the switcher's surface during the hold.
///
/// There the pointer chooses a row only once it has moved. The switcher can
/// come up under a pointer at rest, and its surface, opening there, is told
/// where the pointer is as if it had moved: taken as a choice, that would
/// replace the workspace the keys selected.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) enum Pointer {
    /// Not yet found over the switcher.
    #[default]
    Unseen,
    /// Found at this point, and not seen anywhere else since.
    Rests(iced::Point),
    /// Seen to move: the row it is over is chosen, and each it enters.
    Moved,
}

/// The pane of the highlighted workspace its preview shows, read when the
/// selection moves.
#[derive(Debug, Default)]
pub(super) struct Panes {
    destination: Option<WorkspaceDestination>,
    focused: Option<CardId>,
    /// The channel `focused` belongs to, when the workspace shows a pane
    /// that works in it from a channel rather than one of its own.
    channel: Option<crate::model::ChannelId>,
}

/// The switcher's size, from the window it is drawn in.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Geometry {
    width: f32,
    height: f32,
    list_height: f32,
    detail: bool,
}

impl Geometry {
    fn new(window: iced::Size, rows: usize) -> Self {
        let width = (window.width - 2.0 * space::XL).clamp(0.0, PANEL_MAX_WIDTH);
        let detail = width >= LIST_WIDTH + DETAIL_MIN_WIDTH;
        let available = (window.height - 2.0 * WINDOW_MARGIN)
            .clamp(PANEL_MIN_HEIGHT, PANEL_MAX_HEIGHT)
            .min((window.height - 2.0 * space::S).max(0.0));
        // Without a preview beside it, the list is only as tall as its rows.
        let height = if detail {
            available
        } else {
            (ROWS.content(rows) + FOOTER_HEIGHT).min(available)
        };
        Self {
            width,
            height,
            list_height: (height - FOOTER_HEIGHT - 2.0 * LIST_PADDING).max(ROW_HEIGHT),
            detail,
        }
    }
}

/// The list's rows, which have one height so the list can be scrolled to a
/// row by its index and builds only the rows in and near view.
const ROWS: crate::interaction::UniformRows = crate::interaction::UniformRows {
    height: ROW_HEIGHT,
    gap: ROW_GAP,
    padding: LIST_PADDING,
    rail_in_padding: false,
};

/// `over` painted on `under`, for a fade that must end in the exact colour
/// behind it.
fn composite(under: iced::Color, over: iced::Color) -> iced::Color {
    let alpha = over.a;
    iced::Color {
        r: under.r * (1.0 - alpha) + over.r * alpha,
        g: under.g * (1.0 - alpha) + over.g * alpha,
        b: under.b * (1.0 - alpha) + over.b * alpha,
        a: under.a.max(alpha),
    }
}

/// The panel's background, which the scrolled list and the footer fade into.
pub(super) fn panel_color(theme: &Theme) -> iced::Color {
    design::floating_fill(theme)
}

/// A row's background: the panel's, under the selected row's fill
/// (see [`sidebar::navigation_row_style`]).
fn row_color(theme: &Theme, selected: bool) -> iced::Color {
    let base = panel_color(theme);
    if selected {
        composite(base, design::chosen_fill(theme))
    } else {
        base
    }
}

/// A hairline between the panel's parts.
pub(super) fn rule<'a>(width: Length, height: Length) -> Element<'a, Message> {
    widget::container(iced::widget::Space::new())
        .width(width)
        .height(height)
        .class(cosmic::theme::Container::custom(|theme| {
            widget::container::Style {
                background: Some(iced::Background::Color(design::component_rule(theme))),
                ..Default::default()
            }
        }))
        .into()
}

/// A panel's footer, [`FOOTER_HEIGHT`] tall under a hairline: its key hints,
/// fading where they run out of room, and any `trailing` control, such as a
/// button, at its end. The resume picker's panel shares it.
pub(super) fn panel_footer<'a>(
    hints: Element<'a, Message>,
    trailing: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    let mut row = vec![
        widget::container(crate::interaction::fade_overflow(hints, panel_color))
            .width(Length::Fill)
            .into(),
    ];
    row.extend(trailing);
    widget::column::with_children(vec![
        rule(Length::Fill, Length::Fixed(design::BORDER_WIDTH)),
        widget::container(
            widget::row::with_children(row)
                .spacing(space::M)
                .align_y(Alignment::Center),
        )
        .padding([0.0, space::M])
        .height(FOOTER_HEIGHT - design::BORDER_WIDTH)
        .width(Length::Fill)
        .align_y(Alignment::Center)
        .into(),
    ])
    .into()
}

/// A key as the footer and the rows draw it: its name in a hairline box, on
/// a row whose background is `selected`'s.
fn key_outline<'a>(
    key: impl Into<Element<'a, Message>>,
    selected: bool,
) -> widget::Container<'a, Message, Theme> {
    widget::container(key)
        .padding([0.0, space::XS + 1.0])
        .class(cosmic::theme::Container::custom(move |theme| {
            widget::container::Style {
                border: iced::Border {
                    color: design::component_rule_on(theme, row_color(theme, selected)),
                    width: design::BORDER_WIDTH,
                    radius: design::RADIUS_XS.into(),
                },
                ..Default::default()
            }
        }))
}

/// The number key that opens row `index`, for the first [`DIGITS`] rows.
/// Later rows keep the room it takes, so every name starts at one edge.
fn row_number<'a>(index: usize, selected: bool) -> Element<'a, Message> {
    let key: Element<'a, Message> = if index < DIGITS {
        key_outline(design::caption((index + 1).to_string()), selected)
            .center_x(Length::Fill)
            .into()
    } else {
        iced::widget::Space::new().into()
    };
    widget::container(key).width(ROW_NUMBER_WIDTH).into()
}

impl Cagents {
    /// Preview workspaces in a frozen MRU order, committing on modifier release.
    pub(super) fn cycle_workspace(
        &mut self,
        direction: crate::workspace::FocusDirection,
        modifiers: keyboard::Modifiers,
    ) -> Task<Message> {
        if self.workspace_inputs_blocked() {
            return Task::none();
        }
        if self.focused_repository_is_saving() {
            self.report_command_awaits_save();
            return Task::none();
        }
        let Some(action) = self.next_workspace(direction) else {
            return Task::none();
        };
        if let SidebarAction::ActivateRow(activation) = &action
            && self
                .current_sidebar_activation(activation)
                .and_then(Self::sidebar_checkout_directory)
                .is_some_and(|directory| self.refuse_in_deleting_worktree(&directory))
        {
            self.cancel_workspace_preview();
            return Task::none();
        }
        let first = self.chrome_ui.workspace_preview.replace(action).is_none();
        self.workspace_cycle_modifiers = modifiers
            & (keyboard::Modifiers::CTRL | keyboard::Modifiers::ALT | keyboard::Modifiers::LOGO);
        if self.workspace_cycle_modifiers.is_empty() {
            return self.commit_workspace_preview();
        }
        if first {
            let since = Instant::now();
            self.chrome_ui.workspace_preview_since = Some(since);
            return Task::batch([
                self.workspace_selection_moved(),
                cosmic::task::future(async move {
                    tokio::time::sleep(SHOW_DELAY).await;
                    Message::WorkspaceSwitcherDue(since)
                }),
            ]);
        }
        // A second press is a choice being made, which needs the list.
        self.show_workspace_switcher();
        Task::batch([
            self.workspace_selection_moved(),
            self.reveal_workspace_selection(),
        ])
    }

    /// The wait of the hold that began at `since` is over.
    pub(super) fn workspace_switcher_due(&mut self, since: Instant) -> Task<Message> {
        // A release already seen, which is decided one message later, has
        // ended the hold as far as the reader knows.
        if self.chrome_ui.workspace_preview_since != Some(since)
            || self.workspace_cycle_modifiers.is_empty()
        {
            return Task::none();
        }
        self.show_workspace_switcher_at_selection()
    }

    /// Brings the panel up, its list scrolled to the selection, when nothing
    /// else is about to scroll it there.
    fn show_workspace_switcher_at_selection(&mut self) -> Task<Message> {
        if !self.show_workspace_switcher() {
            return Task::none();
        }
        self.reveal_workspace_selection()
    }

    /// Brings up the held switcher's panel, and says whether it just did.
    /// The window draws it in full on its next frame, whether or not a
    /// surface follows: see `Cagents::switcher_in_window`.
    fn show_workspace_switcher(&mut self) -> bool {
        if !self.workspace_switcher_held() || self.workspace_switcher_shown() {
            return false;
        }
        let now = Instant::now();
        self.chrome_ui.workspace_switcher_shown = Some(now);
        crate::ui_trace::latency_to_next_frame("workspace switcher shown", now);
        true
    }

    pub(super) fn commit_workspace_preview(&mut self) -> Task<Message> {
        let action = self.close_workspace_preview();
        // Coming back round to the workspace already open is a way of
        // cancelling. Selecting it again would give a workspace without a
        // terminal or conversation its default pane.
        let task = action
            .filter(|action| {
                let destination = workspace_destination(action);
                destination != self.active_workspace_destination()
            })
            .map_or_else(Task::none, |action| self.dispatch(Message::Sidebar(action)));
        self.workspace_history
            .finish(self.active_workspace_destination());
        self.workspace_history
            .truncate_recent(WORKSPACE_HISTORY_LIMIT);
        // Where the window is and the order it was visited in are navigation,
        // saved within NAVIGATION_SAVE_DELAY as a sidebar click is. The
        // workspace opened above already armed a save that publishes views;
        // the history alone needs only the snapshot, which captures it.
        Task::batch([task, self.save_snapshot_soon()])
    }

    pub(super) fn cancel_workspace_preview(&mut self) {
        self.close_workspace_preview();
        self.workspace_history
            .finish(self.active_workspace_destination());
        self.workspace_history
            .truncate_recent(WORKSPACE_HISTORY_LIMIT);
    }

    /// Ends the hold. The pane brought up for the preview is put back by
    /// [`Self::settle_workspace_switcher_preview`] once the update is over,
    /// by which time a chosen workspace shows it, if it is on screen there.
    fn close_workspace_preview(&mut self) -> Option<SidebarAction> {
        self.workspace_cycle_modifiers = keyboard::Modifiers::empty();
        let state = &mut self.chrome_ui;
        state.workspace_preview_since = None;
        state.workspace_switcher_shown = None;
        state.workspace_switcher_scroll.reset();
        state.workspace_switcher_rows.clear();
        state.workspace_switcher_panes = Panes::default();
        state.workspace_switcher_rested = None;
        state.workspace_switcher_moved = None;
        state.workspace_switcher_pointer = Pointer::Unseen;
        state.workspace_switcher_hovered = None;
        state.workspace_preview.take()
    }

    /// Keys while the switcher is held, shown or not. It owns the keyboard: a key that
    /// steers or dismisses it must not also reach the pane beneath, where
    /// Escape interrupts an agent and the arrows move through a review.
    pub(super) fn workspace_switcher_key(&mut self, event: &keyboard::Event) -> Task<Message> {
        use keyboard::key::Named;
        let keyboard::Event::KeyPressed {
            key,
            modifiers,
            physical_key,
            ..
        } = event
        else {
            return Task::none();
        };
        if let Some(index) = digit(key, physical_key) {
            // A number opens the row it labels, as a click would.
            return self.open_workspace_row(index);
        }
        match key {
            // Held to step backwards, so the reader is choosing.
            keyboard::Key::Named(Named::Shift) => self.show_workspace_switcher_at_selection(),
            keyboard::Key::Named(Named::Escape) => {
                self.cancel_workspace_preview();
                Task::none()
            }
            keyboard::Key::Named(Named::Enter) => {
                if self.input_focus.held_key.admits(
                    event,
                    held_key::Surface::WorkspaceSwitcher(self.chrome_ui.workspace_preview_since),
                ) {
                    self.commit_workspace_preview()
                } else {
                    Task::none()
                }
            }
            keyboard::Key::Named(Named::Tab) => self.cycle_workspace(
                if modifiers.shift() {
                    crate::workspace::FocusDirection::Left
                } else {
                    crate::workspace::FocusDirection::Right
                },
                self.workspace_cycle_modifiers,
            ),
            keyboard::Key::Named(Named::ArrowDown | Named::ArrowRight) => self.cycle_workspace(
                crate::workspace::FocusDirection::Right,
                self.workspace_cycle_modifiers,
            ),
            keyboard::Key::Named(Named::ArrowUp | Named::ArrowLeft) => self.cycle_workspace(
                crate::workspace::FocusDirection::Left,
                self.workspace_cycle_modifiers,
            ),
            _ => {
                // Ctrl+Alt+Page Down cycles workspaces, and goes on doing so
                // while its modifiers hold the switcher open.
                if let Some(workspace_widget::GlobalShortcut::CycleWorkspace(direction)) =
                    workspace_widget::global_shortcut(
                        event,
                        &self.settings.keyboard_shortcuts,
                        self.focused_pane(),
                    )
                {
                    return self.cycle_workspace(direction, *modifiers);
                }
                let keyboard::Key::Named(key) = key else {
                    return Task::none();
                };
                ListStep::named(*key)
                    .and_then(|step| {
                        ROWS.step(
                            step,
                            self.workspace_history.cycle_index(),
                            self.chrome_ui.workspace_switcher_rows.len(),
                            self.workspace_switcher_geometry().list_height + 2.0 * LIST_PADDING,
                            Ends::Wrap,
                        )
                    })
                    .map_or_else(Task::none, |index| self.select_workspace_preview(index))
            }
        }
    }

    /// A row for each workspace the switcher can name, in the sidebar's
    /// order. Only these take part in the hold, so the rows and the frozen
    /// order index the same destinations.
    fn build_workspace_switcher_rows(&self) -> Vec<Row> {
        let mut seen = HashSet::new();
        let mut rows = self.bot_switcher_rows();
        rows.extend(
            sidebar::workspace_rows(&self.sidebar_model, &self.sidebar_state)
                .into_iter()
                .filter_map(|current| {
                    let action = SidebarAction::ActivateRow(
                        self.page_activation(current)
                            .unwrap_or_else(|| Activation::open(current)),
                    );
                    let destination = workspace_destination(&action)?;
                    if !seen.insert(destination) {
                        return None;
                    }
                    let (name, place) = match current {
                        Current::Project(project) => (
                            project.name.clone(),
                            display_path(project.folder()).into_owned(),
                        ),
                        Current::Worktree(project, worktree) => {
                            (worktree.label().to_owned(), project.name.clone())
                        }
                        Current::Channel(project, channel) => (
                            channel.title.clone(),
                            self.channel_branch(channel.id).map_or_else(
                                || project.name.clone(),
                                |branch| format!("{} · {branch}", project.name),
                            ),
                        ),
                        Current::Card(..) => return None,
                    };
                    Some(Row {
                        destination,
                        action,
                        project: current.project().map(|project| project.id),
                        name,
                        place,
                    })
                }),
        );
        rows
    }

    /// What goes to each place the switcher would list.
    pub(super) fn workspace_actions(&self) -> HashMap<WorkspaceDestination, SidebarAction> {
        self.build_workspace_switcher_rows()
            .into_iter()
            .map(|row| (row.destination, row.action))
            .collect()
    }

    /// How to go to `current` where that leads to its project's page: to a
    /// folder, or to a repository's main checkout that shows it.
    fn page_activation(&self, current: Current<'_>) -> Option<Activation> {
        let folder = match current {
            Current::Project(project) => project.folder(),
            Current::Worktree(project, worktree)
                if worktree.path == project.folder() && self.leads_to_project_page(project.id) =>
            {
                &worktree.path
            }
            _ => return None,
        };
        (!self.legacy_strip_holds_panes(folder))
            .then(|| Activation::heading_at(current))
            .flatten()
    }

    /// What goes to the workspace the window was at before `here`, or else to
    /// the first in the sidebar that is no bot's.
    pub(super) fn workspace_before(
        &self,
        here: Option<WorkspaceDestination>,
    ) -> Option<SidebarAction> {
        let mut rows = self.build_workspace_switcher_rows();
        rows.retain(|row| Some(row.destination) != here);
        let recent = self.workspace_history.recent().iter();
        let before = recent
            .filter_map(|visited| rows.iter().find(|row| row.destination == *visited))
            .next()
            .or_else(|| {
                rows.iter()
                    .find(|row| self.destination_bot(row.destination).is_none())
            })?;
        Some(before.action.clone())
    }

    /// A row for each bot kept in the sidebar or gone to since the window
    /// opened. The rest are a list of their own.
    fn bot_switcher_rows(&self) -> Vec<Row> {
        let visited: HashSet<_> = self
            .workspace_history
            .recent()
            .iter()
            .copied()
            .chain(self.active_workspace_destination())
            .collect();
        self.sidebar_model
            .bots
            .iter()
            .filter_map(|bot| {
                let channel = self.bot_channel(bot.id);
                let (destination, action) = match channel {
                    Some(channel_id) => (
                        WorkspaceDestination::Channel(channel_id),
                        SidebarAction::OpenChannel { channel_id },
                    ),
                    None => (
                        WorkspaceDestination::Bot(bot.id),
                        SidebarAction::OpenBot(bot.id),
                    ),
                };
                (bot.pinned || bot.project.is_some() || visited.contains(&destination)).then(|| {
                    let project = channel
                        .and_then(|id| self.durable.channels.iter().find(|row| row.id == id))
                        .and_then(|channel| self.sidebar_model.project(channel.project_id));
                    Row {
                        destination,
                        action,
                        project: project.map(|project| project.id),
                        name: bot.name.clone(),
                        place: project.map_or_else(
                            || "Bot".to_owned(),
                            |project| format!("Bot · {}", project.name),
                        ),
                    }
                })
            })
            .collect()
    }

    /// The bot whose place `destination` is.
    fn destination_bot(&self, destination: WorkspaceDestination) -> Option<&sidebar::SidebarBot> {
        let id = match destination {
            WorkspaceDestination::Bot(id) => id,
            WorkspaceDestination::Channel(channel) => self.channel_bot(channel)?,
            _ => return None,
        };
        self.sidebar_model.bots.iter().find(|bot| bot.id == id)
    }

    /// The branch a channel works on: its pinned checkout first, else the
    /// worktree its focused pane runs in.
    fn channel_branch(&self, channel: crate::model::ChannelId) -> Option<&str> {
        let channel = self
            .durable
            .channels
            .iter()
            .find(|candidate| candidate.id == channel)?;
        let directory = channel.checkout.as_deref().or_else(|| {
            let card = channel.focused.or_else(|| channel.cards.first().copied())?;
            worktree_ui::card_directory(self.card_state(card)?)
        })?;
        self.listed_worktree_holding(directory)
            .map(|(_, worktree)| worktree.label())
    }

    /// Scrolls the switcher's list just far enough to show the selected row.
    pub(super) fn reveal_workspace_selection(&mut self) -> Task<Message> {
        let selected = self.workspace_switcher_selection();
        let Some(index) = self.workspace_history.cycle_index() else {
            return Task::none();
        };
        if self
            .chrome_ui
            .workspace_switcher_rows
            .get(index)
            .map(|row| row.destination)
            != selected
        {
            return Task::none();
        }
        // The selected row stays clear of a fading edge, unless it is the
        // first or last row, where nothing is hidden and nothing fades.
        let reveal = crate::interaction::OVERFLOW_FADE;
        let top = ROWS.top(index);
        let bottom = top + ROW_HEIGHT + reveal;
        let list = self.workspace_switcher_geometry().list_height + 2.0 * LIST_PADDING;
        let content = ROWS.content(self.chrome_ui.workspace_switcher_rows.len());
        let scroll = &mut self.chrome_ui.workspace_switcher_scroll;
        let to = scroll
            .current()
            .max(bottom - list)
            .min(top - reveal)
            .min(content - list)
            .max(0.0);
        scroll.scroll_to(to);
        iced::widget::operation::scroll_to(
            widget::Id::new(SCROLL_ID),
            iced::widget::operation::AbsoluteOffset { x: 0.0, y: to },
        )
    }

    fn workspace_switcher_geometry(&self) -> Geometry {
        Geometry::new(
            self.window_geometry.size(),
            self.chrome_ui.workspace_switcher_rows.len(),
        )
    }

    /// Whether row `index` lies wholly inside the list's scrolled view.
    #[cfg(test)]
    pub(super) fn workspace_switcher_shows_row(&self, index: usize) -> bool {
        let top = ROWS.top(index);
        let scroll = self.chrome_ui.workspace_switcher_scroll.current();
        let view = self.workspace_switcher_geometry().list_height + 2.0 * LIST_PADDING;
        top >= scroll && top + ROW_HEIGHT <= scroll + view
    }

    /// Whether row `index` lies clear of the fade at each edge of the list's
    /// scrolled view, which is as deep as the content hidden past that edge.
    #[cfg(test)]
    pub(super) fn workspace_switcher_row_clear_of_fades(&self, index: usize) -> bool {
        let fade = |hidden: f32| hidden.clamp(0.0, crate::interaction::OVERFLOW_FADE);
        let top = ROWS.top(index);
        let scroll = self.chrome_ui.workspace_switcher_scroll.current();
        let view = self.workspace_switcher_geometry().list_height + 2.0 * LIST_PADDING;
        let content = ROWS.content(self.chrome_ui.workspace_switcher_rows.len());
        top - scroll >= fade(scroll)
            && scroll + view - (top + ROW_HEIGHT) >= fade(content - scroll - view)
    }

    /// Whether the switcher is held: the keys are its own, and releasing the
    /// shortcut's modifier opens its selection.
    pub(super) fn workspace_switcher_held(&self) -> bool {
        self.chrome_ui.workspace_preview_since.is_some()
            && self.workspace_switcher_selection().is_some()
    }

    /// Whether the held switcher's panel is up, over the window or on a
    /// surface of its own, and so covers what is beneath and takes the
    /// pointer.
    pub(super) fn workspace_switcher_shown(&self) -> bool {
        self.chrome_ui.workspace_switcher_shown.is_some() && self.workspace_switcher_held()
    }

    /// What the window holds in the switcher's place until its panel shows:
    /// it draws nothing and takes no press or focus, and keeps the keys from
    /// the pane that has it.
    pub(super) fn unshown_workspace_switcher(&self) -> Option<Element<'_, Message>> {
        (self.workspace_switcher_held() && !self.workspace_switcher_shown()).then(|| {
            crate::interaction::keyboard_modal(
                iced::widget::Space::new()
                    .width(Length::Fill)
                    .height(Length::Fill),
            )
        })
    }

    /// Scrolls the list back to the selection, as a surface of its own
    /// opening shows it from its top. Its first frame may already have
    /// reported that top as the list's scroll, so this keeps the selected
    /// row in view rather than trusting the offset alone.
    #[cfg(target_os = "linux")]
    pub(super) fn restore_workspace_switcher_scroll(&mut self) -> Task<Message> {
        if !self.workspace_switcher_shown() {
            return Task::none();
        }
        self.reveal_workspace_selection()
    }

    pub(super) fn workspace_switcher_selection(&self) -> Option<WorkspaceDestination> {
        self.chrome_ui
            .workspace_preview
            .as_ref()
            .and_then(workspace_destination)
    }

    /// Record only actual navigation at the workspace's save boundary.
    /// Frames and preview steps never scan the project model or become visits.
    pub(super) fn capture_workspace_history(&mut self) {
        if self.chrome_ui.workspace_preview.is_none() {
            self.workspace_history
                .observe(self.active_workspace_destination());
        }
        self.workspace_history
            .truncate_recent(WORKSPACE_HISTORY_LIMIT);
        // A released version can't read a bot among them. The window itself
        // remembers it until it closes.
        let history: Vec<_> = self
            .workspace_history
            .recent()
            .iter()
            .copied()
            .filter(|visited| !matches!(visited, WorkspaceDestination::Bot(_)))
            .collect();
        if self.durable.workspace_history != history {
            Arc::make_mut(&mut self.durable).workspace_history = history;
        }
    }

    pub(super) fn select_workspace_preview(&mut self, index: usize) -> Task<Message> {
        // Home, End or a page step: a choice being made.
        self.show_workspace_switcher();
        if !self.select_workspace_row(index) {
            return Task::none();
        }
        Task::batch([
            self.workspace_selection_moved(),
            self.reveal_workspace_selection(),
        ])
    }

    /// The pointer is at `at` over the switcher, before it has been seen to
    /// move: the first place it is found is where it rests, and anywhere
    /// else after shows it moving, which chooses the row it is over.
    pub(super) fn workspace_switcher_pointed(&mut self, at: iced::Point) -> Task<Message> {
        let pointer = &mut self.chrome_ui.workspace_switcher_pointer;
        match *pointer {
            Pointer::Unseen => {
                *pointer = Pointer::Rests(at);
                Task::none()
            }
            Pointer::Rests(rests) if rests == at => Task::none(),
            Pointer::Rests(_) | Pointer::Moved => {
                *pointer = Pointer::Moved;
                self.chrome_ui
                    .workspace_switcher_hovered
                    .map_or_else(Task::none, |index| self.select_workspace_preview(index))
            }
        }
    }

    /// Whether the pointer has yet to be seen moving over the switcher's
    /// surface. Drawn in the window, the switcher hears of the pointer only
    /// when it moves, so a first report there is movement already.
    fn workspace_switcher_pointer_unmoved(&self) -> bool {
        #[cfg(target_os = "linux")]
        let on_surface = self.modal_is_surface();
        #[cfg(not(target_os = "linux"))]
        let on_surface = false;
        on_surface && self.chrome_ui.workspace_switcher_pointer != Pointer::Moved
    }

    /// The pointer entered row `index`, which it chooses once it has moved.
    pub(super) fn workspace_switcher_row_entered(&mut self, index: usize) -> Task<Message> {
        self.chrome_ui.workspace_switcher_hovered = Some(index);
        if !self.workspace_switcher_pointer_unmoved() {
            self.select_workspace_preview(index)
        } else {
            Task::none()
        }
    }

    /// The pointer left row `index`.
    pub(super) fn workspace_switcher_row_left(&mut self, index: usize) {
        if self.chrome_ui.workspace_switcher_hovered == Some(index) {
            self.chrome_ui.workspace_switcher_hovered = None;
        }
    }

    /// Opens row `index` of the hold, as a click or its number does. Nothing
    /// is opened if the row cannot be selected, and the list shows instead.
    pub(super) fn open_workspace_row(&mut self, index: usize) -> Task<Message> {
        if !self.select_workspace_row(index) {
            return self.show_workspace_switcher_at_selection();
        }
        self.commit_workspace_preview()
    }

    fn select_workspace_row(&mut self, index: usize) -> bool {
        let Some(row) = self.chrome_ui.workspace_switcher_rows.get(index) else {
            return false;
        };
        let action = row.action.clone();
        let destination = row.destination;
        if self.workspace_history.select_index(index) != Some(destination) {
            return false;
        }
        self.chrome_ui.workspace_preview = Some(action);
        true
    }

    pub(super) fn next_workspace(
        &mut self,
        direction: crate::workspace::FocusDirection,
    ) -> Option<SidebarAction> {
        let backwards = direction == crate::workspace::FocusDirection::Left;
        if self.workspace_history.cycle_order().is_some() {
            self.workspace_history.advance(backwards)?;
        } else {
            let rows = self.build_workspace_switcher_rows();
            let available: Vec<_> = rows.iter().map(|row| row.destination).collect();
            let live: HashSet<_> = available.iter().copied().collect();
            self.workspace_history.retain(|id| live.contains(&id));
            self.workspace_history.step(
                &available,
                self.active_workspace_destination(),
                backwards,
            )?;
            // The order holds each available destination once: recently
            // used first, then the rest in the sidebar's order.
            let mut rows: HashMap<_, _> =
                rows.into_iter().map(|row| (row.destination, row)).collect();
            self.chrome_ui.workspace_switcher_rows = self
                .workspace_history
                .cycle_order()?
                .iter()
                .filter_map(|destination| rows.remove(destination))
                .collect();
        }
        self.chrome_ui
            .workspace_switcher_rows
            .get(self.workspace_history.cycle_index()?)
            .map(|row| row.action.clone())
    }

    /// The selection moved while the switcher is held: read the panes of the
    /// workspace now highlighted, and bring its focused pane up for the
    /// preview once the selection has rested there for [`PREVIEW_DWELL`].
    ///
    /// One timer covers a run of steps, so stepping quickly wakes the window
    /// no more often than the dwell.
    fn workspace_selection_moved(&mut self) -> Task<Message> {
        let Some(destination) = self.workspace_switcher_selection() else {
            return Task::none();
        };
        if self.chrome_ui.workspace_switcher_panes.destination != Some(destination) {
            self.chrome_ui.workspace_switcher_panes = self.workspace_panes(destination);
        }
        if self.chrome_ui.workspace_switcher_rested == Some(destination) {
            return Task::none();
        }
        self.chrome_ui.workspace_switcher_rested = None;
        if self
            .chrome_ui
            .workspace_switcher_moved
            .replace(Instant::now())
            .is_some()
        {
            return Task::none();
        }
        self.workspace_switcher_rest_timer(PREVIEW_DWELL)
    }

    fn workspace_switcher_rest_timer(&self, delay: Duration) -> Task<Message> {
        let since = self.chrome_ui.workspace_preview_since;
        cosmic::task::future(async move {
            tokio::time::sleep(delay).await;
            Message::WorkspaceSwitcherRested(since)
        })
    }

    pub(super) fn workspace_switcher_rested(&mut self, since: Option<Instant>) -> Task<Message> {
        if since.is_none() || self.chrome_ui.workspace_preview_since != since {
            return Task::none();
        }
        let Some(moved) = self.chrome_ui.workspace_switcher_moved else {
            return Task::none();
        };
        let elapsed = moved.elapsed();
        if elapsed < PREVIEW_DWELL {
            return self.workspace_switcher_rest_timer(PREVIEW_DWELL - elapsed);
        }
        self.chrome_ui.workspace_switcher_moved = None;
        self.chrome_ui.workspace_switcher_rested = self.workspace_switcher_selection();
        Task::none()
    }

    /// The pane `destination` would focus.
    fn workspace_panes(&self, destination: WorkspaceDestination) -> Panes {
        if Some(destination) == self.active_workspace_destination() {
            return Panes {
                destination: Some(destination),
                focused: self.workspace.focused(),
                channel: None,
            };
        }
        if let Some(bot) = self.destination_bot(destination) {
            let cards = self
                .durable
                .cards
                .iter()
                .filter(|card| card.existence.is_open())
                .filter(|card| self.card_bot_place(card.id) == Some(bot.id));
            let left_at = match destination {
                WorkspaceDestination::Channel(id) => self
                    .durable
                    .channels
                    .iter()
                    .find(|channel| channel.id == id)
                    .and_then(|channel| channel.focused),
                _ => self
                    .worktree_focus
                    .get(&bot_place::BotPlace::Bot(bot.id).strip())
                    .copied(),
            };
            return Panes {
                destination: Some(destination),
                focused: worktree_ui::scope_focus(cards, left_at),
                channel: None,
            };
        }
        let Some(current) = self
            .chrome_ui
            .workspace_switcher_rows
            .iter()
            .find_map(|row| {
                let SidebarAction::ActivateRow(activation) = &row.action else {
                    return None;
                };
                if row.destination != destination {
                    return None;
                }
                self.current_sidebar_activation(activation)
            })
        else {
            return Panes::default();
        };
        let open = |id: &CardId| {
            self.card_state(*id)
                .is_some_and(|card| card.existence.is_open())
        };
        let mut channeled = Vec::new();
        let (cards, preferred): (Vec<CardId>, Option<CardId>) = match current {
            Current::Channel(_, row) => {
                let Some(channel) = self
                    .durable
                    .channels
                    .iter()
                    .find(|channel| channel.id == row.id)
                else {
                    return Panes::default();
                };
                // In the workspace's order, as opening the channel chooses.
                (
                    self.durable
                        .cards
                        .iter()
                        .map(|card| card.id)
                        .filter(|id| channel.cards.contains(id))
                        .filter(open)
                        .collect(),
                    channel.focused,
                )
            }
            Current::Project(_) | Current::Worktree(..) => {
                let scope = Self::sidebar_checkout_directory(current).expect("a checkout row");
                let in_channels: HashSet<_> = self
                    .durable
                    .channels
                    .iter()
                    .flat_map(|channel| channel.cards.iter().copied())
                    .collect();
                let roots = self
                    .known_worktree_roots
                    .iter()
                    .map(PathBuf::as_path)
                    .collect::<Vec<_>>();
                let (own, elsewhere): (Vec<CardId>, Vec<CardId>) = self
                    .durable
                    .cards
                    .iter()
                    .filter(|card| {
                        card.existence.is_open()
                            && worktree_ui::belongs_to_scope(
                                card,
                                &scope,
                                &roots,
                                &self.worktree_owners,
                            )
                    })
                    .map(|card| card.id)
                    .partition(|card| !in_channels.contains(card));
                channeled = elsewhere;
                (own, self.worktree_focus.get(&scope).copied())
            }
            Current::Card(..) => return Panes::default(),
        };
        // With no panes of its own, a worktree whose status counts agents
        // working in it from channels shows one of those at work.
        if let Some(focused) = worktree_ui::scope_focus(
            cards.iter().filter_map(|id| self.card_state(*id)),
            preferred,
        ) {
            return Panes {
                destination: Some(destination),
                focused: Some(focused),
                channel: None,
            };
        }
        let focused = channeled
            .iter()
            .copied()
            .find(|&card| self.sidebar_state.card_attention(card).state().is_some())
            .or_else(|| channeled.first().copied());
        Panes {
            destination: Some(destination),
            focused,
            channel: focused.and_then(|card| {
                self.durable
                    .channels
                    .iter()
                    .find(|channel| channel.cards.contains(&card))
                    .map(|channel| channel.id)
            }),
        }
    }

    /// The pane the switcher shows live: the highlighted workspace's focused
    /// pane, once the selection rests there. The open workspace's panes are
    /// on screen behind the switcher already, and a widget mounted twice
    /// would have both copies claim the same scroll and find anchors.
    fn wanted_workspace_preview_card(&self) -> Option<CardId> {
        if self.chrome_ui.workspace_preview_since.is_none()
            || !self.workspace_switcher_geometry().detail
        {
            return None;
        }
        let selected = self.workspace_switcher_selection()?;
        if self.chrome_ui.workspace_switcher_rested != Some(selected)
            || Some(selected) == self.active_workspace_destination()
        {
            return None;
        }
        let panes = &self.chrome_ui.workspace_switcher_panes;
        // A pane the open workspace also shows is drawn there already.
        let card = panes
            .focused
            .filter(|_| panes.destination == Some(selected))
            .filter(|&card| self.workspace.visibility(card).is_none())?;
        matches!(
            self.cards.get(&card),
            Some(CardRuntime::Chat(_) | CardRuntime::Terminal(_))
        )
        .then_some(card)
    }

    /// Brings the pane the switcher previews up, and puts back the one it no
    /// longer does. Runs after every update, so whatever closed the switcher
    /// or moved its selection, the pane follows; a workspace opened from it
    /// has shown its panes by then, and a previewed pane on screen there is
    /// left as it is.
    pub(super) fn settle_workspace_switcher_preview(&mut self) -> Task<Message> {
        if self
            .chrome_ui
            .workspace_switcher_panes
            .destination
            .is_some()
            && let Some(SidebarAction::ActivateRow(activation)) = &self.chrome_ui.workspace_preview
            && self.current_sidebar_activation(activation).is_none()
        {
            self.chrome_ui.workspace_switcher_panes = Panes::default();
        }
        let wanted = self.wanted_workspace_preview_card();
        let current = self.chrome_ui.workspace_switcher_preview;
        if wanted == current {
            return Task::none();
        }
        if let Some(card) = current {
            let on_screen = self.workspace.visibility(card) == Some(VisibilityClass::Visible);
            if !on_screen {
                self.set_exposure(
                    card,
                    if self.workspace.visibility(card) == Some(VisibilityClass::Overscan) {
                        Exposure::Prefetch
                    } else {
                        Exposure::Offscreen
                    },
                );
                if let Some(runtime) = self.cards.get_mut(&card) {
                    let _ = runtime.set_visible(false);
                }
            }
        }
        if let Some(card) = wanted {
            let hot = matches!(self.residency(card), Residency::Hot);
            self.set_exposure(card, Exposure::Visible);
            if let Some(runtime) = self.cards.get_mut(&card)
                // A terminal that is not hot is restored, visible, by the
                // sweep below, which counts this card as on screen.
                && (hot || !matches!(runtime, CardRuntime::Terminal(_)))
            {
                let _ = runtime.set_visible(true);
            }
        }
        if self.workspace_switcher_shown()
            && let (Some(_), Some(since)) = (wanted, self.chrome_ui.workspace_preview_since)
        {
            crate::ui_trace::latency_to_next_frame("workspace switcher preview", since);
        }
        self.chrome_ui.workspace_switcher_preview = wanted;
        self.advance_start_line();
        self.trim_warm_chats();
        let sweep = self.lifecycle_sweep();
        let outdated = [current, wanted]
            .into_iter()
            .flatten()
            .any(|card| self.chat_row_outdated(card));
        if !outdated {
            return sweep;
        }
        // The update has projected already, before the pane was brought up or
        // put back, and nothing else would refresh the chat's row.
        Task::batch([sweep, self.project_workspace(false)])
    }

    /// The panel over its scrim, once it shows.
    pub(super) fn workspace_switcher(&self) -> Option<Element<'_, Message>> {
        if !self.workspace_switcher_shown() {
            return None;
        }
        let selected = self.workspace_switcher_selection()?;
        let since = self.chrome_ui.workspace_preview_since?;
        let geometry = self.workspace_switcher_geometry();
        let active = self.active_workspace_destination();
        let all = &self.chrome_ui.workspace_switcher_rows;
        let scroll = &self.chrome_ui.workspace_switcher_scroll;
        let rows = ROWS.options(
            scroll.offset(),
            geometry.list_height + 2.0 * LIST_PADDING,
            all.len(),
            |index| {
                let row = &all[index];
                self.workspace_switcher_row(index, row, row.destination == selected, since)
            },
        );
        // The keys steer the list while widget focus stays in the workspace
        // beneath, where it is when the switcher goes, so the list holds a
        // screen reader's focus meanwhile and names the selected workspace.
        let rows = crate::ui_controls::listbox::held_listbox(
            rows,
            crate::ui_controls::listbox::option_id("workspace-switcher.list"),
            "Bots, channels and worktrees",
            Some(row_id(selected)),
        );
        // Rows passing an edge fade into the panel. The rail stays clear of
        // the rows, so the fade, which leaves the rail at full strength,
        // covers every row it reaches.
        // Scrolling is told only when it would build other rows, not on
        // every frame it moves; where the wheel left it is known all the
        // same, so the next step scrolls from there.
        let list = ROWS.report_scroll(
            crate::interaction::overflow_fade_y(
                widget::scrollable(rows)
                    .id(widget::Id::new(SCROLL_ID))
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        design::scrollbar(),
                    ))
                    .class(cosmic::style::iced::Scrollable::Minimal)
                    .height(Length::Fill),
                panel_color,
            ),
            scroll,
            all.len(),
            move |offset, viewport| Message::WorkspaceSwitcherScrolled {
                since,
                offset,
                viewport,
            },
        );
        let list = widget::container(list)
            .width(if geometry.detail {
                Length::Fixed(LIST_WIDTH)
            } else {
                Length::Fill
            })
            .height(Length::Fill);
        let body: Element<'_, Message> = if geometry.detail {
            widget::row::with_children(vec![
                list.into(),
                rule(Length::Fixed(design::BORDER_WIDTH), Length::Fill),
                self.workspace_switcher_detail(selected, active),
            ])
            .height(Length::Fill)
            .into()
        } else {
            list.into()
        };
        // "1–9" and "Release" name no single chord; they show as written.
        let footer = panel_footer(
            crate::interaction::key_hints([
                (&["Tab"][..], "next"),
                (&["Shift+Tab"][..], "previous"),
                (&["1–9"][..], "open that row"),
                (&["Release"][..], "open"),
                (&["Escape"][..], "cancel"),
            ]),
            None,
        );
        let panel = widget::container(
            widget::column::with_children(vec![
                widget::container(body).height(Length::Fill).into(),
                footer,
            ])
            .width(Length::Fixed(geometry.width))
            .height(Length::Fixed(geometry.height)),
        )
        .class(design::elevated());
        // Any button closes it, Back and Forward included, and nothing
        // beneath answers the press or its release.
        let scrim = crate::interaction::dismissing_backdrop(
            widget::container(iced::widget::Space::new())
                .width(Length::Fill)
                .height(Length::Fill)
                .class(cosmic::theme::Container::custom(|theme| {
                    widget::container::Style {
                        background: Some(iced::Background::Color(design::modal_scrim(theme))),
                        ..Default::default()
                    }
                })),
            Message::WorkspaceSwitcherDismissed(since),
        );
        let centered = widget::container(crate::interaction::opaque(panel))
            .center_x(Length::Fill)
            .center_y(Length::Fill);
        // Until the pointer is seen to move, each place it is found at over
        // the switcher is reported; after, its steps are not. The area stays
        // either way, so the rows under it keep their state.
        let layer = widget::mouse_area(crate::interaction::layer(scrim, centered.into()));
        let layer = if self.workspace_switcher_pointer_unmoved() {
            layer.on_move(move |at| Message::WorkspaceSwitcherPointed { since, at })
        } else {
            layer
        };
        Some(crate::interaction::keyboard_modal(layer))
    }

    fn workspace_switcher_row<'a>(
        &'a self,
        index: usize,
        row: &'a Row,
        selected: bool,
        since: Instant,
    ) -> Element<'a, Message> {
        let project = row
            .project
            .and_then(|project| self.sidebar_model.project(project));
        // What kind of workspace the row is, with the mark its sidebar row
        // leads with: a folder's avatar, a worktree's pull request or branch,
        // a channel's members. The caption names the project. The list draws
        // every row at full strength, where the sidebar mutes the rows its
        // filter keeps only for what was read.
        let mark = match row.destination {
            _ if self.destination_bot(row.destination).is_some() => {
                sidebar::WorkspaceMark::Bot(&row.name)
            }
            WorkspaceDestination::Bot(_) => sidebar::WorkspaceMark::Bot(&row.name),
            WorkspaceDestination::Folder(_) => project.map_or(
                sidebar::WorkspaceMark::Folder,
                sidebar::WorkspaceMark::Project,
            ),
            WorkspaceDestination::Worktree(id) => {
                sidebar::WorkspaceMark::Worktree(project.and_then(|project| {
                    project.worktrees.iter().find(|worktree| worktree.id == id)
                }))
            }
            WorkspaceDestination::Channel(id) => sidebar::WorkspaceMark::Channel(
                project
                    .and_then(|project| project.channels.iter().find(|channel| channel.id == id)),
            ),
        };
        let chip = sidebar::workspace_mark(mark, sidebar::RowInk::Full);
        let text = widget::column::with_children(vec![
            crate::ui_controls::fade_text(row.name.as_str())
                .edge(row.name_edge())
                .width(Length::Fill)
                .into(),
            crate::ui_controls::FadeText::caption(row.place.as_str())
                .edge(row.place_edge())
                .width(Length::Fill)
                .into(),
        ])
        .spacing(space::XXS)
        .width(Length::Fill);
        let attention = self.destination_attention(row);
        let mut children = vec![row_number(index, selected), chip, text.into()];
        children.extend(sidebar::attention_indicator(attention));
        let content = widget::container(
            widget::row::with_children(children)
                .spacing(space::S)
                .align_y(Alignment::Center),
        )
        .padding([0.0, space::S])
        .height(ROW_HEIGHT)
        .width(Length::Fill)
        .align_y(Alignment::Center);
        let status = attention.description();
        // The option says whether it is selected, so its name stays the same
        // as the selection moves.
        let button = widget::button::custom(content)
            .id(row_id(row.destination))
            .name(format!(
                "{}, {}{}{}",
                row.name,
                row.place,
                if status.is_empty() { "" } else { ", " },
                status,
            ))
            .selected(selected)
            .class(sidebar::navigation_row_style(selected))
            .padding(0)
            .width(Length::Fill)
            .on_press(Message::WorkspaceSwitcherActivate { since, index });
        // Only the rows in and near view are built, so each says where it
        // is among them all.
        crate::ui_controls::listbox::option_of(
            widget::mouse_area(button)
                .on_enter(Message::WorkspaceSwitcherSelected { since, index })
                .on_exit(Message::WorkspaceSwitcherLeft { since, index }),
            selected,
            index,
            self.chrome_ui.workspace_switcher_rows.len(),
        )
    }

    /// What needs attention in a row's workspace, as its sidebar row shows
    /// it. Looked up through the row's project, for a view that asks once
    /// per row.
    fn destination_attention(&self, row: &Row) -> AttentionSummary {
        if let Some(bot) = self.destination_bot(row.destination) {
            return self.bot_places.news(bot.id);
        }
        match (row.destination, row.project) {
            (WorkspaceDestination::Worktree(worktree), Some(project)) => {
                self.sidebar_state.worktree_attention(project, worktree)
            }
            (WorkspaceDestination::Folder(project), _) => {
                self.sidebar_state.project_attention(project)
            }
            (WorkspaceDestination::Channel(channel), Some(project)) => self
                .sidebar_model
                .project(project)
                .and_then(|project| {
                    project
                        .channels
                        .iter()
                        .find(|candidate| candidate.id == channel)
                })
                .map(|channel| channel.attention)
                .unwrap_or_default(),
            _ => AttentionSummary::default(),
        }
    }

    /// The highlighted workspace as it is now: its focused pane, named in a
    /// heading and drawn live beneath it. The heading and the room beneath it
    /// keep one size whatever the pane shows, so the preview fills in where
    /// it will stay rather than moving as the pane comes up.
    fn workspace_switcher_detail(
        &self,
        selected: WorkspaceDestination,
        active: Option<WorkspaceDestination>,
    ) -> Element<'_, Message> {
        let panes = &self.chrome_ui.workspace_switcher_panes;
        if panes.destination != Some(selected) {
            return iced::widget::Space::new().into();
        }
        let notice = |text: &'static str| -> Element<'_, Message> {
            widget::container(design::caption(text))
                .padding(space::M)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .into()
        };
        if Some(selected) == active {
            // Its panes are behind the switcher, as they will be on release.
            return notice("You are here");
        }
        let Some(card) = panes.focused else {
            return notice("Nothing open yet");
        };
        let live = self.chrome_ui.workspace_switcher_preview == Some(card);
        // Until the pane is up, the room it will fill stays empty.
        let body: Element<'_, Message> = match self.cards.get(&card).filter(|_| live) {
            Some(CardRuntime::Chat(runtime)) => match runtime.transcript_preview() {
                // The newest exchange sits on the bottom inset; older ones
                // run under the top one, so the clip is the inset's.
                Some(transcript) => widget::container(crate::interaction::clipped_inert(
                    widget::container(transcript)
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .align_y(Alignment::End)
                        .clip(true),
                ))
                .padding(space::M)
                .width(Length::Fill)
                .height(Length::Fill)
                .into(),
                // Up, with nothing to draw: a blank body would read as a
                // preview still loading.
                None => notice("No messages to show"),
            },
            // The screen's own background reaches the edges; its text keeps
            // the same inset as a conversation's.
            Some(CardRuntime::Terminal(handle)) => widget::container(
                cagents_ui_terminal::SnapshotPreview::new(handle)
                    .font_size(TERMINAL_PREVIEW_FONT)
                    .font_family(&self.settings.terminal_font_family)
                    .scale_factor(effective_surface_scale(
                        self.window_geometry.scale_factor,
                        self.settings.ui_scale,
                    ))
                    .padding(space::M),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .clip(true)
            .into(),
            _ => self
                .workspace_switcher_static_preview(card)
                .unwrap_or_else(|| iced::widget::Space::new().into()),
        };
        widget::column::with_children(vec![
            self.workspace_switcher_pane_heading(card),
            rule(Length::Fill, Length::Fixed(design::BORDER_WIDTH)),
            body,
        ])
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    /// Centered summary shown in the switcher detail area for panes that have
    /// no live transcript or terminal preview (editor, browser, PRs, Work, etc.).
    fn workspace_switcher_static_preview(&self, card: CardId) -> Option<Element<'_, Message>> {
        let state = self.card_state(card)?;
        if matches!(state.kind, CardKind::Chat(_) | CardKind::Terminal(_)) {
            return None;
        }
        let icon = self.card_icon(card);
        let (title, edge, detail): (String, crate::ui_controls::FadeEdge, Option<String>) =
            match &state.kind {
                CardKind::Repository(view) => {
                    let selected = match self.cards.get(&card) {
                        Some(CardRuntime::Repository(runtime)) => runtime
                            .selected_path()
                            .map(|path| path.display().to_string()),
                        _ => None,
                    }
                    .or_else(|| {
                        view.selected_file
                            .as_ref()
                            .map(|path| path.display().to_string())
                    });
                    let worktree = crate::ui_controls::display_path(&view.worktree).into_owned();
                    match selected {
                        Some(path) => (path, crate::ui_controls::FadeEdge::Start, Some(worktree)),
                        None => (
                            "No file selected".to_owned(),
                            crate::ui_controls::FadeEdge::End,
                            Some(worktree),
                        ),
                    }
                }
                CardKind::Browser(session) => {
                    #[cfg(target_os = "linux")]
                    let session = self.browser_own_session(card).unwrap_or(session);
                    (
                        session.site().to_owned(),
                        crate::ui_controls::FadeEdge::End,
                        None,
                    )
                }
                _ => (
                    self.card_labels(Some(&state.kind)).type_label.to_owned(),
                    crate::ui_controls::FadeEdge::End,
                    None,
                ),
            };
        let mut column = widget::column::with_capacity(3)
            .spacing(space::XS)
            .align_x(Alignment::Center)
            .push(crate::ui_controls::passive_icon(icon, 24))
            .push(crate::ui_controls::FadeText::heading(title).edge(edge));
        if let Some(detail) = detail {
            column = column.push(
                crate::ui_controls::FadeText::caption(detail)
                    .edge(crate::ui_controls::FadeEdge::Start),
            );
        }
        Some(
            widget::container(column)
                .padding(space::M)
                .center(Length::Fill)
                .into(),
        )
    }

    /// What pane `card` is doing, when that is known: an agent's activity, or
    /// what a terminal runs, and that it is a channel's, which the workspace
    /// only shows.
    fn workspace_switcher_pane_doing(&self, card: CardId) -> Option<String> {
        let doing = match self.cards.get(&card)? {
            CardRuntime::Chat(runtime) => runtime
                .timeline_activity(false, None)
                .map(|(_, label)| label),
            CardRuntime::Terminal(_) => self.terminal_running(card),
            _ => None,
        };
        let channel = self
            .chrome_ui
            .workspace_switcher_panes
            .channel
            .and_then(|channel| {
                self.chrome_ui
                    .workspace_switcher_rows
                    .iter()
                    .find(|row| row.destination == WorkspaceDestination::Channel(channel))
                    .map(|row| row.name.as_str())
            });
        match (doing, channel) {
            (Some(doing), Some(channel)) => Some(format!("{doing} · from {channel}")),
            (Some(doing), None) => Some(doing),
            (None, Some(channel)) => Some(format!("From {channel}")),
            (None, None) => None,
        }
    }

    /// The previewed pane's heading: its icon, its name and what it is
    /// doing, in a row as tall as the list's, whether or not it says what
    /// the pane is doing.
    fn workspace_switcher_pane_heading(&self, card: CardId) -> Element<'_, Message> {
        let state = self.card_state(card);
        let chrome = self.card_chrome.get(&card);
        let title = chrome.map_or_else(
            || state.map_or("Pane", |state| self.card_display_title(state)),
            |chrome| chrome.title.as_str(),
        );
        // Its destination's heading above names the checkout a shell is in.
        // The tab's ordinal stays, telling a checkout's shells apart.
        let title = match state {
            Some(state) => {
                let suffix = chrome
                    .and_then(|chrome| chrome.number_suffix.as_deref())
                    .unwrap_or("");
                let base = title.strip_suffix(suffix).unwrap_or(title);
                let shown = self.titled_beside_place(state, base, self.card_worktree(state));
                if shown.len() == base.len() {
                    Cow::Borrowed(title)
                } else {
                    Cow::Owned(format!("{shown}{suffix}"))
                }
            }
            None => Cow::Borrowed(title),
        };
        // A shell's reported title is often its tab's name already.
        let doing = self
            .workspace_switcher_pane_doing(card)
            .filter(|doing| !title.contains(doing.as_str()));
        let mut text = vec![
            crate::ui_controls::fade_text(title)
                .width(Length::Fill)
                .into(),
        ];
        if let Some(doing) = doing {
            text.push(
                crate::ui_controls::FadeText::caption(doing)
                    .width(Length::Fill)
                    .into(),
            );
        }
        widget::container(
            widget::row::with_children(vec![
                widget::container(self.card_icon(card).icon().size(design::ROW_ICON_SIZE))
                    .center_x(Length::Fixed(ROW_NUMBER_WIDTH))
                    .into(),
                widget::column::with_children(text)
                    .spacing(space::XXS)
                    .width(Length::Fill)
                    .into(),
            ])
            .spacing(space::S)
            .align_y(Alignment::Center),
        )
        .padding([0.0, space::M])
        .height(ROW_HEIGHT)
        .width(Length::Fill)
        .align_y(Alignment::Center)
        .into()
    }

    /// What terminal `card` is running, as its title reports it: the title
    /// its program set, or else its foreground command and directory.
    fn terminal_running(&self, card: CardId) -> Option<String> {
        let state = self.card_state(card)?;
        let CardKind::Terminal(session) = &state.kind else {
            return None;
        };
        let reported = crate::agent::codex_title_without_status(&state.title).trim();
        if !reported.is_empty() {
            return Some(reported.to_owned());
        }
        // Not reported yet: the program it was started with.
        Path::new(&session.launch.program)
            .file_name()
            .map(|program| program.to_string_lossy().into_owned())
    }
}

/// The row a number key opens, counting from one at the top of the list.
fn digit(key: &keyboard::Key, physical: &keyboard::key::Physical) -> Option<usize> {
    use keyboard::key::Code;
    let from_key = match key {
        keyboard::Key::Character(text) => text
            .chars()
            .next()
            .filter(|_| text.chars().count() == 1)
            .and_then(|ch| ch.to_digit(10)),
        _ => None,
    };
    let from_code = || match physical {
        keyboard::key::Physical::Code(code) => match code {
            Code::Digit1 | Code::Numpad1 => Some(1),
            Code::Digit2 | Code::Numpad2 => Some(2),
            Code::Digit3 | Code::Numpad3 => Some(3),
            Code::Digit4 | Code::Numpad4 => Some(4),
            Code::Digit5 | Code::Numpad5 => Some(5),
            Code::Digit6 | Code::Numpad6 => Some(6),
            Code::Digit7 | Code::Numpad7 => Some(7),
            Code::Digit8 | Code::Numpad8 => Some(8),
            Code::Digit9 | Code::Numpad9 => Some(9),
            _ => None,
        },
        _ => None,
    };
    // The physical key stands in only for a character, so a digit typed
    // with Shift or on another layout still counts, while the numpad's
    // Home, End and arrows with Num Lock off keep steering.
    let digit = match key {
        keyboard::Key::Character(_) => from_key.or_else(from_code)?,
        _ => from_key?,
    };
    (1..=DIGITS as u32)
        .contains(&digit)
        .then(|| digit as usize - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_channel_retarget_unmounts_its_preview_and_cancels_the_frozen_open() {
        let (mut app, _, ids) = super::super::sidebar_selection_ui::tests::fixture();
        drop(app.cycle_workspace(
            crate::workspace::FocusDirection::Right,
            keyboard::Modifiers::ALT,
        ));
        let Some(WorkspaceDestination::Channel(chosen)) = app.workspace_switcher_selection() else {
            panic!("the switcher offered no channel");
        };
        assert_ne!(chosen, ids[2]);
        assert_eq!(
            app.chrome_ui.workspace_switcher_panes.destination,
            Some(WorkspaceDestination::Channel(chosen)),
        );
        Arc::make_mut(&mut app.durable)
            .channels
            .iter_mut()
            .find(|channel| channel.id == chosen)
            .unwrap()
            .checkout = Some("/selection-project/new-checkout".into());
        app.refresh_sidebar_channels();

        drop(app.settle_workspace_switcher_preview());
        assert!(app.chrome_ui.workspace_switcher_panes.destination.is_none());

        drop(app.commit_workspace_preview());

        assert_eq!(app.durable.active_channel, Some(ids[2]));
        assert!(app.chrome_ui.workspace_preview.is_none());
    }

    /// A page goes by the rows in view and stops at an end; the shortcut that
    /// holds the switcher open, itself a page key, still steps by one.
    #[test]
    fn page_keys_step_a_page_unless_they_are_the_held_shortcut() {
        let mut app = super::super::tests::workspace_switcher_test_app(40);
        drop(app.cycle_workspace(
            crate::workspace::FocusDirection::Right,
            keyboard::Modifiers::ALT,
        ));
        let press = |app: &mut Cagents, key, modifiers| {
            let event = super::super::tests::KeyPress::named(key)
                .modifiers(modifiers)
                .event();
            drop(app.workspace_switcher_key(&event));
            app.workspace_history.cycle_index().unwrap()
        };
        use keyboard::key::Named;
        let alt = keyboard::Modifiers::ALT;
        assert_eq!(press(&mut app, Named::Home, alt), 0);
        let page = ROWS.page(app.workspace_switcher_geometry().list_height + 2.0 * LIST_PADDING);
        assert!((2..20).contains(&page), "{page} rows a page");
        assert_eq!(press(&mut app, Named::PageDown, alt), page);
        assert!(app.workspace_switcher_shows_row(page));
        assert_eq!(press(&mut app, Named::PageUp, alt), 0);
        assert_eq!(press(&mut app, Named::PageUp, alt), 0, "it doesn't wrap");
        let shortcut = keyboard::Modifiers::COMMAND | alt;
        assert_eq!(press(&mut app, Named::PageDown, shortcut), 1);
    }

    #[test]
    fn the_panel_follows_the_window_and_drops_its_preview_when_narrow() {
        let wide = Geometry::new(iced::Size::new(1_600.0, 1_000.0), 40);
        assert_eq!(wide.width, PANEL_MAX_WIDTH);
        assert_eq!(wide.height, PANEL_MAX_HEIGHT);
        assert!(wide.detail);
        let short = Geometry::new(iced::Size::new(1_600.0, 500.0), 40);
        assert_eq!(short.height, 500.0 - 2.0 * WINDOW_MARGIN);
        assert!(short.list_height < short.height);
        let narrow = Geometry::new(iced::Size::new(560.0, 1_000.0), 3);
        assert!(!narrow.detail);
        assert_eq!(narrow.width, 560.0 - 2.0 * space::XL);
        // Without a preview, a short list is as tall as its rows.
        assert_eq!(narrow.height, ROWS.content(3) + FOOTER_HEIGHT);
        let tiny = Geometry::new(iced::Size::new(300.0, 200.0), 40);
        assert!(tiny.height <= 200.0);
    }

    /// Every window the application can be has room for the footer and a
    /// row above it.
    #[test]
    fn the_panel_holds_its_footer_and_a_row_in_any_window() {
        for width in [900.0, 1_200.0, 1_600.0, 2_650.0, 4_000.0] {
            for height in [600.0, 800.0, 1_530.0, 2_400.0] {
                for rows in [1, 2, 3, 40] {
                    let geometry = Geometry::new(iced::Size::new(width, height), rows);
                    assert!(
                        geometry.height >= FOOTER_HEIGHT + 2.0 * LIST_PADDING + ROW_HEIGHT,
                        "{width}x{height}, {rows} rows: {geometry:?}"
                    );
                    assert_eq!(
                        geometry.list_height,
                        geometry.height - FOOTER_HEIGHT - 2.0 * LIST_PADDING
                    );
                    assert!(geometry.width >= LIST_WIDTH + DETAIL_MIN_WIDTH);
                }
            }
        }
    }

    /// On Wayland a popup, such as a text field's context menu, is a surface
    /// of its own and reports its size and scale as a window does. Taken for
    /// the window's, its size laid the switcher out in the popup's few
    /// hundred pixels, leaving a sliver of the footer over the scrim.
    #[test]
    fn a_popup_surface_leaves_the_switcher_sized_to_the_window() {
        let mut app = super::super::tests::workspace_switcher_test_app(20);
        let main = window::Id::unique();
        app.core.set_main_window_id(Some(main));
        let size = iced::Size::new(2_650.0, 1_530.0);
        let report =
            |event, window| window_geometry_message(&event, window).expect("native geometry event");
        drop(app.update(report(window::Event::Resized(size), main)));
        let popup = window::Id::unique();
        let menu = iced::Size::new(240.0, 72.0);
        let opened = window::Event::Opened {
            size: menu,
            position: None,
        };
        drop(app.update(report(opened, popup)));
        drop(app.update(report(window::Event::Resized(menu), popup)));
        drop(app.update(Message::WindowScaleFactorChanged(popup, 2.0)));
        assert_eq!(
            (app.window_geometry.width, app.window_geometry.height),
            (size.width, size.height)
        );
        assert_eq!(app.window_geometry.scale_factor, 1.0);
        assert!(!app.window_geometry.scale_factor_observed);

        // Once the main window's display scale factor is reported (either from
        // the startup/Opened query or a native Rescaled event), the effective
        // surface scale combines display scale and interface scale (#7945).
        app.settings.ui_scale = 1.25;
        drop(app.update(Message::WindowScaleFactorChanged(main, 2.0)));
        assert_eq!(app.window_geometry.scale_factor, 2.0);
        assert!(app.window_geometry.scale_factor_observed);
        assert_eq!(
            effective_surface_scale(app.window_geometry.scale_factor, app.settings.ui_scale),
            2.5
        );

        drop(app.cycle_workspace(
            crate::workspace::FocusDirection::Right,
            keyboard::Modifiers::ALT,
        ));
        let geometry = app.workspace_switcher_geometry();
        assert_eq!(geometry, Geometry::new(size, 20));
        assert_eq!(
            (geometry.width, geometry.height),
            (PANEL_MAX_WIDTH, PANEL_MAX_HEIGHT)
        );
        assert!(geometry.detail);
        assert!(app.workspace_switcher_shows_row(1));
    }

    #[test]
    fn number_keys_name_rows_from_one() {
        use keyboard::key::{Code, Physical};
        let key = |text: &str| keyboard::Key::Character(text.into());
        assert_eq!(digit(&key("1"), &Physical::Code(Code::Digit1)), Some(0));
        assert_eq!(digit(&key("9"), &Physical::Code(Code::Digit9)), Some(8));
        assert_eq!(digit(&key("0"), &Physical::Code(Code::Digit0)), None);
        // A layout that types something else on the number row still opens
        // the row by the key's position.
        assert_eq!(digit(&key("&"), &Physical::Code(Code::Digit1)), Some(0));
        assert_eq!(digit(&key("a"), &Physical::Code(Code::KeyA)), None);
        // The numpad's End with Num Lock off steers rather than opening row 1.
        assert_eq!(
            digit(
                &keyboard::Key::Named(keyboard::key::Named::End),
                &Physical::Code(Code::Numpad1)
            ),
            None
        );
    }
}

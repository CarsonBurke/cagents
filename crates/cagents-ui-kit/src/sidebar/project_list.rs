use super::*;

pub use super::context_menus::ProjectCommand;
#[cfg(test)]
pub(super) use super::context_menus::{
    ContextCommand, file_commands, project_channel_command_label, project_menu_commands,
};
pub(super) use super::context_menus::{
    FileMenus, ProjectMenus, context_controls, file_context_controls,
};
use super::context_menus::{RowOffers, RunAction, context_controls_with_display};
use std::rc::Rc;

/// Whether opening search can reveal a focusable input. Compact navigation
/// uses a popover so the rail never squeezes a text input into its icon width.
pub fn search_is_reachable(model: &SidebarModel, _mode: SidebarMode) -> bool {
    model.has_rows()
}

pub fn search_focus_id() -> Id {
    stable_id("search")
}

/// Closing search returns to the control that opens it in both densities.
pub fn search_toggle_focus_id() -> Id {
    stable_id("toggle-controls")
}

/// Hiding read Attention rows removes the control that did it, so focus
/// returns to the filter those rows were kept for, in both densities.
pub fn attention_filter_focus_id() -> Id {
    stable_id("filter.attention")
}

/// The focus target of the pane's resize handle.
pub fn resize_handle_id() -> Id {
    stable_id("resize-handle")
}

/// Returns the rendered pane width. Persisted expanded widths are constrained
/// to the workbench range even when an older settings file contains a broader
/// backend-valid value.
pub fn effective_width(mode: SidebarMode, persisted_width: f32) -> f32 {
    if mode == SidebarMode::Compact {
        COMPACT_WIDTH
    } else {
        clamp_expanded_width(persisted_width)
    }
}

/// Constrains a requested expanded width to the pane's rendered bounds.
pub fn clamp_expanded_width(width: f32) -> f32 {
    if width.is_finite() {
        width.clamp(EXPANDED_WIDTH_MIN, EXPANDED_WIDTH_MAX)
    } else {
        DEFAULT_EXPANDED_WIDTH
    }
}

pub(super) fn sidebar_scroll_direction() -> cosmic::iced::widget::scrollable::Direction {
    cosmic::iced::widget::scrollable::Direction::Vertical(design::scrollbar())
}

/// The left project/worktree navigation.
///
/// `modal_open` says a dialog is on screen. The dialog is an overlay, so a
/// keystroke it does not consume still reaches this pane, and the pane still
/// holds whatever focus it had when the dialog opened - libcosmic's modal
/// popover declines to deliver a focus operation to the content beneath it, so
/// that focus cannot be moved away while the dialog is up. Every surface below
/// is handed the bit, and every command any of them mounts is withheld by
/// [`gated`] while it is set: the application refuses a pane action for as long
/// as a modal is up, so a control that still published one would report itself
/// enabled, take the press, and do nothing.
pub fn view<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    mode: SidebarMode,
    persisted_width: f32,
    modal_open: bool,
) -> Element<'a, SidebarAction> {
    view_inner(
        model,
        state,
        mode,
        persisted_width,
        modal_open,
        &crate::settings::KeyboardShortcuts::default(),
        WindowCorner::default(),
    )
}

#[cfg(test)]
thread_local! {
    /// How many times the navigation list props compared every project.
    pub(super) static PROJECT_COMPARISONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The projects, compared by what the list draws of them. A revision or
/// pointer match answers in O(1).
#[derive(Debug, Clone)]
struct ProjectsProp {
    projects: SharedRevisioned<Vec<SidebarProject>>,
    /// Whether the list says what state checkouts are in: on their rows, or
    /// in the rail's description of a project.
    checkout_status: bool,
}

impl PartialEq for ProjectsProp {
    fn eq(&self, other: &Self) -> bool {
        self.checkout_status == other.checkout_status
            && (SharedRevisioned::same_revision_or_ptr(&self.projects, &other.projects) || {
                #[cfg(test)]
                PROJECT_COMPARISONS.with(|count| count.set(count.get() + 1));
                self.projects.len() == other.projects.len()
                    && self
                        .projects
                        .iter()
                        .zip(other.projects.iter())
                        .all(|(one, other)| one.draws_as(other, self.checkout_status))
            })
    }
}

impl Eq for ProjectsProp {}

/// Wrapper around [`SharedRevisioned<T>`] whose [`PartialEq`] checks revision
/// or pointer identity in O(1) before falling back to content equality.
/// Enables `#[derive(PartialEq, Eq)]` on [`SidebarProjectsProps`] so any future
/// field is automatically included in cache invalidation by the compiler.
#[derive(Debug, Clone)]
struct FastEq<T>(SharedRevisioned<T>);

impl<T: Eq> PartialEq for FastEq<T> {
    fn eq(&self, other: &Self) -> bool {
        SharedRevisioned::same_revision_or_eq(&self.0, &other.0)
    }
}

impl<T: Eq> Eq for FastEq<T> {}

impl<T> std::ops::Deref for FastEq<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

/// Every input read by [`build_project_list`].
///
/// File trees, history and commit composers belong to the source-control panel,
/// which is rendered separately. Passing only this owned value to
/// [`crate::retained_subtree::view_pure`] ensures the compiler enforces that
/// [`build_project_list`] cannot read any field of [`SidebarModel`] or
/// [`SidebarState`] outside what participates in invalidation.
///
/// Fields are ordered cheapest-first so derived [`PartialEq`] short-circuits
/// before inspecting `projects`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SidebarProjectsProps {
    compact: bool,
    modal_open: bool,
    bots_needing_attention: bool,
    drawn_followed_card: Option<CardId>,
    device: Option<String>,
    beside_start_page: bool,
    steward_queue: bool,
    /// What became of opening a first project. `Ready` once there is one: a
    /// project shows its own state.
    first_project: SidebarDataState,
    nav: FastEq<NavigationListState>,
    unavailable_projects: FastEq<Vec<UnavailableProject>>,
    other_folders: FastEq<Vec<SidebarCard>>,
    project_ranks: FastEq<HashMap<PathBuf, usize>>,
    external_editors: FastEq<Vec<SidebarEditor>>,
    /// See [`names_alike_at_the_start`]. Kept rather than the pane's width,
    /// so dragging the pane's edge rebuilds the list only as a name changes
    /// how it is shortened.
    names_alike: NamesAlike,
    projects: ProjectsProp,
}

#[derive(Debug, Clone)]
struct NamesAlike(std::sync::Arc<BTreeSet<ProjectId>>);

impl PartialEq for NamesAlike {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0) || *self.0 == *other.0
    }
}

impl Eq for NamesAlike {}

impl NamesAlike {
    fn empty() -> Self {
        Self(std::sync::Arc::new(BTreeSet::new()))
    }

    fn contains(&self, id: &ProjectId) -> bool {
        self.0.contains(id)
    }

    fn cached(projects: &SharedRevisioned<Vec<SidebarProject>>, width: f32) -> Self {
        let shown = names_shown_width(width);
        let revision = SharedRevisioned::revision(projects);
        thread_local! {
            static CACHE: std::cell::RefCell<Option<(u64, usize, std::sync::Arc<BTreeSet<ProjectId>>)>> =
                const { std::cell::RefCell::new(None) };
        }
        CACHE.with(|cache| {
            let mut slot = cache.borrow_mut();
            if let Some((cached_rev, cached_shown, set)) = slot.as_ref()
                && *cached_rev == revision
                && *cached_shown == shown
            {
                return Self(std::sync::Arc::clone(set));
            }
            let set = std::sync::Arc::new(names_alike_at_the_start(projects, width));
            *slot = Some((revision, shown, std::sync::Arc::clone(&set)));
            Self(set)
        })
    }
}

impl SidebarProjectsProps {
    pub(super) fn capture(
        model: &SidebarModel,
        state: &SidebarState,
        compact: bool,
        modal_open: bool,
    ) -> Self {
        Self {
            compact,
            modal_open,
            bots_needing_attention: model
                .bots
                .iter()
                .any(|bot| bot.project.is_none() && bot.needs_attention()),
            drawn_followed_card: state.drawn_followed_card(),
            device: model.device.clone(),
            beside_start_page: model.beside_start_page,
            steward_queue: model.steward_queue,
            first_project: if model.has_project_rows() {
                SidebarDataState::Ready
            } else {
                model.first_project_state().clone()
            },
            nav: FastEq(state.nav.clone()),
            unavailable_projects: FastEq(model.unavailable_projects.clone()),
            other_folders: FastEq(model.other_folders.clone()),
            project_ranks: FastEq(model.project_ranks.clone()),
            external_editors: FastEq(model.external_editors.clone()),
            names_alike: NamesAlike::empty(),
            projects: ProjectsProp {
                projects: model.projects.clone(),
                checkout_status: compact || state.nav.default_worktree_display().shows_checkouts(),
            },
        }
    }

    /// Shortens the names of the projects in a list `width` wide so they
    /// read apart. The rail draws no names.
    fn with_width(mut self, width: f32) -> Self {
        if !self.compact {
            self.names_alike = NamesAlike::cached(&self.projects.projects, width);
        }
        self
    }

    fn project_menus(&self) -> ProjectMenus<'_> {
        ProjectMenus {
            editors: &self.external_editors,
            device: self.device.as_deref(),
            primary: false,
            unreadable: false,
            selected_undeletable: 0,
            known_pull_request: false,
            unborn: false,
            steward: self.steward_queue,
            pull_requests: None,
            fold: None,
        }
    }

    fn interleave_unavailable<'a, P>(
        &self,
        projects: impl IntoIterator<Item = P>,
        repository: impl Fn(&P) -> &Path,
        unavailable: Vec<&'a UnavailableProject>,
    ) -> Vec<ListedRow<'a, P>> {
        interleave_unavailable(&self.project_ranks, projects, repository, unavailable)
    }
}

/// The pane's top-left corner is the window's, so the pane draws it as the
/// window does and leaves room for anything the system draws over it.
pub fn view_in_window<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    mode: SidebarMode,
    persisted_width: f32,
    modal_open: bool,
    shortcuts: &crate::settings::KeyboardShortcuts,
    corner: WindowCorner,
) -> Element<'a, SidebarAction> {
    view_inner(
        model,
        state,
        mode,
        persisted_width,
        modal_open,
        shortcuts,
        corner,
    )
}

/// How the window draws the corner the pane shares with it.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct WindowCorner {
    /// The window draws rounded corners, as a floating window does and a
    /// maximized or tiled one does not.
    pub rounded: bool,
    /// The system's window controls over the corner, as macOS's traffic
    /// lights are.
    pub controls: Option<WindowControls>,
}

/// The region the system's window controls take in a top corner of the
/// window, measured from that corner and including their margin to whatever
/// follows them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowControls {
    pub width: f32,
    pub height: f32,
    pub edge: WindowControlsEdge,
}

/// The top corner holding the window controls: the leading one, beside this
/// pane, unless a right-to-left system puts them at the trailing one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowControlsEdge {
    Leading,
    Trailing,
}

pub(super) fn view_inner<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    mode: SidebarMode,
    persisted_width: f32,
    modal_open: bool,
    shortcuts: &crate::settings::KeyboardShortcuts,
    corner: WindowCorner,
) -> Element<'a, SidebarAction> {
    let compact = mode == SidebarMode::Compact;
    let width = effective_width(mode, persisted_width);
    let loading = matches!(&model.data_state, SidebarDataState::Loading);
    let header_loading = loading && model.has_project_rows();
    let mut content = widget::column::with_capacity(7)
        .push(
            widget::container(utilities(
                compact,
                width,
                modal_open,
                shortcuts,
                corner
                    .controls
                    .filter(|controls| controls.edge == WindowControlsEdge::Leading),
            ))
            .padding([0.0, space::XS]),
        )
        // The window's header ends in the same line.
        .push(design::chrome_horizontal_rule());

    if state.nav.bot_mode {
        content = content.push(
            widget::container(bots::bot_mode_header(
                &model.bots,
                &model.bot_list,
                &state.nav,
                compact,
                modal_open,
            ))
            .padding([0.0, space::XS]),
        );
        if !compact && state.nav.bot_search_open {
            content = content.push(
                widget::container(bots::bot_mode_search(
                    &model.bots,
                    &model.bot_list,
                    state,
                    modal_open,
                ))
                .class(theme::Container::Primary)
                .padding(design::with_vertical_rail(Padding::from([
                    space::S,
                    ROW_GUTTER,
                ]))),
            );
        }
        content = content.push(bots::bot_mode_list(
            &model.bots,
            &model.bot_list,
            &state.nav,
            compact,
            modal_open,
        ));
    } else {
        // Keep a stable child slot above Projects so hiding the Bots section
        // during search/attention never shifts the search input's widget index
        // and drops what is typed next. A column leaves out a child of fixed
        // zero size, so the empty slot shrinks to nothing instead.
        let bots_slot: Element<'_, SidebarAction> = match bots::section(
            &model.bots,
            &state.nav,
            state.automation_attention,
            compact,
            modal_open,
        ) {
            Some(bots_section) => widget::container(bots_section)
                .padding(if compact {
                    Padding::from([space::XS, 0.0])
                } else {
                    design::with_vertical_rail(Padding::from([space::XS, space::XS]))
                })
                .width(Length::Fill)
                .into(),
            None => cosmic::iced::widget::Space::new().into(),
        };
        content = content.push(bots_slot);
        content = content.push(
            widget::container(header(
                model,
                state,
                compact,
                header_loading,
                modal_open,
                shortcuts,
            ))
            .padding([0.0, space::XS]),
        );

        if !compact && state.nav.controls_expanded && search_is_reachable(model, mode) {
            content = content.push(
                widget::container(search(state, modal_open))
                    .class(theme::Container::Primary)
                    // The field's edges are the rows' highlight edges below
                    // it, which keep the scrollbar's rail at their end.
                    .padding(design::with_vertical_rail(Padding::from([
                        space::S,
                        ROW_GUTTER,
                    ]))),
            );
        }

        // Rows hold still while the pointer rests on the list (including the
        // pinned Attention decision bar above it); see `ListHold`.
        let project_area: Element<'a, SidebarAction> = widget::container(
            // Panes outside every project are listed whatever became of opening a
            // first one.
            if !model.other_folders.is_empty()
                || model.has_project_rows()
                    && !matches!(model.data_state, SidebarDataState::Error(_))
            {
                crate::retained_subtree::view_pure(
                    SidebarProjectsProps::capture(model, state, compact, modal_open)
                        .with_width(width),
                    build_project_list,
                )
            } else {
                body(model, state, compact, modal_open)
            },
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .into();
        let bar = state.decision_bar();
        let list_region: Element<'a, SidebarAction> = if bar.shown() {
            widget::column::with_children(vec![
                // Down goes on to the rows, as it does from the search field.
                crate::interaction::focused_unclaimed_key(
                    decision_strip(state.decisions, bar, compact, modal_open),
                    |event| {
                        crate::interaction::is_plain_down(event)
                            .then_some(SidebarAction::FocusFirstSearchResult)
                    },
                ),
                project_area,
            ])
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
        } else {
            project_area
        };
        content = content.push(crate::interaction::hover_region(
            list_region,
            state.list_held(),
            SidebarAction::ListHover,
        ));
    }
    content = content.width(Length::Fill).height(Length::Fill);

    // The search field answers its own Escape. From any other control here,
    // Escape clears the Bot Mode filter first, then exits Bot Mode or closes
    // the search field.
    let search_open = !compact && !modal_open && state.nav.controls_expanded;
    let bot_mode_open = !modal_open && state.nav.bot_mode;
    let bot_query_non_empty = bot_mode_open && !state.nav.bot_query.is_empty();
    let bot_search_open = bot_mode_open && !compact && state.nav.bot_search_open;
    design::docked_primary_layer(
        crate::interaction::layer(
            crate::interaction::focused_unclaimed_key(
                widget::container(content)
                    .width(Length::Fill)
                    .height(Length::Fill),
                move |event| {
                    if !crate::interaction::is_plain_escape(event) {
                        return None;
                    }
                    if bot_query_non_empty {
                        Some(SidebarAction::BotSearchChanged(String::new()))
                    } else if bot_search_open {
                        Some(SidebarAction::Bots(BotsAction::ToggleSearch))
                    } else if bot_mode_open {
                        Some(SidebarAction::ExitBotMode)
                    } else if search_open {
                        Some(SidebarAction::ToggleControls)
                    } else {
                        None
                    }
                },
            ),
            // The pane's fill sets it apart from the content, as the
            // inspector's does, so its edge draws no rule at rest.
            widget::container(resize_handle(
                clamp_expanded_width(persisted_width),
                compact,
                modal_open,
            ))
            .align_x(Alignment::End)
            .width(Length::Fill)
            .height(Length::Fill)
            .into(),
        ),
        corner.rounded,
    )
    .width(Length::Fixed(width))
    .height(Length::Fill)
    .into()
}

/// One of the strip's two ways on: what it leads to, how many there are, and
/// what it says while there is nothing left to go to.
struct StripStep {
    glyph: StripGlyph,
    label: &'static str,
    count: usize,
    /// Names the control for assistive technology.
    name: String,
    tip: &'static str,
    action: SidebarAction,
    id: Id,
}

#[derive(Clone, Copy)]
enum StripGlyph {
    /// The mark the rows it leads to show.
    Mark(AttentionState),
    Icon(Icon),
}

impl StripStep {
    fn decision(decisions: DecisionSummary) -> Self {
        let step = |glyph, label, count, name, tip| Self {
            glyph,
            label,
            count,
            name,
            tip,
            action: SidebarAction::NextDecision,
            id: stable_id("next-decision"),
        };
        if decisions.pending > 0 {
            step(
                StripGlyph::Mark(AttentionState::Waiting),
                "Next decision",
                decisions.pending,
                format!("Next decision, {} waiting for you", decisions.pending),
                "Open the next agent waiting for you",
            )
        } else if decisions.needs_refresh > 0 {
            step(
                StripGlyph::Icon(Icon::Refresh),
                "Refresh decisions",
                decisions.needs_refresh,
                format!(
                    "Refresh decisions, {} disconnected",
                    decisions.needs_refresh
                ),
                "Reconnect the next chat that was waiting for you",
            )
        } else {
            step(
                StripGlyph::Icon(Icon::Check),
                "No pending decisions",
                0,
                "No pending decisions".to_owned(),
                "Nothing is waiting for you",
            )
        }
    }

    fn failed(count: usize) -> Self {
        Self {
            glyph: if count > 0 {
                StripGlyph::Mark(AttentionState::Failed)
            } else {
                StripGlyph::Icon(Icon::Check)
            },
            label: if count > 0 {
                "Next failed"
            } else {
                "No failed chats"
            },
            count,
            name: if count > 0 {
                format!("Next failed chat, {count} failed")
            } else {
                "No failed chats".to_owned()
            },
            tip: if count > 0 {
                "Open the next chat that failed"
            } else {
                "No chat has failed"
            },
            action: SidebarAction::NextFailed,
            id: stable_id("next-failed"),
        }
    }

    fn glyph(&self, size: u16) -> Element<'static, SidebarAction> {
        match self.glyph {
            StripGlyph::Mark(state) => attention_mark(state, size),
            StripGlyph::Icon(icon) => widget::icon(icon.handle()).size(size).into(),
        }
    }

    /// The step as one of the list's rows: its glyph and label on their
    /// columns, and the count where a row's own mark goes.
    fn row(self, modal_open: bool) -> Element<'static, SidebarAction> {
        let grid = RowGrid::child(false);
        let count = (self.count > 0).then(|| design::caption(rail::count_label(self.count)).into());
        let content = grid.content(
            self.glyph(ROW_ICON_SIZE),
            Some(crate::ui_controls::row_label(self.label)),
            count,
        );
        crate::interaction::tooltip(
            grid.control(content, false)
                .id(self.id)
                .name(self.name)
                .on_press_maybe(
                    (self.count > 0)
                        .then_some(self.action)
                        .and_then(|action| gated(action, modal_open)),
                ),
            self.tip,
        )
    }

    /// The step in the rail, which has room for its glyph and count.
    fn tile(self, modal_open: bool) -> Element<'static, SidebarAction> {
        let badges = if self.count > 0 {
            rail::Badges::count(self.count)
        } else {
            rail::Badges::default()
        };
        crate::interaction::tooltip(
            rail::control(rail::cell(self.glyph(ROW_ICON_SIZE), badges), false, false)
                .id(self.id)
                .name(self.name)
                .on_press_maybe(
                    (self.count > 0)
                        .then_some(self.action)
                        .and_then(|action| gated(action, modal_open)),
                ),
            self.tip,
        )
    }
}

/// The strip above the list, in every filter: the way to the next agent
/// waiting for the user, and to the next chat that failed. `bar` says which
/// it lays out. A part the pointer keeps in place after its last one went
/// says so and takes no press.
fn decision_strip(
    decisions: DecisionSummary,
    bar: HeldDecisionBar,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let decision = bar.decisions.then(|| StripStep::decision(decisions));
    let failed = bar.failed.then(|| StripStep::failed(decisions.failed));
    if compact {
        return widget::container(
            widget::column::with_children(
                decision
                    .into_iter()
                    .chain(failed)
                    .map(|step| step.tile(modal_open))
                    .collect::<Vec<_>>(),
            )
            .align_x(Alignment::Center),
        )
        .center_x(Length::Fill)
        .padding([space::XS, 0.0])
        .into();
    }
    // Something waiting comes first.
    let mut rows = widget::column::with_children(
        decision
            .into_iter()
            .chain(failed)
            .map(|step| step.row(modal_open))
            .collect::<Vec<_>>(),
    )
    .width(Length::Fill);
    if bar.has_caption {
        rows = rows.push(
            widget::container(design::caption(if decisions.needs_refresh == 0 {
                "All decisions current".to_owned()
            } else if decisions.pending > 0 {
                format!("{} disconnected, refresh needed", decisions.needs_refresh)
            } else {
                "Connection lost, so these may have changed".to_owned()
            }))
            // On the rows' label column.
            .padding(Padding::ZERO.left(ROW_GUTTER + design::list::TEXT_INDENT)),
        );
    }
    widget::container(rows)
        .class(theme::Container::Primary)
        .padding(design::with_vertical_rail(Padding::from([
            space::XS,
            ROW_GUTTER,
        ])))
        .width(Length::Fill)
        .into()
}

pub(super) fn header<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    compact: bool,
    loading: bool,
    modal_open: bool,
    shortcuts: &crate::settings::KeyboardShortcuts,
) -> Element<'a, SidebarAction> {
    let mut actions: Vec<Element<'a, SidebarAction>> = Vec::with_capacity(5);
    if model.has_filtered_rows() {
        let attention = state.nav.filter == SidebarFilter::Attention;
        // What the strip would show, had the pointer over the list not kept
        // it from moving the rows.
        let held_back = state.decisions_held_back();
        actions.push(crate::ui_controls::counted(
            crate::ui_controls::icon_button(
                Icon::Attention,
                // One chord turns the filter on and off, so it shows with
                // either name.
                crate::workspace_widget::shortcut_tooltip_named(
                    crate::workspace_widget::GlobalShortcut::FilterAttention,
                    shortcuts,
                    if attention {
                        "Show all projects"
                    } else {
                        "Show projects needing attention"
                    },
                ),
            )
            .name(if held_back == 0 {
                "Show projects needing attention".to_owned()
            } else {
                format!("Show projects needing attention, {held_back} new")
            })
            .pressed(attention)
            .id(attention_filter_focus_id())
            .on_press_maybe(gated(
                SidebarAction::SetFilter(if attention {
                    SidebarFilter::All
                } else {
                    SidebarFilter::Attention
                }),
                modal_open,
            )),
            held_back,
        ));
        if !state.nav.checkouts_withheld && !model.projects.is_empty() {
            actions.push(checkouts_toggle(state, modal_open, shortcuts));
        }
    }
    if model.has_rows() {
        let selected = search_toggle_lit(state);
        let search_button: Element<'a, SidebarAction> = crate::ui_controls::icon_button(
            Icon::Search,
            // Closing the controls also ends the search, so say so.
            if state.nav.controls_expanded && state.has_search_query() {
                crate::interaction::TipBody::from("Close and clear search")
            } else {
                crate::workspace_widget::shortcut_tooltip(
                    crate::workspace_widget::GlobalShortcut::FocusProjectSearch,
                    shortcuts,
                )
                .into()
            },
        )
        .name("Search projects")
        .pressed(selected)
        .id(search_toggle_focus_id())
        .on_press_maybe(gated(SidebarAction::ToggleControls, modal_open))
        .into();
        if compact {
            actions.push(crate::ui_controls::popover(
                search_button,
                (state.nav.controls_expanded && !modal_open).then(|| {
                    crate::input_trace::sidebar_popover(
                        widget::container(search(state, false)).width(DEFAULT_EXPANDED_WIDTH),
                    )
                }),
                widget::popover::Position::Point(cosmic::iced::Point::new(COMPACT_WIDTH, 0.0)),
                // Escape hides it as the toggle does, back on the toggle.
                crate::ui_controls::Close::new(
                    SidebarAction::CloseControls,
                    search_toggle_focus_id(),
                    |_| SidebarAction::ToggleControls,
                ),
            ));
        } else {
            actions.push(search_button);
        }
    }
    actions.push(icon_action(
        Icon::Plus,
        crate::workspace_widget::shortcut_tooltip(
            crate::workspace_widget::GlobalShortcut::OpenProject,
            shortcuts,
        ),
        gated(SidebarAction::OpenRepositoryPicker, modal_open),
        stable_id("open-repository"),
    ));
    if compact {
        return window_gestures(
            widget::column::with_children(actions)
                .align_x(Alignment::Center)
                .padding([space::XS, 0.0])
                .spacing(space::XS)
                .width(Length::Fill),
        );
    }

    let mut children: Vec<Element<'a, SidebarAction>> = Vec::with_capacity(7);
    // The controls keep their places in a narrow pane, and the title, whose
    // rows say as much, gives way to them.
    children.push(
        widget::container(crate::ui_controls::FadeText::heading("Projects").least(44.0))
            .width(Length::Fill)
            .into(),
    );
    if loading {
        children.push(crate::ui_controls::activity_spinner(
            f32::from(ROW_ICON_SIZE),
            design::muted_icon_color,
        ));
    }
    children.extend(actions);

    let header = widget::row::with_children(children)
        .align_y(Alignment::Center)
        .spacing(space::XXS)
        .padding([0.0, space::XS])
        .height(Length::Fixed(HEADER_HEIGHT))
        .width(Length::Fill);
    window_gestures(header)
}

pub fn checkouts_toggle_focus_id() -> Id {
    stable_id("sidebar.checkouts")
}

/// The checkouts toggle's accessible name, whatever its state.
const CHECKOUTS_TOGGLE_NAME: &str = "Show worktrees";

/// Shows or hides every project's checkouts, which start hidden. It is lit
/// and pressed while they show, like any toggle that turns something on;
/// its name stays fixed and the tooltip says what a press does. Hiding them
/// by default overrides each project's own mode, so showing them is said to
/// apply in every project, as the project menu says it.
///
/// Only the All view lists checkouts: Attention names panes instead. The
/// setting persists, so the toggle stays live elsewhere and its tooltip
/// names the view it changes.
fn checkouts_toggle(
    state: &SidebarState,
    modal_open: bool,
    shortcuts: &crate::settings::KeyboardShortcuts,
) -> Element<'static, SidebarAction> {
    let shown = state.nav.sidebar_worktrees.shows_checkouts();
    crate::ui_controls::icon_button(
        worktree_icon(),
        crate::workspace_widget::shortcut_tooltip_named(
            crate::workspace_widget::GlobalShortcut::ToggleCheckouts,
            shortcuts,
            checkouts_toggle_tooltip(state),
        ),
    )
    .name(CHECKOUTS_TOGGLE_NAME)
    .pressed(shown)
    .id(checkouts_toggle_focus_id())
    .on_press_maybe(gated(SidebarAction::ToggleCheckouts, modal_open))
    .into()
}

/// What pressing the checkouts toggle does, in the view it changes.
pub(super) fn checkouts_toggle_tooltip(state: &SidebarState) -> &'static str {
    let shown = state.nav.sidebar_worktrees.shows_checkouts();
    match (shown, state.nav.filter == SidebarFilter::All) {
        (false, true) => "Show worktrees in every project",
        (true, true) => "Hide worktrees",
        (false, false) => "Show worktrees in the All view",
        (true, false) => "Hide worktrees in the All view",
    }
}

/// The search toggle is lit whenever the controls narrow the list, not only
/// while they show, so an active search can never pass for the full list.
pub(super) fn search_toggle_lit(state: &SidebarState) -> bool {
    state.nav.controls_expanded || state.has_search_query()
}

/// The pane's top strip is part of the titlebar.
///
/// The window is undecorated, so every strip of chrome along the top edge owes
/// the user drag, double-click-maximize and the window menu - `native_header`
/// attaches all three beside this pane, and the compact rail is as much of a
/// titlebar as the expanded header is. These stay live while a dialog is up:
/// moving or maximizing the window is not a pane command, and [`gated`]'s
/// reasoning - that a command the application refuses must not report itself
/// enabled - does not reach them.
pub(super) fn window_gestures<'a>(
    content: impl Into<Element<'a, SidebarAction>>,
) -> Element<'a, SidebarAction> {
    widget::mouse_area(content)
        .on_drag(SidebarAction::DragWindow)
        .on_double_press(SidebarAction::MaximizeWindow)
        .on_right_press(SidebarAction::WindowMenu)
        .into()
}

pub fn selected_project<'a>(
    model: &'a SidebarModel,
    state: &SidebarState,
) -> Option<&'a SidebarProject> {
    let project_id = state
        .nav
        .followed_worktree
        .as_ref()
        .map(|key| key.project_id)
        .or_else(|| {
            state.nav.selection.map(|selection| match selection {
                SidebarSelection::Project(project_id)
                | SidebarSelection::Worktree { project_id, .. }
                | SidebarSelection::PullRequest { project_id, .. } => project_id,
            })
        })?;
    model
        .projects
        .iter()
        .find(|project| project.id == project_id)
}

/// Identifies which surface mounts a source-control panel so multiple open
/// inspectors showing the same worktree never claim the same `widget::Id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PanelScope {
    /// Standalone or rail panel, using canonical `sidebar.*` widget IDs.
    #[default]
    Standalone,
    /// A specific pane's inspector, scoping every widget ID to that pane.
    Pane(CardId),
}

impl PanelScope {
    pub(super) fn id(self, canonical: &Id, kind: &str, suffix: impl std::fmt::Display) -> Id {
        match self {
            Self::Standalone => canonical.clone(),
            Self::Pane(card) => Id::new(format!("card.{card}.sidebar.{kind}.{suffix}")),
        }
    }

    pub(super) fn entity(self, kind: &str, suffix: impl std::fmt::Display) -> Id {
        match self {
            Self::Standalone => entity_id(kind, suffix),
            Self::Pane(card) => Id::new(format!("card.{card}.sidebar.{kind}.{suffix}")),
        }
    }
}

pub fn files_scroll_id(key: &ActiveWorktreeKey) -> Id {
    files_scroll_id_for(PanelScope::Standalone, key)
}

pub fn files_scroll_id_for(scope: PanelScope, key: &ActiveWorktreeKey) -> Id {
    scope.entity("panel.files.scroll", key.worktree_id)
}

/// The Files view at its natural height in the inspector's card, from its
/// filter down to its last row, which the card scrolls as a whole.
pub fn files_block_id(key: &ActiveWorktreeKey) -> Id {
    files_block_id_for(PanelScope::Standalone, key)
}

pub fn files_block_id_for(scope: PanelScope, key: &ActiveWorktreeKey) -> Id {
    scope.entity("panel.files.block", key.worktree_id)
}

pub fn files_filter_focus_id(key: &ActiveWorktreeKey) -> Id {
    files_filter_focus_id_for(PanelScope::Standalone, key)
}

pub fn files_filter_focus_id_for(scope: PanelScope, key: &ActiveWorktreeKey) -> Id {
    scope.entity("panel.files.query", key.worktree_id)
}

/// The commit box's first field, which a command that goes to it focuses.
pub fn commit_message_focus_id_for(scope: PanelScope, key: &ActiveWorktreeKey) -> Id {
    scope.entity("panel.commit.message", key.worktree_id)
}

/// The publish form's remote branch field, which takes focus as the form
/// opens.
pub fn publish_branch_focus_id(key: &ActiveWorktreeKey) -> Id {
    publish_branch_focus_id_for(PanelScope::Standalone, key)
}

/// The header's Push, or Publish while the branch has no upstream.
pub fn push_focus_id(scope: PanelScope, key: &ActiveWorktreeKey) -> Id {
    scope.entity("panel.push", key.worktree_id)
}

/// The header's Pull, or Fetch where it has no menu.
pub fn pull_focus_id(scope: PanelScope, key: &ActiveWorktreeKey) -> Id {
    scope.entity("panel.pull", key.worktree_id)
}

/// The control that takes the keyboard when the panel asks how to pull:
/// Rebase, or Merge while uncommitted changes rule rebasing out.
pub fn pull_choice_focus_id(scope: PanelScope, source: &SourceControlModel) -> Id {
    let how = if source.has_tracked_changes() {
        PullHow::Merge
    } else {
        PullHow::Rebase
    };
    pull_how_focus_id(scope, &source.key, how)
}

pub(super) fn pull_how_focus_id(scope: PanelScope, key: &ActiveWorktreeKey, how: PullHow) -> Id {
    let name = match how {
        PullHow::Merge => "panel.pull.merge",
        PullHow::Rebase | PullHow::FastForward => "panel.pull.rebase",
    };
    scope.entity(name, key.worktree_id)
}

pub fn publish_branch_focus_id_for(scope: PanelScope, key: &ActiveWorktreeKey) -> Id {
    scope.entity("panel.publish.branch", key.worktree_id)
}

/// The pane's first row, which on macOS shares the window's top-left corner
/// with the traffic lights: the expanded row starts after them, and the
/// rail, too narrow for them, starts below them. A pane `width` wide with no
/// room for the row beside them keeps only the pane's toggle there.
pub(super) fn utilities<'a>(
    compact: bool,
    width: f32,
    modal_open: bool,
    shortcuts: &crate::settings::KeyboardShortcuts,
    controls: Option<WindowControls>,
) -> Element<'a, SidebarAction> {
    // The container around this row and the row itself each pad by XS.
    let inset = |extent: f32, padding: f32| (extent - padding).max(0.0);
    let toggle = crate::ui_controls::icon_button(
        Icon::Sidebar,
        crate::workspace_widget::shortcut_tooltip_named(
            crate::workspace_widget::GlobalShortcut::ToggleProjects,
            shortcuts,
            // The rail is what is left of it.
            if compact {
                "Show Projects sidebar"
            } else {
                "Hide Projects sidebar"
            },
        ),
    )
    .on_press_maybe(gated(SidebarAction::ToggleProjects, modal_open))
    .id(Id::new("command.toggle-projects"))
    .into();
    let settings = settings_control(modal_open, Some(shortcuts));
    if compact {
        let children: Vec<Element<'a, SidebarAction>> = vec![toggle, settings];
        let rail = widget::column::with_children(children)
            .align_x(Alignment::Center)
            .spacing(space::XS)
            .padding(space::XS)
            .width(Length::Fill);
        return match controls {
            Some(controls) => widget::column::with_children(vec![
                window_gestures(
                    cosmic::iced::widget::Space::new()
                        .width(Length::Fill)
                        .height(inset(controls.height, space::XS)),
                ),
                rail.into(),
            ])
            .into(),
            None => rail.into(),
        };
    }
    let row = |children: Vec<Element<'a, SidebarAction>>| {
        widget::row::with_children(children)
            .align_y(Alignment::Center)
            .spacing(space::XXS)
            .padding([0.0, space::XS])
            .height(Length::Fixed(HEADER_HEIGHT))
            .width(Length::Fill)
    };
    let fill = || -> Element<'a, SidebarAction> {
        cosmic::iced::widget::Space::new()
            .width(Length::Fill)
            .into()
    };
    // Two controls and the gaps about them, past the window's own.
    let beside = 2.0 * design::PRIMARY_CONTROL_SIZE + 3.0 * space::XXS + 2.0 * space::XS;
    if let Some(controls) = controls
        && width < controls.width + beside
    {
        return window_gestures(
            widget::column::with_children(vec![
                row(vec![fill(), toggle]).into(),
                row(vec![settings]).into(),
            ])
            .width(Length::Fill),
        );
    }
    // The row's spacing also follows the space kept for the controls.
    let leading = controls.map(|controls| {
        cosmic::iced::widget::Space::new()
            .width(inset(controls.width, 2.0 * space::XS + space::XXS))
            .into()
    });
    window_gestures(row(leading
        .into_iter()
        .chain([settings, fill(), toggle])
        .collect()))
}

fn settings_control<'a>(
    modal_open: bool,
    shortcuts: Option<&crate::settings::KeyboardShortcuts>,
) -> Element<'a, SidebarAction> {
    let label = shortcuts.map_or_else(
        || crate::interaction::TipBody::from("Settings"),
        |shortcuts| {
            crate::workspace_widget::shortcut_tooltip_named(
                crate::workspace_widget::GlobalShortcut::OpenSettings,
                shortcuts,
                "Settings",
            )
            .into()
        },
    );
    crate::ui_controls::icon_button(Icon::Settings, label)
        .on_press_maybe(gated(SidebarAction::OpenSettings, modal_open))
        .id(stable_id("settings"))
        .into()
}

// The standalone editor still mounts it below its file pane.
pub(super) fn footer<'a>(modal_open: bool) -> Element<'a, SidebarAction> {
    widget::row::with_children(vec![settings_control(modal_open, None)])
        .align_y(Alignment::Center)
        .padding(space::XS)
        .width(Length::Fill)
        .into()
}

/// The project filter input.
///
/// A text input with no `on_input` is disabled, which is what standing it down
/// means here: the pane keeps the focus it held when the dialog opened, so a
/// keystroke the overlay does not consume would otherwise still be typed into
/// this box.
pub(super) fn search<'a>(state: &'a SidebarState, modal_open: bool) -> Element<'a, SidebarAction> {
    let width = Length::Fill;
    let mut input = crate::ui_controls::field::search("Search projects", &state.nav.query)
        // The rows' inset rather than the list grid's, so the field's
        // placeholder starts on the rows' label column. COSMIC keeps 8px
        // between a field's glyph and its text, where the rows keep 4px
        // after a wider icon column, so the glyph's centre sits 2px
        // before the row icons' centres; the text lines up exactly.
        .padding([crate::ui_controls::field::INSET_Y, ROW_GUTTER])
        .width(width);
    if !modal_open {
        input = input
            .on_input(SidebarAction::SearchChanged)
            .on_submit(|_| SidebarAction::OpenFirstSearchResult);
        if !state.nav.query.is_empty() {
            input = input.trailing_icon(crate::ui_controls::field::clear(
                SidebarAction::SearchChanged(String::new()),
            ));
        }
    }
    RowInteraction::search(input.id(search_focus_id()).into(), !modal_open)
}

pub(super) fn body<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    compact: bool,
    modal_open: bool,
) -> Element<'a, SidebarAction> {
    let middle = |state: Element<'static, SidebarAction>| -> Element<'a, SidebarAction> {
        widget::container(state).center(Length::Fill).into()
    };
    match model.first_project_state() {
        SidebarDataState::Loading => middle(loading()),
        SidebarDataState::Error(message) => middle(error(message, compact, modal_open)),
        SidebarDataState::Ready => build_project_list(&SidebarProjectsProps::capture(
            model, state, compact, modal_open,
        )),
    }
}

/// The scrollable project list. `responsive` is avoided here because it does
/// not forward child accessibility nodes, and every row in this list is a
/// named a11y target.
///
/// Pure function taking only [`SidebarProjectsProps`] so
/// [`crate::retained_subtree::view_pure`] enforces at compile time that every
/// state read here participates in cache invalidation.
pub(super) fn build_project_list(props: &SidebarProjectsProps) -> Element<'static, SidebarAction> {
    let nav = &props.nav;
    let compact = props.compact;
    let modal_open = props.modal_open;
    let mut projects = filtered_projects(
        &props.projects.projects,
        props.project_menus(),
        nav,
        props.drawn_followed_card,
        compact,
    );
    for project in &mut projects {
        if props.names_alike.contains(&project.project.id) {
            project.name_edge = crate::ui_controls::FadeEdge::Start;
        }
    }
    let query = project_filter_query(nav, compact);
    let prepared = (!query.is_empty()).then(|| crate::search_match::PreparedQuery::new(&query));
    let unavailable = props
        .unavailable_projects
        .iter()
        .filter(|project| {
            prepared.as_ref().is_none_or(|prepared| {
                prepared.score(&fold(&project.name)).is_some()
                    || prepared
                        .score(&fold(&project.repository.to_string_lossy()))
                        .is_some()
            })
        })
        .collect::<Vec<_>>();
    let other_folders = other_folder_rows(&props.other_folders, nav, compact);
    let in_progress =
        in_progress_rows(&props.projects.projects, &props.other_folders, nav, compact);
    let in_progress = (!in_progress.is_empty()).then(|| {
        in_progress_section(
            &in_progress,
            nav,
            &props.names_alike.0,
            props.drawn_followed_card,
            compact,
            modal_open,
        )
    });
    let sticky_viewport = row_interaction::StickyViewport::default();
    // Search results are revealed while their input is available, including
    // the compact popover. Otherwise preserve explicit project collapses.
    let searching = (!compact || nav.controls_expanded) && !nav.query.trim().is_empty();
    // A search lists projects by how well they match, which no move changes.
    let reorderable = !compact && !searching;
    let movable = reorderable && projects.len() > 1;
    for project in &mut projects {
        project.movable = movable;
    }
    // A search or a filter with no match has its own way back, which how the
    // first project stands must not take the place of.
    let whole_list = !searching && nav.filter == SidebarFilter::All;
    let without_projects = || match &props.first_project {
        SidebarDataState::Loading if whole_list => loading(),
        SidebarDataState::Error(message) if whole_list => error(message, compact, modal_open),
        _ => empty(
            nav,
            compact,
            modal_open,
            props.beside_start_page,
            props.bots_needing_attention,
        ),
    };
    if projects.is_empty() && unavailable.is_empty() && other_folders.is_empty() {
        return project_scroll(
            match in_progress {
                Some(in_progress) => {
                    let in_progress = widget::container(in_progress)
                        .padding(RowGrid::list_padding(compact))
                        .width(Length::Fill)
                        .into();
                    if searching {
                        // The search matched, just nothing that needs the user:
                        // "No matches" above the matches would contradict them.
                        in_progress
                    } else {
                        // Nothing needs the user, though agents are still at work.
                        widget::column::with_children(vec![without_projects(), in_progress]).into()
                    }
                }
                None => without_projects(),
            },
            nav.filter,
            sticky_viewport,
        );
    }

    let selection = nav.drawn_selection();
    let rows = projects.len() + unavailable.len();
    let mut column =
        widget::column::with_capacity(rows).spacing(if compact { space::XS } else { space::S });
    let mut ids = Vec::with_capacity(rows);
    // Once a project is read again, its Try again hands on to its heading.
    let read_again = projects
        .iter()
        .map(|project| {
            let chrome = &project.project.chrome;
            let failed = !compact && project.project.read_failure().is_some();
            (
                failed.then(|| chrome.retry_id.clone()),
                chrome.open_id.clone(),
            )
        })
        .collect();
    let rows = if query.is_empty() {
        props.interleave_unavailable(
            &projects,
            |project| &project.project.repository,
            unavailable,
        )
    } else {
        // Search results follow their score; ranks would scatter the
        // unavailable matches among them, so they follow the rest.
        projects
            .iter()
            .map(ListedRow::Project)
            .chain(unavailable.into_iter().map(ListedRow::Unavailable))
            .collect()
    };
    let list = (searching && !compact).then(|| Rc::new(props.clone()));
    let mut top = RowGrid::list_padding(compact).top;
    for row in rows {
        match row {
            ListedRow::Project(project) => {
                let project_id = project.project.id;
                column = column.push(project_view(
                    project,
                    searching || !nav.collapsed_projects.contains(&project_id),
                    compact,
                    selection,
                    modal_open,
                    sticky_viewport.clone(),
                    list.as_ref().map(|props| FoundIn { props, top }),
                ));
                ids.push(Some(project_id));
                let members = project.channels.len()
                    + project.worktrees.len()
                    + project.cards.len()
                    + project.bots.len();
                top += PROJECT_HEADER_HEIGHT + members as f32 * WORKTREE_ROW_HEIGHT + space::S;
            }
            ListedRow::Unavailable(row) => {
                column = column.push(unavailable_project(
                    row,
                    nav,
                    compact,
                    modal_open,
                    sticky_viewport.clone(),
                ));
                ids.push(None);
            }
        }
    }

    let mut column = if ids.is_empty() {
        // A pane outside every project leaves a first folder still to open. A
        // filter or a search leaves no such gap: it found these panes.
        whole_list.then(without_projects)
    } else {
        let all = &props.projects.projects;
        let beyond = projects
            .last()
            .and_then(|last| all.iter().position(|entry| entry.id == last.project.id))
            .and_then(|last| all.get(last + 1))
            .map(|entry| entry.id);
        Some(RowInteraction::projects(
            column.into(),
            ids,
            beyond,
            !modal_open && reorderable,
            sticky_viewport.clone(),
        ))
    };
    if !other_folders.is_empty() {
        let section = other_folders_section(
            &other_folders,
            nav,
            props.drawn_followed_card,
            compact,
            modal_open,
        );
        column = Some(
            widget::column::with_children(column.into_iter().chain([section]).collect::<Vec<_>>())
                .spacing(if compact { space::XS } else { space::S })
                .into(),
        );
    }
    let mut column = column.expect("a list with no project has other folders");
    // Under the pointer, the control neither comes nor goes: it would move
    // the Working rows below it.
    if nav.list_hold.get().map_or(
        lists_kept_attention_rows(&projects, &other_folders, nav),
        |hold| hold.hide_read,
    ) {
        column =
            widget::column::with_children(vec![column, hide_read_attention(compact, modal_open)])
                .spacing(space::XS)
                .into();
    }
    if let Some(in_progress) = in_progress {
        column = widget::column::with_children(vec![column, in_progress])
            .spacing(if compact { space::XS } else { space::S })
            .into();
    }
    project_scroll(
        widget::container(crate::interaction::focus_fallbacks(column, read_again))
            .padding(RowGrid::list_padding(compact))
            .width(Length::Fill)
            .into(),
        nav.filter,
        sticky_viewport,
    )
}

/// Whether the Attention list holds a row only because it was dealt with
/// there and has not needed attention since.
pub(super) fn lists_kept_attention_rows(
    projects: &[FilteredProject<'_>],
    other_folders: &[&SidebarCard],
    nav: &NavigationListState,
) -> bool {
    other_folders
        .iter()
        .any(|card| nav.card_listing(card) != Listing::Live)
        || projects.iter().any(|project| {
            project
                .channels
                .iter()
                .any(|channel| project.nav.channel_listing(channel) != Listing::Live)
                || project
                    .cards
                    .iter()
                    .any(|card| project.nav.card_listing(card) != Listing::Live)
        })
}

/// The Attention list keeps rows the user dealt with where they were, so
/// working down it never moves it. This is how the user asks for the list
/// without them. It closes the list rather than heading it: appearing above
/// the rows on the first read would push every row down, the very move the
/// kept rows avoid. It names no count: a search or a collapsed project can
/// hide kept rows that hiding still drops.
fn hide_read_attention(compact: bool, modal_open: bool) -> Element<'static, SidebarAction> {
    let action = gated(SidebarAction::HideReadAttention, modal_open);
    let id = stable_id("attention.hide_read");
    if compact {
        return icon_action(Icon::Hide, "Hide handled", action, id);
    }
    widget::container(
        crate::ui_controls::button::quiet("Hide handled")
            .on_press_maybe(action)
            .id(id),
    )
    .padding([space::XS, space::M])
    .width(Length::Fill)
    .into()
}

pub(super) fn project_scroll(
    content: Element<'_, SidebarAction>,
    filter: SidebarFilter,
    viewport: row_interaction::StickyViewport,
) -> Element<'_, SidebarAction> {
    // Rows passing either edge fade into the pane, but while a project
    // header is pinned the top edge is the header's, which fades what passes
    // under it. The fade wraps the filtered scroll, whose direct child must
    // stay the scrollable: it swaps that child's state between filters.
    crate::interaction::overflow_fade_y_under_headers(
        RowInteraction::filtered_scroll(
            widget::scrollable(content)
                .id(stable_id("projects.scroll"))
                .direction(sidebar_scroll_direction())
                .width(Length::Fill)
                .height(Length::Fill)
                .into(),
            filter,
            viewport,
        ),
        pane_fill,
    )
}

/// The fill of a pinned project header, which hides the rows passing under
/// it: opaque even when the pane itself is translucent.
pub(super) fn pinned_header_fill(theme: &cosmic::Theme) -> cosmic::iced::Color {
    cosmic::iced::Color::from(theme.cosmic().primary(false).base)
}

/// The pane's own fill, as [`crate::design::docked_primary`] draws it, which
/// rows passing an edge of the list fade into.
pub(super) fn pane_fill(theme: &cosmic::Theme) -> cosmic::iced::Color {
    cosmic::iced::Color::from(theme.cosmic().primary(theme.transparent).base)
}

pub(super) fn loading() -> Element<'static, SidebarAction> {
    let content = widget::column::with_children(vec![crate::ui_controls::activity_spinner(
        f32::from(STATUS_ICON_SIZE),
        design::accent_color,
    )])
    .align_x(Alignment::Center)
    .spacing(space::S);
    widget::container(content)
        .center_x(Length::Fill)
        .padding(space::M)
        .into()
}

pub(super) fn error(
    message: &str,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let reason = crate::ui_controls::sentence(message);
    // Shown only while there is no project, when `Refresh` asks for a folder.
    if compact {
        return widget::container(
            widget::column::with_children(vec![
                Icon::Warning.handle().icon().size(STATUS_ICON_SIZE).into(),
                icon_action(
                    Icon::OpenFolder,
                    format!("Couldn’t open the folder. {reason} Choose a folder"),
                    gated(SidebarAction::Refresh, modal_open),
                    stable_id("error.retry"),
                ),
            ])
            .spacing(space::S)
            .align_x(Alignment::Center),
        )
        .center_x(Length::Fill)
        .into();
    }
    widget::container(
        widget::column::with_children(vec![
            Icon::Warning.handle().icon().size(STATUS_ICON_SIZE).into(),
            design::heading("Couldn’t open the folder").into(),
            design::caption(reason)
                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                .into(),
            crate::ui_controls::button::secondary("Choose a folder")
                .id(stable_id("error.retry"))
                .on_press_maybe(gated(SidebarAction::Refresh, modal_open))
                .into(),
        ])
        .align_x(Alignment::Center)
        .spacing(space::S),
    )
    .center_x(Length::Fill)
    .padding(space::L)
    .into()
}

const NO_PROJECTS: &str = "Your project folders appear here.";

pub(super) fn empty(
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
    beside_start_page: bool,
    bots_needing_attention: bool,
) -> Element<'static, SidebarAction> {
    let searching = (!compact || nav.controls_expanded) && !nav.query.trim().is_empty();
    let (icon_name, title, detail, action_label, action) = if searching {
        (
            Icon::Search,
            "No matches",
            "Try a different project, branch, or path.",
            "Clear search",
            SidebarAction::SearchChanged(String::new()),
        )
    } else {
        match nav.filter {
            SidebarFilter::All => (
                Icon::OpenFolder,
                NO_PROJECTS,
                "",
                "Open folder",
                SidebarAction::OpenRepositoryPicker,
            ),
            SidebarFilter::Attention if bots_needing_attention => (
                Icon::Check,
                "No projects need attention",
                "Bots needing attention are listed above.",
                "Show all",
                SidebarAction::SetFilter(SidebarFilter::All),
            ),
            SidebarFilter::Attention => (
                Icon::Check,
                "Nothing needs your attention",
                "Unread chats aren't listed here.",
                "Show all",
                SidebarAction::SetFilter(SidebarFilter::All),
            ),
        }
    };
    let first_folder = !searching && nav.filter == SidebarFilter::All;
    if first_folder && beside_start_page {
        // The start page has the button that opens a folder.
        return if compact {
            cosmic::iced::widget::Space::new().into()
        } else {
            no_projects(None)
        };
    }
    if compact {
        return icon_action(
            icon_name,
            if first_folder {
                action_label.to_owned()
            } else {
                format!("{title}. {detail} {action_label}")
            },
            gated(action, modal_open),
            stable_id("empty.action"),
        );
    }
    if first_folder {
        return no_projects(Some(
            crate::ui_controls::button::secondary(action_label)
                .icon(icon_name)
                .width(Length::Fill)
                .on_press_maybe(gated(action, modal_open))
                .id(stable_id("empty.action")),
        ));
    }
    let action_icon = if searching { Icon::Clear } else { Icon::Tree };
    let action_button =
        crate::ui_controls::icon_button(action_icon, format!("{action_label} · {detail}"))
            .on_press_maybe(gated(action, modal_open))
            .id(stable_id("empty.action"));
    widget::container(
        widget::row::with_children(vec![
            design::caption(title).width(Length::Fill).into(),
            action_button.into(),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center),
    )
    .padding(space::M)
    .width(Length::Fill)
    .into()
}

/// What the list says before there is a project, and the button that opens
/// one where nothing beside the list has it.
fn no_projects(
    open: Option<crate::ui_controls::button::Button<'static, SidebarAction>>,
) -> Element<'static, SidebarAction> {
    let mut content = vec![
        design::caption(NO_PROJECTS)
            .class(theme::Text::Custom(design::muted_text))
            .into(),
    ];
    content.extend(open.map(Into::into));
    widget::container(widget::column::with_children(content).spacing(space::S))
        .padding(space::M)
        .width(Length::Fill)
        .into()
}

/// Which of the two grids a navigation row sits on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowKind {
    /// A project header. It owns the group's disclosure and "new …" commands,
    /// so it reserves room for those instead of a live indicator.
    Project,
    /// A row inside a project: a channel, a worktree, or one of the rail's
    /// "new …" actions.
    Child,
}

/// The content grid every sidebar navigation row is laid out on.
///
/// Projects, channels, worktrees and "new …" actions used to be four
/// independent layout paths: one boxed its icon in a fixed slot while the next
/// let a glyph size itself, one reserved its trailing controls while the next
/// pushed a badge only while an agent happened to be working. Adjacent labels
/// therefore started at three different x positions, and a rail row moved
/// sideways whenever a spinner appeared. Every row is built from this type, so
/// the grid can only move as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RowGrid {
    kind: RowKind,
    /// The rail renders one centred glyph per row, with its status pinned to
    /// the glyph's corners; see [`rail`].
    compact: bool,
}

/// One row's content while its slots are being filled.
type RowContent<'a> = widget::Row<'a, SidebarAction, cosmic::Theme, cosmic::Renderer>;

impl RowGrid {
    pub(super) const fn project(compact: bool) -> Self {
        Self {
            kind: RowKind::Project,
            compact,
        }
    }

    pub(super) const fn child(compact: bool) -> Self {
        Self {
            kind: RowKind::Child,
            compact,
        }
    }

    pub(super) fn gutter(self) -> f32 {
        if self.compact { 0.0 } else { ROW_GUTTER }
    }

    fn height(self) -> Length {
        match self.kind {
            RowKind::Project => Length::Fixed(PROJECT_HEADER_HEIGHT),
            RowKind::Child => Length::Fixed(WORKTREE_ROW_HEIGHT),
        }
    }

    /// The scroll viewport's own inset, rail included.
    ///
    /// The rail belongs to the content inside the viewport rather than to a
    /// container around the scrollable: an outer gutter moves the thumb along
    /// with the content and leaves the two touching exactly as before. The
    /// compact rail mirrors the scrollbar's rail on the left, which leaves
    /// exactly [`rail::CELL_WIDTH`] centred in the pane.
    pub(super) fn list_padding(compact: bool) -> Padding {
        design::with_vertical_rail(if compact {
            Padding {
                top: ROW_GUTTER,
                right: 0.0,
                bottom: ROW_GUTTER,
                left: design::SCROLLBAR_GUTTER,
            }
        } else {
            Padding::from(space::XS)
        })
    }

    /// Leading icon slot, then the label across the rest of the row, ended
    /// by the row's one mark while there is one.
    pub(super) fn content<'a>(
        self,
        icon: impl Into<Element<'a, SidebarAction>>,
        label: Option<Element<'a, SidebarAction>>,
        status: Option<Element<'a, SidebarAction>>,
    ) -> RowContent<'a> {
        let mut content = widget::row::with_capacity(3)
            .align_y(Alignment::Center)
            .height(Length::Fill)
            .spacing(self.gutter())
            .push(
                widget::container(icon)
                    .center_x(Length::Fixed(ROW_ICON_WIDTH))
                    .center_y(Length::Fill),
            );
        match (label, self.kind) {
            (Some(label), RowKind::Child) => {
                let status = Self::status_slot(status);
                content = content.push(
                    widget::container(
                        crate::ui_controls::row_end(label, Some(status)).gap(self.gutter()),
                    )
                    .width(Length::Fill)
                    .center_y(Length::Fill),
                );
            }
            (Some(label), RowKind::Project) => content = content.push(label),
            (None, _) => {}
        }
        content
    }

    /// The column at a row's end that its indicator is in. It is laid out only
    /// while it has something in it, so an idle row's label reaches its end.
    fn status_slot<'a>(status: Option<Element<'a, SidebarAction>>) -> Element<'a, SidebarAction> {
        let width = if status.is_some() {
            ROW_STATUS_WIDTH
        } else {
            0.0
        };
        at_least(slot(status), width, Alignment::Center)
    }

    /// A rail row's content: its glyph and corner badges, and nothing else.
    pub(super) fn rail<'a>(
        self,
        glyph: impl Into<Element<'a, SidebarAction>>,
        badges: rail::Badges,
    ) -> RowContent<'a> {
        debug_assert!(self.compact, "only the rail draws rail cells");
        widget::row::with_capacity(1)
            .height(Length::Fill)
            .push(rail::cell(glyph, badges))
    }

    /// The button a row is: one height, one inset, one width rule.
    pub(super) fn control<'a>(
        self,
        content: RowContent<'a>,
        selected: bool,
    ) -> button::Button<'a, SidebarAction> {
        if self.compact {
            return rail::control(content.into(), selected, self.kind == RowKind::Project);
        }
        button::custom(content)
            .class(match self.kind {
                RowKind::Project => row_button_style::<false, false, true>(selected),
                RowKind::Child => sidebar_button_style(selected),
            })
            .selected(selected)
            .current(selected)
            .padding([0.0, self.gutter()])
            .width(Length::Fill)
            .height(self.height())
    }

    /// Navigation rows share the entire list width and the same icon column.
    pub(super) fn mount<'a>(
        self,
        control: impl Into<Element<'a, SidebarAction>>,
    ) -> Element<'a, SidebarAction> {
        control.into()
    }
}

/// A project header: its identity row, with the hover-revealed commands
/// mounted over the row's own trailing edge.
///
/// Only the identity yields space to hover commands. The disclosure stays at
/// the right edge, so revealing commands cannot move its click target.
pub(super) fn project_header_row<'a>(
    identity: Element<'a, SidebarAction>,
    commands: Vec<Element<'a, SidebarAction>>,
    disclosure: Element<'a, SidebarAction>,
) -> Element<'a, SidebarAction> {
    widget::row::with_children(vec![revealed_commands(identity, commands), disclosure])
        .align_y(Alignment::Center)
        .width(Length::Fill)
        .into()
}

/// A project's `identity` row, whose `commands` show over its trailing edge
/// while the pointer or the keyboard is on it.
fn revealed_commands<'a>(
    identity: Element<'a, SidebarAction>,
    commands: Vec<Element<'a, SidebarAction>>,
) -> Element<'a, SidebarAction> {
    let reserve = commands.len() as f32 * ICON_CONTROL_SIZE;
    RowInteraction::actions(
        identity,
        widget::container(
            widget::row::with_children(commands)
                .align_y(Alignment::Center)
                .height(PROJECT_HEADER_HEIGHT),
        )
        .align_right(Length::Fill)
        .into(),
        reserve,
    )
}

/// What a project is moved by, as an inspector's section is by its own: a
/// drag, or Alt with an arrow key.
pub(super) fn project_grip(
    project: &SidebarProject,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let button = crate::ui_controls::icon_button(
        Icon::Grip,
        // Not a shortcut the reader can rebind, so it is described rather
        // than shown.
        crate::interaction::RichTip::new(format!("Move {}", project.name))
            .note("Drag to reorder, or press Alt with an arrow key."),
    )
    .id(project_grip_id(project.id))
    .name(format!(
        "Move {} project, Alt with an arrow key",
        project.name
    ))
    .on_press_maybe(gated(
        SidebarAction::FocusProjectGrip(project.id),
        modal_open,
    ));
    crate::section_reorder::grip(button, project.id)
}

/// What a folded project holds, as its tooltip and accessible name say it:
/// `channels` channels, `others` of `noun` (worktrees or panes) and `bots`
/// bots. The row itself draws no count: beside marks that say something needs
/// the user, a number that never does is only in the way.
pub(super) fn folded_contents(channels: usize, others: usize, noun: &str, bots: usize) -> String {
    let counted = |count: usize, noun: &str| match count {
        1 => format!("1 {noun}"),
        count => format!("{count} {noun}s"),
    };
    let held: Vec<_> = [(channels, "channel"), (others, noun), (bots, "bot")]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, noun)| counted(count, noun))
        .collect();
    if held.is_empty() {
        return counted(0, "channel");
    }
    held.join(", ")
}

#[derive(Default)]
pub(super) struct ProjectIdentityDetails<'a> {
    contents: Option<&'a str>,
    scheduled: Option<&'a str>,
    /// What the header's trailing indicator shows, which its name says in
    /// the words the indicator's tooltip does, as a channel or pane row's
    /// name says its own.
    attention: AttentionSummary,
    unfinished: Option<&'a Unfinished>,
    /// What the chats it speaks for left running.
    background: Option<&'a str>,
    /// How many of the bots it speaks for need a look.
    bots: Option<&'a str>,
    /// Where its name gives way when it does not fit.
    name_edge: crate::ui_controls::FadeEdge,
    /// How much of the header what follows its name takes up while the pointer
    /// or the keyboard is on it.
    rest: f32,
}

/// A project header's identity row: its icon and its name, across the whole
/// row.
///
/// The hover-revealed commands are mounted over this row by
/// `RowInteraction::actions`, which narrows it only while they are on screen,
/// so a long project name reads in full until the moment it would run under
/// them.
pub(super) fn project_identity_row(
    project: &SidebarProject,
    selected: bool,
    modal_open: bool,
    compact: bool,
    query: &str,
    details: ProjectIdentityDetails<'_>,
) -> Element<'static, SidebarAction> {
    let chrome = &project.chrome;
    let grid = RowGrid::project(compact);
    let label = (!compact).then(|| project_name_label(project, query, details.name_edge));
    let mut name = chrome.heading_name.to_string();
    if let Some(contents) = details.contents {
        name.push_str(", ");
        name.push_str(contents);
    }
    let attention = Unfinished::news(details.unfinished, details.attention);
    if !attention.is_empty() {
        name.push_str(", ");
        name.push_str(&attention);
    }
    if let Some(left) = details.unfinished {
        name.push_str(", ");
        name.push_str(&left.described);
    }
    for line in details.bots.into_iter().chain(details.background) {
        name.push_str(", ");
        name.push_str(line);
    }
    if let Some(scheduled) = details.scheduled {
        name.push_str(", ");
        name.push_str(&scheduled_line(scheduled));
    }
    let failure = project.read_failure().map(unreadable_caption);
    if let Some(failure) = &failure {
        name.push_str(". ");
        name.push_str(failure);
    }
    let control = grid
        .control(
            grid.content(
                if failure.is_some() {
                    toned_icon(Icon::Warning, BadgeTone::Warning)
                } else {
                    crate::ui_controls::project_icon(project.avatar.as_ref(), ROW_ICON_SIZE)
                },
                label,
                None,
            ),
            selected,
        )
        .id(chrome.open_id.clone())
        .name(name)
        .on_press_maybe(
            project_heading_action(project).and_then(|action| gated(action, modal_open)),
        );
    let mut tip = if compact {
        chrome.heading_name.to_string()
    } else {
        project.folder().display().to_string()
    };
    for line in details
        .contents
        .into_iter()
        .chain((!attention.is_empty()).then_some(attention.as_str()))
        .chain(details.unfinished.map(|left| &*left.described))
        .chain(details.bots)
        .chain(details.background)
    {
        tip.push('\n');
        tip.push_str(line);
    }
    grid.mount(crate::interaction::tooltip_beside_row(
        control,
        tip,
        details.rest,
    ))
}

/// A project's heading `row`, which the arrow keys fold, saying whether the
/// project is open. `None` is one with nothing to fold.
fn folding_heading(
    row: Element<'static, SidebarAction>,
    expanded: Option<bool>,
) -> Element<'static, SidebarAction> {
    match expanded {
        Some(expanded) => crate::interaction::expanded(row, expanded),
        None => row,
    }
}

/// Opens the row's own channel, pane or worktree. A channel's or pane's row, like
/// a bot's, does so as the mouse is pressed. Waiting for the release would cost
/// a click about a tenth of a second, and a tap on a touchpad nearly two tenths.
/// A worktree's does wait, as its first opening makes a channel, which stays.
pub(super) fn row_open(current: navigation::Current<'_>) -> SidebarAction {
    SidebarAction::ActivateRow(navigation::Activation::open(current))
}

pub(super) fn project_heading_action(project: &SidebarProject) -> Option<SidebarAction> {
    navigation::Activation::project_heading(project).map(SidebarAction::ActivateRow)
}

/// The project's name, on one line, fading rather than wrapping so a long
/// name cannot change a header's height.
///
/// Where that would leave two projects reading the same, `edge` fades its
/// start instead, keeping the end that tells them apart; see
/// [`names_alike_at_the_start`].
fn project_name_label(
    project: &SidebarProject,
    query: &str,
    edge: crate::ui_controls::FadeEdge,
) -> Element<'static, SidebarAction> {
    name_label(&project.name, query, edge)
}

fn name_label(
    name: &str,
    query: &str,
    edge: crate::ui_controls::FadeEdge,
) -> Element<'static, SidebarAction> {
    search_text(
        name,
        query,
        design::text_heading(),
        theme::Text::default(),
        TitleWeight::Heading,
    )
    .edge(edge)
    .width(Length::Fill)
    .into()
}

/// The projects whose names start the same for as far as a list `width` wide
/// can show them, such as `acme-platform-api` and `acme-platform-web` in a
/// narrow one: fading the end off either would leave them reading alike.
///
/// An estimate, since the names are not laid out yet. It errs towards
/// keeping the end, as names alike at their start differ at it, and a name
/// that fits is drawn whole either way.
fn names_shown_width(width: f32) -> usize {
    /// What a header draws beside its name, with the stretch that fades.
    const BESIDE: f32 = 104.0;
    /// A character of a name, on average, in the usual interface fonts.
    const CHARACTER: f32 = 7.2;
    ((width - BESIDE) / CHARACTER).max(1.0) as usize
}

pub(super) fn names_alike_at_the_start(
    projects: &[SidebarProject],
    width: f32,
) -> BTreeSet<ProjectId> {
    let shown = names_shown_width(width);
    let mut names: Vec<_> = projects
        .iter()
        .filter(|project| project.name.chars().nth(shown).is_some())
        .map(|project| (project.name.as_str(), project.id))
        .collect();
    // In order, a name is most alike to one beside it.
    names.sort_unstable();
    let mut alike = BTreeSet::new();
    for pair in names.windows(2) {
        let [(one, one_id), (other, other_id)] = pair else {
            continue;
        };
        if one != other
            && one
                .chars()
                .zip(other.chars())
                .take(shown)
                .all(|(a, b)| a == b)
        {
            alike.extend([*one_id, *other_id]);
        }
    }
    alike
}

/// The rows for a project's worktree creations that have no worktree row yet.
///
/// These do not come from reading the checkout: they are rebuilt from the
/// application's own record of what it is running, so they outlive a failed
/// read and are shown beside the failure. A running creation looks like the
/// worktree row it is about to become, muted and with a spinner, so a slow
/// `git worktree add` shows up the moment it is asked for.
fn operation_rows(
    project: &SidebarProject,
    modal_open: bool,
) -> impl Iterator<Item = Element<'static, SidebarAction>> {
    let grid = RowGrid::child(false);
    project.operations.iter().map(move |operation| {
        let shown = NameShown::default();
        let label = shown
            .text(crate::ui_controls::fade_text(operation.label.to_string()))
            .class(theme::Text::Custom(design::muted_text))
            .width(Length::Fill)
            .into();
        let content = grid.content(
            operation_icon(operation.phase, CHILD_ROW_ICON_SIZE),
            Some(label),
            operation_status(operation.phase),
        );
        // A failure the dialog can take back opens there, beside the input
        // that caused it.
        let control = grid
            .control(content, false)
            .name(operation_accessible_name(operation))
            .on_press_maybe(
                gated(
                    SidebarAction::EditWorktreeOperation(operation.id),
                    modal_open,
                )
                .filter(|_| operation.reopenable),
            )
            .width(Length::Fill);
        let control = beyond_name(
            control,
            shown,
            operation.label.to_string(),
            format!("{}\n{}", operation.label, operation.detail),
            operation.detail.to_string(),
        );
        let retry = operation.reopenable.then(|| {
            icon_action(
                Icon::Refresh,
                format!("Retry creating {}", operation.label),
                gated(
                    SidebarAction::RetryWorktreeOperation(operation.id),
                    modal_open,
                ),
                stable_id(format!("operation.{}.retry", operation.id)),
            )
        });
        let trailing = operation_control(operation, modal_open);
        grid.mount(
            widget::row::with_capacity(3)
                .align_y(Alignment::Center)
                .push(control)
                .push_maybe(retry)
                .push_maybe(trailing),
        )
    })
}

/// The same operation rows as [`operation_rows`], reduced to the icon rail the
/// compact sidebar is made of: the one glyph is also the row's one control.
fn compact_operation_rows(
    project: &SidebarProject,
    modal_open: bool,
) -> impl Iterator<Item = Element<'static, SidebarAction>> {
    let grid = RowGrid::child(true);
    project.operations.iter().map(move |operation| {
        let control = grid
            .control(
                grid.rail(
                    operation_icon(operation.phase, rail::CHILD_GLYPH),
                    match operation.phase {
                        WorktreeOperationPhase::Working => rail::Badges::busy(),
                        WorktreeOperationPhase::Failed => rail::Badges::default(),
                    },
                ),
                false,
            )
            .name(operation_accessible_name(operation))
            .on_press_maybe(gated_operation_action(operation, modal_open));
        grid.mount(crate::interaction::tooltip_beside(
            control,
            operation.detail.to_string(),
        ))
    })
}

/// The rows for a project's requests that no open pane shows. Like a running
/// creation they stay when the project is folded, and each opens its review
/// from whichever project the window shows.
fn request_rows(
    requests: &[ProjectRequest],
    compact: bool,
    modal_open: bool,
) -> impl Iterator<Item = Element<'static, SidebarAction>> {
    let grid = RowGrid::child(compact);
    let waiting = AttentionSummary {
        waiting: 1,
        approval: 1,
        ..AttentionSummary::default()
    };
    requests.iter().map(move |request| {
        let glyph = child_glyph(Icon::Alarm, GlyphTone::Ink(RowInk::Full), compact);
        let shown = NameShown::default();
        let content = if compact {
            grid.rail(glyph, rail::Badges::attention(waiting))
        } else {
            grid.content(
                glyph,
                Some(
                    shown
                        .text(crate::ui_controls::fade_text(request.name.clone()))
                        .width(Length::Fill)
                        .into(),
                ),
                attention_indicator(waiting),
            )
        };
        let description = format!(
            "Review the request to turn on {}. {}",
            request.name, request.origin
        );
        let control = grid
            .control(content, false)
            .id(stable_id(format!("request.{}.review", request.id)))
            .name(description.clone())
            .on_press_maybe(gated(
                SidebarAction::ReviewRequest {
                    id: request.id,
                    revision: request.revision,
                },
                modal_open,
            ))
            .width(Length::Fill);
        grid.mount(if compact {
            crate::interaction::tooltip_beside(control, description)
        } else {
            beyond_name(
                control,
                shown,
                request.name.to_string(),
                format!("{}\n{}", request.name, request.origin),
                request.origin.to_string(),
            )
        })
    })
}

/// The rows of a project's bots, between its heading and its channels. They are
/// in the order of their names, so none of them is dragged.
fn bot_rows<'a>(
    bots: impl Iterator<Item = &'a SidebarBot>,
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let rows = bots
        .map(|bot| (bot.id, project_bot_row(bot, nav, compact, modal_open)))
        .collect();
    crate::interaction::keyed_column(rows, 0.0, Length::Fill)
}

fn project_bot_row(
    bot: &SidebarBot,
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    RowInteraction::selectable(
        bots::bot_row(bot, &nav.query, compact, modal_open),
        SelectionRow::Bot(bot.id),
        nav,
        !modal_open,
    )
}

/// The leading glyph: the worktree icon the row will keep, muted, while the
/// creation runs; the error glyph once it has failed. The spinner is the status
/// slot's in a row, and a corner badge's in the rail.
fn operation_icon(phase: WorktreeOperationPhase, size: u16) -> Element<'static, SidebarAction> {
    match phase {
        WorktreeOperationPhase::Working => worktree_glyph_muted(size).into(),
        WorktreeOperationPhase::Failed => toned_icon_sized(Icon::Error, BadgeTone::Danger, size),
    }
}

fn operation_status(phase: WorktreeOperationPhase) -> Option<Element<'static, SidebarAction>> {
    match phase {
        WorktreeOperationPhase::Working => Some(crate::ui_controls::activity_spinner(
            f32::from(ROW_ICON_SIZE),
            design::muted_icon_color,
        )),
        WorktreeOperationPhase::Failed => None,
    }
}

/// Cancel while the creation can still be stopped; dismiss once it has failed.
fn gated_operation_action(
    operation: &WorktreeOperationRow,
    modal_open: bool,
) -> Option<SidebarAction> {
    if operation.cancellable {
        gated(
            SidebarAction::CancelWorktreeOperation(operation.id),
            modal_open,
        )
    } else if operation.phase == WorktreeOperationPhase::Failed {
        gated(
            SidebarAction::DismissWorktreeOperation(operation.id),
            modal_open,
        )
    } else {
        None
    }
}

fn operation_control(
    operation: &WorktreeOperationRow,
    modal_open: bool,
) -> Option<Element<'static, SidebarAction>> {
    let action = gated_operation_action(operation, modal_open)?;
    let (icon_name, label) = if operation.cancellable {
        (Icon::Cancel, format!("Cancel creating {}", operation.label))
    } else {
        (Icon::Close, format!("Dismiss {}", operation.label))
    };
    Some(icon_action(
        icon_name,
        label,
        Some(action),
        stable_id(format!("operation.{}.control", operation.id)),
    ))
}

fn operation_accessible_name(operation: &WorktreeOperationRow) -> String {
    match operation.phase {
        WorktreeOperationPhase::Working => {
            format!(
                "Creating worktree {}: {}",
                operation.label, operation.detail
            )
        }
        WorktreeOperationPhase::Failed if operation.reopenable => {
            format!(
                "Worktree {} was not created: {}. Activate to edit and retry.",
                operation.label, operation.detail
            )
        }
        WorktreeOperationPhase::Failed => {
            format!(
                "Worktree {} was not created: {}",
                operation.label, operation.detail
            )
        }
    }
}

/// A project whose checkout could not be read, or that waits on its device,
/// and that has nothing of its own to list.
///
/// The row keeps the project's name, because the reader's first question is
/// which project is unreadable, and is drawn by [`stand_in_row`] as every
/// unavailable project's is. The project's worktrees and pull requests are
/// not drawn, because the read which would have listed them is the read that
/// failed and rows left over from an earlier one would claim a structure the
/// project cannot currently be shown to have. Worktree operations are drawn,
/// because a `git worktree add` this application is running is still running,
/// and its cancel is the only way to stop it. So are its bots, which the daemon
/// runs and tells of whether or not the project can be read. A project with
/// channels or open panes is not drawn here: [`project_view`] lists them under
/// the same reason and actions.
///
/// A project waiting on its device has nothing listed yet. Its row says,
/// quietly and as the window's chats and terminals do, that it loads once
/// the device is back, with no warning and no Try again: the window's banner
/// already names the outage, and a read now could only fail the same way.
fn unreachable_project<'a>(
    listed: &FilteredProject<'a>,
    stand_in: StandIn<'a>,
    compact: bool,
    modal_open: bool,
    sticky_viewport: row_interaction::StickyViewport,
) -> Element<'static, SidebarAction> {
    let (project, nav) = (listed.project, listed.nav);
    let chrome = &project.chrome;
    let waiting = matches!(stand_in, StandIn::Waiting(_));
    let show_close_panes = !waiting && nav.project_has_open_panes(project);
    let detail = (!waiting).then(|| project.read_failure_detail()).flatten();
    stand_in_row(
        StandInRow {
            name: &project.name,
            avatar: project.avatar.as_ref(),
            icon: if waiting {
                crate::ui_controls::project_icon(project.avatar.as_ref(), ROW_ICON_SIZE)
            } else {
                toned_icon(Icon::Warning, BadgeTone::Warning)
            },
            stand_in,
            reloading: project.reloading,
            retry: project_heading_action(project),
            show_close_panes,
            close_panes: show_close_panes.then_some(SidebarAction::CloseProjectPanes {
                project_id: project.id,
            }),
            close_panes_id: Some(chrome.close_panes_id.clone()),
            rename: (!waiting).then(|| rename_project(project)),
            remove: (!waiting).then(|| remove_project(project)),
            detail,
            details_open: nav.project_error_details_open(project.id),
            toggle_details: detail.map(|_| SidebarAction::ToggleProjectErrorDetails(project.id)),
            details_id: Some(chrome.error_details_id.clone()),
            open_id: Some(chrome.open_id.clone()),
            retry_id: Some(chrome.retry_id.clone()),
            selection: Some(SelectionRow::Project(project.id)),
            grip: listed.movable.then(|| project_grip(project, modal_open)),
            operations: {
                let requests = request_rows(nav.project_requests(project.id), compact, modal_open);
                let drawn: Vec<_> = listed
                    .bots
                    .iter()
                    .copied()
                    .filter(|bot| !compact || compact_rail_shows_bot(nav, bot))
                    .collect();
                let bots = (!drawn.is_empty())
                    .then(|| bot_rows(drawn.into_iter(), nav, compact, modal_open));
                if compact {
                    requests
                        .chain(compact_operation_rows(project, modal_open))
                        .chain(bots)
                        .collect()
                } else {
                    requests
                        .chain(operation_rows(project, modal_open))
                        .chain(bots)
                        .collect()
                }
            },
        },
        nav,
        compact,
        modal_open,
        sticky_viewport,
    )
}

/// A project the shared model names whose checkout this computer has not
/// read yet. It is drawn as an unreadable project is, because to the person
/// using the sidebar it is one: the same warning, reason, Try again and
/// Remove, in the place it will take once it loads.
fn unavailable_project(
    project: &UnavailableProject,
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
    sticky_viewport: row_interaction::StickyViewport,
) -> Element<'static, SidebarAction> {
    let detail = project.detail.as_deref().filter(|text| !text.is_empty());
    stand_in_row(
        StandInRow {
            name: &project.name,
            avatar: None,
            icon: toned_icon(Icon::Warning, BadgeTone::Warning),
            stand_in: StandIn::Unreadable(&project.reason),
            reloading: project.reloading,
            retry: (!project.reloading)
                .then(|| SidebarAction::RetryUnavailableProject(project.repository.clone())),
            show_close_panes: false,
            close_panes: None,
            close_panes_id: None,
            rename: None,
            remove: Some(SidebarAction::RemoveUnavailableProject(
                project.repository.clone(),
            )),
            detail,
            details_open: nav.unavailable_error_details_open(&project.repository),
            toggle_details: detail
                .map(|_| SidebarAction::ToggleUnavailableErrorDetails(project.repository.clone())),
            details_id: None,
            open_id: None,
            retry_id: None,
            selection: None,
            grip: None,
            operations: Vec::new(),
        },
        nav,
        compact,
        modal_open,
        sticky_viewport,
    )
}

/// What an unavailable project's row says and offers, whichever list it
/// comes from.
struct StandInRow<'a> {
    name: &'a str,
    avatar: Option<&'a cosmic::iced::advanced::image::Handle>,
    /// The expanded row's leading icon.
    icon: Element<'static, SidebarAction>,
    stand_in: StandIn<'a>,
    /// A read is in flight, so Try again says so and waits for it.
    reloading: bool,
    /// What reading the project again presses, while that is possible.
    retry: Option<SidebarAction>,
    show_close_panes: bool,
    close_panes: Option<SidebarAction>,
    close_panes_id: Option<Id>,
    rename: Option<SidebarAction>,
    remove: Option<SidebarAction>,
    detail: Option<&'a str>,
    details_open: bool,
    toggle_details: Option<SidebarAction>,
    details_id: Option<Id>,
    open_id: Option<Id>,
    retry_id: Option<Id>,
    selection: Option<SelectionRow>,
    /// What moves the project, while it can move.
    grip: Option<Element<'static, SidebarAction>>,
    /// The project's requests, worktree operations and bots, already laid out
    /// for the mode.
    operations: Vec<Element<'static, SidebarAction>>,
}

/// One row for every project that cannot be listed: its name under a
/// warning, the reason beneath it, aligned with the name, and the two ways
/// out of the state, Try again and Remove. Pressing the header tries again,
/// and its context menu offers both, which is how the compact rail, with no
/// room for buttons, reaches Remove. A listed project can be renamed there.
fn stand_in_row(
    row: StandInRow<'_>,
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
    sticky_viewport: row_interaction::StickyViewport,
) -> Element<'static, SidebarAction> {
    let grid = RowGrid::project(compact);
    let waiting = matches!(row.stand_in, StandIn::Waiting(_));
    let retry = row.retry.and_then(|action| gated(action, modal_open));
    let close_panes = row.close_panes.and_then(|action| gated(action, modal_open));
    let rename = row.rename.and_then(|action| gated(action, modal_open));
    let remove = row.remove.and_then(|action| gated(action, modal_open));
    let toggle_details = row
        .toggle_details
        .and_then(|action| gated(action, modal_open));
    let (description, caption) = match row.stand_in {
        StandIn::Unreadable(reason) => (
            unreadable_description(row.name, reason, row.reloading),
            unreadable_caption(reason),
        ),
        StandIn::Waiting(device) => (
            format!("Project {} loads once {device} is back", row.name),
            format!("This project loads once {device} is back."),
        ),
    };
    // The rail keeps the project's own chip, because which project could not
    // be read is the first thing to know, and marks a failure with the
    // warning. One that waits is only muted, as a project nobody can open
    // yet.
    let content = if compact {
        let (initials, color) = project_identity(row.name);
        grid.rail(
            rail::project_chip(row.avatar, initials, color, true),
            if waiting {
                rail::Badges::default()
            } else {
                rail::Badges::warning()
            },
        )
    } else {
        grid.content(
            row.icon,
            Some(name_label(row.name, &nav.query, Default::default())),
            None,
        )
    };
    let mut control = grid
        .control(content, false)
        .name(description.clone())
        .on_press_maybe(retry.clone());
    if let Some(id) = row.open_id {
        control = control.id(id);
    }
    let control = grid.mount(crate::interaction::tooltip_beside_row(
        control,
        description.clone(),
        row.grip.as_ref().map_or(0.0, |_| ICON_CONTROL_SIZE),
    ));
    let control = match row.grip {
        Some(grip) => revealed_commands(control, vec![grip]),
        None => control,
    };
    let control = stand_in_menu(
        control,
        [
            ("Try again", Icon::Refresh, retry.clone()),
            ("Rename project", Icon::Rename, rename),
            ("Close panes", Icon::Close, close_panes.clone()),
            ("Remove project", Icon::Delete, remove.clone()),
        ],
    );
    let header = match row.selection {
        Some(selection) => RowInteraction::selectable(control, selection, nav, !modal_open),
        None => control,
    };
    if compact {
        // The compact rail has no room for the reason, which the tooltip and
        // the accessible name carry instead, but a running operation's cancel
        // is still the only way to stop it and has to stay reachable.
        let operations = !row.operations.is_empty();
        let mut column = widget::column::with_capacity(row.operations.len() + 1)
            .width(Length::Fill)
            .push(header);
        for operation in row.operations {
            column = column.push(operation);
        }
        return rail::group(column.into(), operations);
    }
    let actions = (!waiting).then(|| {
        recovery_actions(
            row.name,
            description,
            row.reloading,
            retry,
            row.show_close_panes,
            close_panes,
            row.close_panes_id,
            remove,
            row.retry_id,
        )
    });
    let error_detail = row.detail.map(|text| ErrorDetail {
        project_name: row.name,
        text,
        open: row.details_open,
        toggle: toggle_details,
        id: row.details_id,
    });
    let mut details = widget::column::with_capacity(row.operations.len() + 1)
        .spacing(space::XS)
        .push(reason_block(caption, actions, error_detail));
    for operation in row.operations {
        details = details.push(operation);
    }
    // Grouped like every other project row, because the enclosing list
    // places what is dropped by each row's `sticky_header_bounds` whether the
    // row pins its header or not, and an ungrouped row would put its place
    // over the reason and the retry once it scrolled past the top.
    RowInteraction::group(header, details.into(), sticky_viewport)
}

/// What an unreadable project's row says. A raw failure such as Git's needs
/// saying what it stopped.
fn unreadable_caption(reason: &str) -> String {
    format!(
        "Couldn’t read this project. {}",
        crate::ui_controls::sentence(reason)
    )
}

/// What an unreadable project's Try again is called, which names the project
/// because two of them would otherwise be announced identically.
fn unreadable_description(name: &str, reason: &str, reloading: bool) -> String {
    format!(
        "Couldn’t read project {name}. {} {}",
        crate::ui_controls::sentence(reason),
        if reloading {
            "Trying again"
        } else {
            "Try again"
        }
    )
}

struct ErrorDetail<'a> {
    project_name: &'a str,
    text: &'a str,
    open: bool,
    toggle: Option<SidebarAction>,
    id: Option<Id>,
}

/// Why a project's row lists nothing, or nothing new, and the ways out of it,
/// starting where the project's name does.
fn reason_block(
    caption: String,
    actions: Option<Element<'static, SidebarAction>>,
    detail: Option<ErrorDetail<'_>>,
) -> Element<'static, SidebarAction> {
    let mut column = widget::column::with_capacity(4)
        .spacing(space::XS)
        .width(Length::Fill)
        .push(design::caption(caption).wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph))
        .push_maybe(actions);
    if let Some(detail) = detail {
        let mut disclosure =
            crate::ui_controls::button::disclosure("Details", "Hide details", detail.open)
                .compact()
                .name(if detail.open {
                    format!("Hide technical details for {}", detail.project_name)
                } else {
                    format!("Show technical details for {}", detail.project_name)
                })
                .on_press_maybe(detail.toggle);
        if let Some(id) = detail.id {
            disclosure = disclosure.id(id);
        }
        column = column.push(disclosure).push(slot(detail.open.then(|| {
            widget::container(
                widget::selectable_text(detail.text.to_owned())
                    .size(design::text_caption())
                    .font(cosmic::iced::Font::MONOSPACE)
                    .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
                    .width(Length::Fill),
            )
            .padding(space::XS)
            .width(Length::Fill)
            .class(theme::Container::custom(|theme| {
                cosmic::iced::widget::container::Style {
                    background: Some(cosmic::iced::Background::Color(design::raised(theme))),
                    border: cosmic::iced::Border {
                        radius: design::RADIUS_S.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                }
            }))
            .into()
        })));
    }
    widget::container(column)
        .padding(Padding {
            left: ROW_GUTTER + design::list::TEXT_INDENT,
            ..Padding::ZERO
        })
        .into()
}

/// An unreadable project's Try again, optional Close panes, and Remove. A
/// dialog disables them rather than hiding them, so the row keeps its shape
/// while the dialog covers it.
fn recovery_actions(
    name: &str,
    description: String,
    reloading: bool,
    retry: Option<SidebarAction>,
    show_close_panes: bool,
    close_panes: Option<SidebarAction>,
    close_panes_id: Option<Id>,
    remove: Option<SidebarAction>,
    retry_id: Option<Id>,
) -> Element<'static, SidebarAction> {
    let mut try_again = crate::ui_controls::button::secondary(if reloading {
        "Trying again…"
    } else {
        "Try again"
    })
    .name(description)
    .on_press_maybe(retry);
    if let Some(id) = retry_id {
        try_again = try_again.id(id);
    }
    let mut actions: Vec<Element<'static, SidebarAction>> = Vec::with_capacity(3);
    actions.push(try_again.into());
    if show_close_panes {
        let mut close = crate::ui_controls::button::quiet("Close panes")
            .name(format!("Close open panes in project {name}"))
            .on_press_maybe(close_panes);
        if let Some(id) = close_panes_id {
            close = close.id(id);
        }
        actions.push(close.into());
    }
    actions.push(
        crate::ui_controls::button::quiet("Remove")
            .name(format!("Remove project {name}"))
            .on_press_maybe(remove)
            .into(),
    );
    widget::row::with_children(actions)
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .wrap()
        .vertical_spacing(space::XS)
        .into()
}

/// What reads an unreadable project again, unless a read is already under
/// way. A project that still lists its channels and panes folds from its
/// header, so its Try again is a control of its own.
fn retry_project(project: &SidebarProject) -> Option<SidebarAction> {
    (!project.reloading).then(|| SidebarAction::RefreshProject {
        project_id: project.id,
        repository: project.repository.clone(),
    })
}

fn rename_project(project: &SidebarProject) -> SidebarAction {
    SidebarAction::ProjectCommand {
        project_id: project.id,
        worktree_id: None,
        command: ProjectCommand::Rename,
    }
}

fn remove_project(project: &SidebarProject) -> SidebarAction {
    SidebarAction::ProjectCommand {
        project_id: project.id,
        worktree_id: None,
        command: ProjectCommand::Remove,
    }
}

/// A command of a [`stand_in_menu`], without an action where it can't run.
type StandInCommand = (&'static str, Icon, Option<SidebarAction>);

/// The context menu of a project's header that has only these few `commands`,
/// those of them that can run.
fn stand_in_menu(
    content: Element<'static, SidebarAction>,
    commands: impl IntoIterator<Item = StandInCommand>,
) -> Element<'static, SidebarAction> {
    use widget::menu::{Item, items};
    let commands: Vec<_> = commands
        .into_iter()
        .filter_map(|(label, icon, action)| Some((label, icon, action?)))
        .collect();
    if commands.is_empty() {
        return content;
    }
    crate::interaction::context_menu_lazy(content, move || {
        let entries = commands
            .iter()
            .map(|(label, icon, action)| {
                Item::Button((*label).to_owned(), Some(icon.handle()), RunAction(action))
            })
            .collect();
        items(&std::collections::HashMap::new(), entries)
    })
}

pub(super) fn worktree_group_focus_id(project: ProjectId) -> widget::Id {
    entity_id("worktrees.toggle", project)
}

pub(super) fn worktree_group_row(
    project: &SidebarProject,
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let expanded = nav.worktree_group_expanded(project);
    let count = project.linked_worktrees();
    let attention = if expanded {
        AttentionSummary::default()
    } else {
        nav.grouped_attention(project)
    };
    // Folded, the row speaks for the linked worktrees' rows, loop marks too.
    let folded = (!expanded).then_some(ChatRow::Worktrees(project.id));
    let unfinished = folded.and_then(|row| nav.row_unfinished(row));
    let background = folded.and_then(|row| nav.row_background(row));
    let scheduled = folded.and_then(|row| nav.row_schedule(row));
    let mut name = format!(
        "Worktrees ({count}){}",
        match Unfinished::news(unfinished, attention) {
            news if news.is_empty() => news,
            news => format!(", {news}"),
        }
    );
    if let Some(left) = unfinished {
        name.push_str(", ");
        name.push_str(&left.described);
    }
    if let Some(background) = background {
        name.push_str(", ");
        name.push_str(background);
    }
    if let Some(scheduled) = scheduled {
        name.push_str(", ");
        name.push_str(&scheduled_line(scheduled));
    }
    let grid = RowGrid::child(compact);
    let glyph: Element<'static, SidebarAction> = if expanded {
        Icon::ChevronDown
    } else {
        Icon::ChevronRight
    }
    .handle()
    .icon()
    .size(CHILD_ROW_ICON_SIZE)
    .into();
    let content = if compact {
        grid.rail(
            glyph,
            rail::Badges::attention(attention).scheduled(scheduled.is_some()),
        )
    } else {
        let label = widget::row::with_children(vec![
            design::body("Worktrees").into(),
            // The row's name says the count.
            crate::ui_controls::decorative(crate::ui_controls::count_badge(
                count.to_string(),
                Default::default(),
            )),
            widget::Space::new().width(Length::Fill).into(),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .width(Length::Fill);
        let status = unfinished_status(unfinished, attention)
            .or_else(|| attention_status(attention, StatusTooltip::Row))
            .or_else(|| scheduled.map(|_| scheduled_status()))
            .map(|status| {
                widget::container(status.element)
                    .id(entity_id("worktrees.attention", project.id))
                    .into()
            });
        grid.content(
            worktree_icon().icon().size(CHILD_ROW_ICON_SIZE),
            Some(label.into()),
            status,
        )
        .push(
            widget::container(glyph)
                .center_x(Length::Fixed(ROW_ICON_WIDTH))
                .center_y(Length::Fill),
        )
    };
    let tip = format!("{} {name}", if expanded { "Collapse" } else { "Expand" });
    let control = grid
        .control(content, false)
        .id(worktree_group_focus_id(project.id))
        .name(name)
        .on_press_maybe(gated(
            SidebarAction::ToggleWorktrees(project.id),
            modal_open,
        ));
    RowInteraction::worktree_disclosure(
        grid.mount(disclosure_tip(
            crate::interaction::expanded(control, expanded),
            tip,
            compact,
        )),
        project.id,
        !modal_open,
    )
}

/// Whether the project's checkouts sit behind a "Worktrees" disclosure. The
/// Attention list lists no checkout rows, so it has none to fold away, and a
/// search shows every checkout it finds.
fn has_worktree_group(project: &SidebarProject, nav: &NavigationListState) -> bool {
    nav.filter != SidebarFilter::Attention
        && !nav.has_search_query()
        && nav.worktree_display(project.id) == crate::settings::SidebarWorktrees::Grouped
        && project.linked_worktrees() > 0
}

pub(super) fn primary_worktree_id(project: &SidebarProject) -> Option<WorktreeId> {
    project.primary_row().map(|row| project.worktrees[row].id)
}

pub(super) fn member_is_grouped(primary: Option<WorktreeId>, row: SelectionRow) -> bool {
    matches!(row, SelectionRow::Worktree(_, id) if Some(id) != primary)
}

/// Puts the rows drawn under a project's heading in order. The compact rail
/// has no order of the user's own.
pub(super) fn ordered_members<T>(
    members: &mut [T],
    project: &SidebarProject,
    nav: &NavigationListState,
    compact: bool,
    row: impl Fn(&T) -> SelectionRow,
) {
    let query = project_filter_query(nav, compact);
    if !query.is_empty() {
        let ranks = navigation_search_ranks(project, &query);
        members.sort_by_cached_key(|entry| ranks.get(&row(entry)).copied().unwrap_or(usize::MAX));
    } else if !compact {
        apply_partial_navigation_order(members, &project.navigation_order, |entry| {
            navigation_item(project, row(entry))
        });
    }
    if nav.worktree_display(project.id) != crate::settings::SidebarWorktrees::Expanded {
        // Stable partition preserves the relative channel and worktree orders.
        super::chrome::stable_partition_grouped(members, project, row);
    }
}

/// One of the rows drawn under a project's heading, by its place in the
/// project.
#[derive(Clone, Copy)]
enum Member {
    Channel(usize),
    Worktree(usize),
    Card(usize),
    /// By its place among the project's bots. Only a search has them among the
    /// other rows: without one they are all over those.
    Bot(usize),
}

impl Member {
    /// Where `item` is in the slice it was borrowed from.
    fn place<T>(items: &[T], item: &T) -> usize {
        let offset = std::ptr::from_ref(item).addr() - items.as_ptr().addr();
        let place = offset / size_of::<T>();
        debug_assert!(std::ptr::eq(&items[place], item));
        place
    }

    /// The rows `listed` has that take a place in the project's order, one
    /// kind after another.
    fn all(listed: &FilteredProject<'_>) -> Vec<Self> {
        let project = listed.project;
        let channels = listed.channels.iter();
        let worktrees = listed.worktrees.iter();
        let cards = listed.cards.iter();
        channels
            .map(|channel| Self::Channel(Self::place(&project.channels, channel)))
            .chain(worktrees.map(|row| Self::Worktree(Self::place(&project.worktrees, row))))
            .chain(cards.map(|card| Self::Card(Self::place(&project.panes, card))))
            .collect()
    }

    /// The rows `listed` has while a search is active, merged from their
    /// already-ranked lists in O(N) without rescoring or sorting.
    fn all_ranked(listed: &FilteredProject<'_>) -> Vec<Self> {
        let project = listed.project;
        let bots = listed.nav.project_bots(project.id);
        super::chrome::merge_ranked_members(
            listed
                .channels
                .iter()
                .zip(&listed.channel_ranks)
                .map(|(channel, &rank)| {
                    (Self::Channel(Self::place(&project.channels, channel)), rank)
                }),
            listed
                .worktrees
                .iter()
                .zip(&listed.worktree_ranks)
                .map(|(row, &rank)| (Self::Worktree(Self::place(&project.worktrees, row)), rank)),
            listed
                .cards
                .iter()
                .zip(&listed.card_ranks)
                .map(|(card, &rank)| (Self::Card(Self::place(&project.panes, card)), rank)),
            listed
                .bots
                .iter()
                .zip(&listed.bot_ranks)
                .map(|(bot, &rank)| (Self::Bot(Self::place(bots, bot)), rank)),
            project,
            listed.nav,
            |member| member.row(project, bots),
        )
    }

    fn row(self, project: &SidebarProject, bots: &[SidebarBot]) -> SelectionRow {
        match self {
            Self::Channel(at) => SelectionRow::Channel(project.channels[at].id),
            Self::Worktree(at) => SelectionRow::Worktree(project.id, project.worktrees[at].id),
            Self::Card(at) => SelectionRow::Card(project.panes[at].id),
            Self::Bot(at) => SelectionRow::Bot(bots[at].id),
        }
    }

    fn focus_id(self, project: &SidebarProject, bots: &[SidebarBot]) -> Id {
        match self {
            Self::Channel(at) => project.channels[at].open_id.clone(),
            Self::Worktree(at) => {
                worktree_row_id("worktree.open", project.id, project.worktrees[at].id)
            }
            Self::Card(at) => project.panes[at].open_id.clone(),
            Self::Bot(at) => bots::bot_row_focus_id(bots[at].id),
        }
    }
}

/// What a project's rows are drawn from.
#[derive(Clone, Copy)]
struct MemberViews<'a> {
    project: &'a SidebarProject,
    nav: &'a NavigationListState,
    menus: ProjectMenus<'a>,
    /// What the list shows as current, as [`header_selection`] has it.
    selection: Option<SidebarSelection>,
    drawn_followed_card: Option<CardId>,
    modal_open: bool,
}

impl MemberViews<'_> {
    fn view(&self, member: Member) -> Element<'static, SidebarAction> {
        let Self {
            project,
            nav,
            menus,
            selection,
            drawn_followed_card,
            modal_open,
        } = *self;
        let bots = nav.project_bots(project.id);
        let row = member.row(project, bots);
        let selected = nav.rows.group_size(row);
        let (content, deletion) = match member {
            Member::Channel(at) => {
                let channel = &project.channels[at];
                let content = retained_channel_view(
                    project,
                    channel,
                    nav.channel_listing(channel),
                    nav.shown_attention(channel.attention),
                    modal_open,
                    false,
                    selected,
                    Arc::from(nav.query.as_str()),
                    nav.channel_offers(channel.id),
                );
                let enabled = !modal_open && channel.deletion != Some(RowDeletion::Deleting);
                return RowInteraction::channel(content, channel, nav, enabled);
            }
            Member::Worktree(at) => {
                let worktree = &project.worktrees[at];
                let content = worktree_view(
                    project,
                    worktree,
                    project.is_primary_worktree(&worktree.path),
                    selection,
                    modal_open,
                    project.github_offer(),
                    menus,
                    nav.worktree_row_state(project.id, worktree.id),
                    false,
                    selected,
                    &nav.query,
                    !nav.hide_worktree_changes_icons,
                );
                (content, &worktree.deletion)
            }
            Member::Card(at) => {
                let card = &project.panes[at];
                return card_view(
                    Some(project),
                    card,
                    nav,
                    drawn_followed_card,
                    modal_open,
                    false,
                );
            }
            Member::Bot(at) => return project_bot_row(&bots[at], nav, false, modal_open),
        };
        let enabled = !modal_open && *deletion != Some(RowDeletion::Deleting);
        RowInteraction::selectable(content, row, nav, enabled)
    }
}

/// The list a search's rows are part of. It can find thousands, so only those
/// near the view are built, from the inputs of the list itself.
#[derive(Clone, Copy)]
pub(super) struct FoundIn<'a> {
    props: &'a Rc<SidebarProjectsProps>,
    /// About how far down the list the project begins.
    top: f32,
}

fn selection_row_culled_key(row: SelectionRow) -> u64 {
    const fn mix(mut x: u64) -> u64 {
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^ (x >> 31)
    }
    let fold_uuid = |uuid: uuid::Uuid| -> u64 {
        let bits = uuid.as_u128();
        mix(bits as u64 ^ (bits >> 64) as u64)
    };
    match row {
        SelectionRow::Project(id) => mix(1 ^ fold_uuid(id.as_uuid())),
        SelectionRow::Channel(id) => mix(2 ^ fold_uuid(id.as_uuid())),
        SelectionRow::Worktree(project, id) => {
            mix(3 ^ fold_uuid(project.as_uuid()).rotate_left(17) ^ fold_uuid(id.as_uuid()))
        }
        SelectionRow::Card(id) => mix(4 ^ fold_uuid(id.as_uuid())),
        SelectionRow::Bot(id) => mix(5 ^ fold_uuid(id)),
    }
}

fn found_rows(
    members: Vec<Member>,
    views: &MemberViews<'_>,
    list: FoundIn<'_>,
) -> Element<'static, SidebarAction> {
    let MemberViews {
        project,
        nav,
        selection,
        modal_open,
        ..
    } = *views;
    let bots = nav.project_bots(project.id);
    let selected_undeletable = views.menus.selected_undeletable;
    let keys: Vec<u64> = members
        .iter()
        .map(|member| selection_row_culled_key(member.row(project, bots)))
        .collect();
    let props = Rc::clone(list.props);
    let project = props
        .projects
        .projects
        .iter()
        .position(|listed| listed.id == project.id)
        .expect("the project is one of the list's");
    let members = Rc::new(members);
    let build_props = Rc::clone(&props);
    let build_members = Rc::clone(&members);
    let column = crate::ui_controls::culled_column(keys, move |at| {
        MemberViews {
            project: &build_props.projects.projects[project],
            nav: &build_props.nav,
            menus: ProjectMenus {
                selected_undeletable,
                ..build_props.project_menus()
            },
            selection,
            drawn_followed_card: build_props.drawn_followed_card,
            modal_open,
        }
        .view(build_members[at])
    })
    .estimate(WORKTREE_ROW_HEIGHT)
    .section(list.top + PROJECT_HEADER_HEIGHT);
    // Under a dialog no row takes the keyboard.
    if modal_open {
        column.into()
    } else {
        column
            .controls(move |at| {
                let project = &props.projects.projects[project];
                members[at].focus_id(project, props.nav.project_bots(project.id))
            })
            .into()
    }
}

fn member_rows(members: Vec<Member>, views: &MemberViews<'_>) -> Element<'static, SidebarAction> {
    let MemberViews {
        project,
        nav,
        modal_open,
        ..
    } = *views;
    let ids = members
        .iter()
        .map(|member| member.row(project, &[]))
        .collect();
    let disabled = project
        .channels
        .iter()
        .filter(|channel| channel.deletion == Some(RowDeletion::Deleting))
        .map(|channel| SelectionRow::Channel(channel.id))
        .chain(
            project
                .worktrees
                .iter()
                .filter(|worktree| worktree.deletion == Some(RowDeletion::Deleting))
                .map(|worktree| SelectionRow::Worktree(project.id, worktree.id)),
        )
        // A pane row is a way to a pane, not a destination with a place in
        // the project's order.
        .chain(project.panes.iter().map(|card| SelectionRow::Card(card.id)))
        .collect();
    let content =
        widget::column::with_children(members.into_iter().map(|member| views.view(member)))
            .width(Length::Fill);
    RowInteraction::members(
        content.into(),
        project.id,
        ids,
        disabled,
        !modal_open && nav.query.trim().is_empty(),
    )
}

/// The selection a project header draws. A current channel names the place
/// more exactly than the header, so the header does not light up for it,
/// whether or not the filter draws that channel's row; nor for a current
/// pane whose row the list draws. A checkout whose row is hidden names no
/// place the list draws, so the project stands in for it.
pub(super) fn header_selection(
    project: &SidebarProject,
    nav: &NavigationListState,
    drawn_followed_card: Option<CardId>,
    selection: Option<SidebarSelection>,
) -> Option<SidebarSelection> {
    let lists_panes = nav.lists_panes(project);
    let named_by_row = project.channels.iter().any(|channel| channel.selected)
        || project
            .panes
            .iter()
            .any(|card| drawn_followed_card == Some(card.id) && nav.draws_pane(project, card));
    match selection.filter(|_| !named_by_row)? {
        SidebarSelection::Worktree { project_id, .. } if lists_panes => {
            Some(SidebarSelection::Project(project_id))
        }
        selection => Some(selection),
    }
}

/// A project's news that none of the channel and pane rows drawn under it
/// shows: news of a pane a search leaves out, or of no pane at all. Folder
/// roots and hidden checkouts need this on their header, or nobody shows it.
pub(super) fn undrawn_attention<'a>(
    nav: &NavigationListState,
    project: ProjectId,
    channels: impl Iterator<Item = &'a SidebarChannel>,
    cards: impl Iterator<Item = &'a SidebarCard>,
) -> AttentionSummary {
    // Only what the project's own count holds of the channels comes off it,
    // once: a channel can show a conversation the project does not count,
    // and two channels the same one, and taking that off again would hide
    // news of the project's own (#3558).
    let mut drawn = nav.channels_share_of_project(channels);
    for card in cards {
        drawn.add(card.attention);
    }
    nav.project_attention(project).without(drawn)
}

/// `found` is the list this is part of while a search is what it lists.
pub(super) fn project_view<'a>(
    project: &FilteredProject<'a>,
    expanded: bool,
    compact: bool,
    selection: Option<SidebarSelection>,
    modal_open: bool,
    sticky_viewport: row_interaction::StickyViewport,
    found: Option<FoundIn<'_>>,
) -> Element<'static, SidebarAction> {
    let entity = project.project;
    let nav = project.nav;
    let chrome = &entity.chrome;
    let project_id = entity.id;
    if let Some(stand_in) = entity.stand_in() {
        return unreachable_project(project, stand_in, compact, modal_open, sticky_viewport);
    }
    let selection = header_selection(entity, nav, project.drawn_followed_card, selection);
    if compact {
        return compact_project(project, expanded, selection, modal_open, sticky_viewport);
    }

    // Folded, none of its checkouts is among the rows drawn.
    let has_children = (nav.filter == SidebarFilter::All
        && nav.shows_checkouts(project_id)
        && !entity.worktrees.is_empty())
        || !project.channels.is_empty()
        || !project.cards.is_empty()
        || !project.bots.is_empty();
    let attention_list = nav.filter == SidebarFilter::Attention;
    // Collapsed headers keep the aggregate over all children. The Attention
    // list gives every pane and channel it counts a row of its own, so an
    // expanded header there repeats none of it. Otherwise an expanded header
    // says only what none of the rows drawn under it does: a Folder root,
    // which has no row in the sidebar, whatever the checkout
    // display, and for hidden checkouts news of a pane a search leaves out
    // or of no pane at all.
    let header_attention = if !expanded {
        nav.shown_attention(nav.project_attention(project_id))
    } else if attention_list {
        AttentionSummary::default()
    } else if nav.lists_panes(entity) || entity.kind == ProjectKind::Folder {
        undrawn_attention(
            nav,
            project_id,
            project.channels.iter().copied(),
            project.cards.iter().copied(),
        )
    } else if !nav.shows_checkouts(project_id) {
        nav.project_attention(project_id)
    } else {
        AttentionSummary::default()
    };
    // A folded header speaks for every row under it, loop marks and what
    // stopped chats left too, and a Folder's for its root, which has no row
    // of its own.
    let speaks_for = if !expanded {
        Some(ChatRow::Project(project_id))
    } else if entity.kind == ProjectKind::Folder && !attention_list {
        Some(ChatRow::Worktree(project_id, folder_root(entity)))
    } else {
        None
    };
    let unfinished = speaks_for.and_then(|row| nav.row_unfinished(row));
    let background = speaks_for.and_then(|row| nav.row_background(row));
    let scheduled = speaks_for
        .and_then(|row| nav.row_schedule(row))
        .filter(|_| header_attention.state().is_none());
    let contents = (!expanded).then(|| {
        let (others, noun) = if nav.lists_panes(entity) {
            (entity.panes.len(), "pane")
        } else {
            (entity.worktrees.len(), "worktree")
        };
        folded_contents(
            entity.channels.len(),
            others,
            noun,
            nav.project_bots(project_id).len(),
        )
    });
    let folded_bots: &[&SidebarBot] = if expanded { &[] } else { &project.bots };
    let bots_need = bots::folded_need(folded_bots);

    // A search shows what it finds whether or not the project is folded, so
    // folding would do nothing but surprise the person once it ends.
    let foldable = has_children && !nav.has_search_query();
    let disclosure: Element<'static, SidebarAction> = if foldable {
        crate::ui_controls::icon_button(
            if expanded {
                Icon::ChevronDown
            } else {
                Icon::ChevronRight
            },
            if expanded {
                chrome.collapse_name.to_string()
            } else {
                chrome.expand_name.to_string()
            },
        )
        .on_press_maybe(gated(SidebarAction::ToggleProject(project_id), modal_open))
        .id(chrome.toggle_id.clone())
        .into()
    } else {
        cosmic::iced::widget::Space::new()
            .width(Length::Fixed(ICON_CONTROL_SIZE))
            .height(Length::Fixed(ICON_CONTROL_SIZE))
            .into()
    };
    let add_channel = icon_action(
        Icon::ChannelAdd,
        chrome.new_channel_name.to_string(),
        gated(SidebarAction::NewChannel { project_id }, modal_open),
        chrome.new_channel_id.clone(),
    );
    // The indicator sits beside the header's control rather than in it, and
    // its name already says it, so assistive technology hears it once, as
    // part of the control it describes. The adjacent identity's tooltip shows
    // the project path.
    // Folded, the header speaks for every row under it, so its unread mark
    // stands for their work; open, the rows show their own.
    let unfinished_mark = unfinished_status(unfinished, header_attention);
    let bots_news = bots::folded_news(folded_bots, header_marks(unfinished, header_attention));
    let indicator = if let Some(news) = bots_news {
        Some(crate::interaction::tooltip(
            in_slot(bots::news_mark(news)),
            bots_need.clone().unwrap_or_default(),
        ))
    } else if let Some(left) = unfinished
        && let Some(status) = unfinished_mark
    {
        // The mark stands for the header's news as well, which it hides.
        let news = Unfinished::news(unfinished, header_attention);
        Some(crate::interaction::tooltip(
            status.element,
            if news.is_empty() {
                left.described.to_string()
            } else {
                format!("{}\n{news}", left.described)
            },
        ))
    } else if expanded {
        attention_indicator(header_attention)
    } else {
        folded_project_indicator(header_attention)
    };
    let indicator = indicator.or_else(|| {
        scheduled.map(|scheduled| {
            crate::interaction::tooltip(scheduled_status().element, scheduled_line(scheduled))
        })
    });
    let failure = entity.read_failure();
    let commands = project
        .movable
        .then(|| project_grip(entity, modal_open))
        .into_iter()
        // A new channel needs the folder that could not be read.
        .chain(failure.is_none().then_some(add_channel))
        .collect::<Vec<_>>();
    let controls = commands.len() + 1;
    let project_identity = project_identity_row(
        entity,
        selection == Some(SidebarSelection::Project(project_id)),
        modal_open,
        false,
        &nav.query,
        ProjectIdentityDetails {
            contents: contents.as_deref(),
            scheduled,
            attention: header_attention,
            unfinished,
            background,
            bots: bots_need.as_deref(),
            name_edge: project.name_edge,
            rest: controls as f32 * ICON_CONTROL_SIZE
                + indicator
                    .as_ref()
                    .map_or(0.0, |_| space::XS + ROW_STATUS_WIDTH),
        },
    );
    let project_identity = folding_heading(project_identity, foldable.then_some(expanded));
    let mut identity = widget::row::with_children(vec![project_identity])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .width(Length::Fill);
    if let Some(indicator) = indicator {
        identity = identity.push(crate::ui_controls::decorative(indicator));
    }
    let header = project_header_row(identity.into(), commands, disclosure);
    let header = project_menu(header, project, None, modal_open);
    let header =
        RowInteraction::selectable(header, SelectionRow::Project(project_id), nav, !modal_open);
    let mut column = widget::column::with_capacity(project.worktrees.len() + 2);
    if let Some(reason) = failure {
        // Folded or not, because folding puts away the project's rows, and
        // this is the state of the project itself.
        let show_close_panes = nav.project_has_open_panes(entity);
        let close_panes = show_close_panes
            .then_some(SidebarAction::CloseProjectPanes {
                project_id: entity.id,
            })
            .and_then(|action| gated(action, modal_open));
        let recovery = recovery_actions(
            &entity.name,
            unreadable_description(&entity.name, reason, entity.reloading),
            entity.reloading,
            retry_project(entity).and_then(|action| gated(action, modal_open)),
            show_close_panes,
            close_panes,
            Some(chrome.close_panes_id.clone()),
            gated(remove_project(entity), modal_open),
            Some(chrome.retry_id.clone()),
        );
        let detail = entity.read_failure_detail().map(|text| ErrorDetail {
            project_name: &entity.name,
            text,
            open: nav.project_error_details_open(entity.id),
            toggle: gated(
                SidebarAction::ToggleProjectErrorDetails(entity.id),
                modal_open,
            ),
            id: Some(chrome.error_details_id.clone()),
        });
        column = column.push(
            widget::container(reason_block(
                unreadable_caption(reason),
                Some(recovery),
                detail,
            ))
            .padding(Padding::ZERO.bottom(space::XS)),
        );
    }
    let requests = request_rows(nav.project_requests(project_id), false, modal_open);
    for row in requests.chain(operation_rows(entity, modal_open)) {
        column = column.push(row);
    }

    if expanded {
        let ranked = !project_filter_query(nav, false).is_empty();
        if !ranked && !project.bots.is_empty() {
            column = column.push(bot_rows(
                project.bots.iter().copied(),
                nav,
                false,
                modal_open,
            ));
        }
        let views = MemberViews {
            project: entity,
            nav,
            menus: project.menus,
            selection,
            drawn_followed_card: project.drawn_followed_card,
            modal_open,
        };
        let members = if ranked {
            Member::all_ranked(project)
        } else {
            let mut members = Member::all(project);
            ordered_members(&mut members, entity, nav, false, |member| {
                member.row(entity, &[])
            });
            members
        };
        if let Some(found) = found {
            column = column.push(found_rows(members, &views, found));
        } else if has_worktree_group(entity, nav) {
            let primary = primary_worktree_id(entity);
            let (grouped, top): (Vec<_>, Vec<_>) = members
                .into_iter()
                .partition(|member| member_is_grouped(primary, member.row(entity, &[])));
            column = column.push(member_rows(top, &views));
            column = column.push(worktree_group_row(entity, nav, false, modal_open));
            column = column.push(member_rows(grouped, &views));
        } else {
            column = column.push(member_rows(members, &views));
        }
    }

    RowInteraction::group(header, column.into(), sticky_viewport)
}

/// A listed project's header with its context menu. One that could not be
/// read offers what any unreadable project's does, Try again and Remove,
/// since the rest of the menu works on the folder. `fold` says whether the
/// project is unfolded, where the menu is what folds it.
pub(super) fn project_menu(
    header: Element<'static, SidebarAction>,
    project: &FilteredProject<'_>,
    fold: Option<bool>,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let (entity, nav) = (project.project, project.nav);
    if entity.read_failure().is_some() {
        let close_panes =
            nav.project_has_open_panes(entity)
                .then_some(SidebarAction::CloseProjectPanes {
                    project_id: entity.id,
                });
        let (fold_label, fold_icon) = if fold == Some(true) {
            ("Collapse", Icon::ChevronDown)
        } else {
            ("Expand", Icon::ChevronRight)
        };
        let folds = fold.map(|_| SidebarAction::ToggleProject(entity.id));
        return stand_in_menu(
            header,
            [
                (fold_label, fold_icon, folds),
                ("Try again", Icon::Refresh, retry_project(entity)),
                ("Rename project", Icon::Rename, Some(rename_project(entity))),
                ("Close panes", Icon::Close, close_panes),
                ("Remove project", Icon::Delete, Some(remove_project(entity))),
            ]
            .map(|(label, icon, action)| {
                (
                    label,
                    icon,
                    action.and_then(|action| gated(action, modal_open)),
                )
            }),
        );
    }
    context_controls_with_display(
        header,
        entity.id,
        None,
        modal_open,
        entity.kind == ProjectKind::Git,
        true,
        entity.github_offer(),
        ProjectMenus {
            pull_requests: entity
                .lists_pull_requests()
                .then(|| entity.reviews_requested()),
            fold,
            ..project.menus
        },
        nav.rows.group_size(SelectionRow::Project(entity.id)),
        nav.checkout_choices(entity.id),
        root_offers(entity, nav),
    )
}

/// The key a Folder's root goes by, which has no worktree row.
pub(super) fn folder_root(project: &SidebarProject) -> WorktreeId {
    folder_root_of(project.id)
}

pub(super) fn folder_root_of(project: ProjectId) -> WorktreeId {
    WorktreeId::from_uuid(project.as_uuid())
}

/// What the chats in a Folder's root leave its header to offer, which no
/// other row can.
fn root_offers(project: &SidebarProject, nav: &NavigationListState) -> RowOffers {
    if project.kind != ProjectKind::Folder {
        return RowOffers::default();
    }
    let root = folder_root(project);
    RowOffers {
        unread: nav.worktree_attention(project.id, root).unread != 0,
        unfinished: nav
            .row_unfinished(ChatRow::Worktree(project.id, root))
            .is_some_and(|left| left.settles),
    }
}

/// Stable identity independent of process hashes, theme, load order, and IDs.
pub(super) fn project_identity(name: &str) -> (String, cosmic::iced::Color) {
    let letters: Vec<_> = name.chars().filter(|ch| ch.is_alphanumeric()).collect();
    let initials = match (letters.first(), letters.last()) {
        (Some(first), Some(last)) if letters.len() > 1 => format!("{first}{last}"),
        (Some(first), _) => first.to_string(),
        _ => "?".to_owned(),
    }
    .to_uppercase();
    let hash = name.bytes().fold(2_166_136_261u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(16_777_619)
    });
    // Saturated, moderately dark colours support white text in either theme.
    let hue = (hash % 360) as f32 / 60.0;
    let x = 0.40 * (1.0 - (hue % 2.0 - 1.0).abs());
    let (r, g, b) = match hue as u8 {
        0 => (0.40, x, 0.0),
        1 => (x, 0.40, 0.0),
        2 => (0.0, 0.40, x),
        3 => (0.0, x, 0.40),
        4 => (x, 0.0, 0.40),
        _ => (0.40, 0.0, x),
    };
    (
        initials,
        cosmic::iced::Color::from_rgb(r + 0.08, g + 0.08, b + 0.08),
    )
}

pub(super) fn compact_project_identity(
    project: &SidebarProject,
    selected: bool,
    modal_open: bool,
    nav: &NavigationListState,
    badge: Option<AttentionSummary>,
    speaks_for: Option<ChatRow>,
    folded_bots: &[&SidebarBot],
) -> Element<'static, SidebarAction> {
    let unfinished = speaks_for.and_then(|row| nav.row_unfinished(row));
    let background = speaks_for.and_then(|row| nav.row_background(row));
    let scheduled = speaks_for.and_then(|row| nav.row_schedule(row));
    let (initials, color) = project_identity(&project.name);
    let chip = rail::project_chip(project.avatar.as_ref(), initials, color, false);
    let news = Unfinished::news(unfinished, nav.project_attention(project.id));
    let mut description = project.name.clone();
    let failure = project.read_failure().map(unreadable_caption);
    let unreadable = failure.is_some();
    for worktree in &project.worktrees {
        use std::fmt::Write as _;
        let selected = nav.selection
            == Some(SidebarSelection::Worktree {
                project_id: project.id,
                worktree_id: worktree.id,
            });
        let _ = write!(
            description,
            "\n{}{}",
            if selected { "Selected " } else { "" },
            worktree.label(),
        );
        // What the last read found is out of date once a read fails.
        if !unreadable {
            let status = if worktree.dirty.is_some() {
                status_summary(
                    worktree.detached,
                    worktree.locked,
                    worktree.dirty.as_ref(),
                    worktree.untracked_omitted,
                    worktree.ahead,
                    worktree.behind,
                )
            } else {
                // A device is asked for the changes of the checkouts on screen
                // alone; the rest is known without asking.
                [(worktree.detached, "detached"), (worktree.locked, "locked")]
                    .into_iter()
                    .filter_map(|(holds, name)| holds.then_some(name))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            if !status.is_empty() {
                let _ = write!(description, ": {status}");
            }
        }
        let worktree_news = nav
            .worktree_attention(project.id, worktree.id)
            .description();
        if !worktree_news.is_empty() {
            description.push_str(", ");
            description.push_str(&worktree_news);
        }
    }
    if !news.is_empty() {
        description.push('\n');
        description.push_str(&news);
    }
    // The tooltip names the project and says what is going on in it; the
    // per-worktree breakdown is for a screen reader, which cannot glance at
    // the rows below.
    let mut tip = project.name.clone();
    if !news.is_empty() {
        tip.push('\n');
        tip.push_str(&news);
    }
    for line in failure
        .into_iter()
        .chain(unfinished.map(|left| left.described.to_string()))
        .chain(bots::folded_need(folded_bots))
        .chain(background.map(str::to_owned))
        .chain(scheduled.map(scheduled_line))
    {
        description.push('\n');
        description.push_str(&line);
        tip.push('\n');
        tip.push_str(&line);
    }
    let grid = RowGrid::project(true);
    let mut badges = badge.map_or_else(rail::Badges::default, |summary| {
        rail::Badges::folded(nav.shown_attention(summary))
    });
    if let Some(news) = bots::folded_news(folded_bots, badges) {
        badges = rail::Badges {
            news: Some(news),
            activity: None,
        };
    }
    let control = grid
        .control(
            grid.rail(
                chip,
                badges.warned(unreadable).scheduled(scheduled.is_some()),
            ),
            selected,
        )
        .id(project.chrome.open_id.clone())
        .name(description)
        .on_press_maybe(
            project_heading_action(project).and_then(|action| gated(action, modal_open)),
        );
    grid.mount(crate::interaction::tooltip_beside(control, tip))
}

fn compact_project<'a>(
    project: &FilteredProject<'a>,
    expanded: bool,
    selection: Option<SidebarSelection>,
    modal_open: bool,
    sticky_viewport: row_interaction::StickyViewport,
) -> Element<'static, SidebarAction> {
    let entity = project.project;
    let nav = project.nav;
    let selected = matches!(
        selection,
        Some(SidebarSelection::Project(project_id))
            | Some(SidebarSelection::Worktree { project_id, .. })
            | Some(SidebarSelection::PullRequest { project_id, .. })
            if project_id == entity.id
    );
    let selection = if entity.channels.iter().any(|channel| channel.selected) {
        None
    } else {
        selection
    };
    let mut column = widget::column::with_capacity(project.worktrees.len() + 1).width(Length::Fill);
    let requests = nav.project_requests(entity.id);
    for row in
        request_rows(requests, true, modal_open).chain(compact_operation_rows(entity, modal_open))
    {
        column = column.push(row);
    }
    let searching_compact = !project_filter_query(nav, true).is_empty();
    let drawn_channels: Vec<(&SidebarChannel, usize)> = project
        .channels
        .iter()
        .enumerate()
        .filter(|(_, channel)| expanded && compact_rail_shows_channel(nav, channel))
        .map(|(index, &channel)| {
            (
                channel,
                project
                    .channel_ranks
                    .get(index)
                    .copied()
                    .unwrap_or(usize::MAX),
            )
        })
        .collect();
    let query: Arc<str> = Arc::from(nav.query.as_str());
    let channel_elements = drawn_channels.iter().map(|&(channel, rank)| {
        let row = SelectionRow::Channel(channel.id);
        let element = RowInteraction::channel(
            retained_channel_view(
                entity,
                channel,
                nav.channel_listing(channel),
                nav.shown_attention(channel.attention),
                modal_open,
                true,
                nav.rows.group_size(row),
                Arc::clone(&query),
                nav.channel_offers(channel.id),
            ),
            channel,
            nav,
            !modal_open && channel.deletion != Some(RowDeletion::Deleting),
        );
        ((row, element), rank)
    });
    let worktree_elements = project
        .worktrees
        .iter()
        .enumerate()
        .filter(|(_, worktree)| expanded && compact_rail_shows_worktree(nav, entity.id, worktree))
        .map(|(index, &worktree)| {
            let row = SelectionRow::Worktree(entity.id, worktree.id);
            let element = RowInteraction::selectable(
                worktree_view(
                    entity,
                    worktree,
                    entity.is_primary_worktree(&worktree.path),
                    selection,
                    modal_open,
                    entity.github_offer(),
                    project.menus,
                    nav.worktree_row_state(entity.id, worktree.id),
                    true,
                    nav.rows.group_size(row),
                    &nav.query,
                    !nav.hide_worktree_changes_icons,
                ),
                row,
                nav,
                !modal_open && worktree.deletion != Some(RowDeletion::Deleting),
            );
            let rank = project
                .worktree_ranks
                .get(index)
                .copied()
                .unwrap_or(usize::MAX);
            ((row, element), rank)
        });
    let card_elements =
        project
            .cards
            .iter()
            .enumerate()
            .filter(|_| expanded)
            .map(|(index, &card)| {
                let row = SelectionRow::Card(card.id);
                let element = card_view(
                    Some(entity),
                    card,
                    nav,
                    project.drawn_followed_card,
                    modal_open,
                    true,
                );
                let rank = project.card_ranks.get(index).copied().unwrap_or(usize::MAX);
                ((row, element), rank)
            });
    let drawn_bots: Vec<_> = project
        .bots
        .iter()
        .enumerate()
        .filter(|(_, bot)| expanded && compact_rail_shows_bot(nav, bot))
        .map(|(index, &bot)| {
            let rank = project.bot_ranks.get(index).copied().unwrap_or(usize::MAX);
            (bot, rank)
        })
        .collect();
    let draws_bots = !drawn_bots.is_empty();
    let members = if searching_compact {
        super::chrome::merge_ranked_members(
            channel_elements,
            worktree_elements,
            card_elements,
            drawn_bots.into_iter().map(|(bot, rank)| {
                let element = project_bot_row(bot, nav, true, modal_open);
                ((SelectionRow::Bot(bot.id), element), rank)
            }),
            entity,
            nav,
            |(row, _)| *row,
        )
    } else {
        if draws_bots {
            let bots = drawn_bots.into_iter().map(|(bot, _)| bot);
            column = column.push(bot_rows(bots, nav, true, modal_open));
        }
        let mut members: Vec<_> = channel_elements
            .chain(worktree_elements)
            .chain(card_elements)
            .map(|(entry, _)| entry)
            .collect();
        ordered_members(&mut members, entity, nav, true, |(row, _)| *row);
        members
    };
    let drawn_channels: Vec<&SidebarChannel> = drawn_channels
        .into_iter()
        .map(|(channel, _)| channel)
        .collect();
    let has_children =
        !members.is_empty() || draws_bots || !entity.operations.is_empty() || !requests.is_empty();
    // Drawn children carry their own badges, so only an empty group needs
    // the full project aggregate. In All, a Folder root has no row of its
    // own and hidden checkouts leave their panes' rows, so the chip keeps
    // what no drawn channel or pane carries. The Attention list draws every
    // row it counts, in its main section or Working, so its chip
    // repeats none of them, as the expanded header does not.
    let badge = if members.is_empty() {
        Some(nav.project_attention(entity.id))
    } else if nav.lists_panes(entity)
        || (entity.kind == ProjectKind::Folder && nav.filter == SidebarFilter::All)
    {
        Some(undrawn_attention(
            nav,
            entity.id,
            drawn_channels.iter().copied(),
            project.cards.iter().copied(),
        ))
    } else {
        None
    };
    // A chip with nothing under it speaks for every row it folds, and a
    // Folder's in All for its root.
    let speaks_for = if members.is_empty() {
        Some(ChatRow::Project(entity.id))
    } else if entity.kind == ProjectKind::Folder && nav.filter == SidebarFilter::All {
        Some(ChatRow::Worktree(entity.id, folder_root(entity)))
    } else {
        None
    };
    // The chip opens the project's page and has no chevron beside it.
    let foldable = !searching_compact
        && (!entity.channels.is_empty()
            || !project.cards.is_empty()
            || !project.bots.is_empty()
            || (nav.filter == SidebarFilter::All
                && nav.shows_checkouts(entity.id)
                && !entity.worktrees.is_empty()));
    let header = project_menu(
        folding_heading(
            compact_project_identity(
                entity,
                selected,
                modal_open,
                nav,
                badge,
                speaks_for,
                if expanded { &[] } else { &project.bots },
            ),
            foldable.then_some(expanded),
        ),
        project,
        foldable.then_some(expanded),
        modal_open,
    );
    let header =
        RowInteraction::selectable(header, SelectionRow::Project(entity.id), nav, !modal_open);
    let primary = primary_worktree_id(entity);
    let mut group_pending = expanded && has_worktree_group(entity, nav);
    for (row, member) in members {
        if group_pending && member_is_grouped(primary, row) {
            column = column.push(worktree_group_row(entity, nav, true, modal_open));
            group_pending = false;
        }
        column = column.push(member);
    }
    if group_pending {
        column = column.push(worktree_group_row(entity, nav, true, modal_open));
    }
    rail::group(
        RowInteraction::group(header, column.into(), sticky_viewport),
        has_children,
    )
}

/// How strongly a navigation row draws where no state color claims it.
///
/// A worktree or channel with an open pane, or with unread news, is
/// somewhere the user has a reason to be, so its glyph keeps full strength;
/// one with nothing open is idle, and only its glyph recedes. The label is
/// what the user reads and navigates by, so an idle row keeps it at full
/// contrast: in a long-lived workspace most rows are idle, and greying every
/// one of their names made ordinary content look disabled. Live work is
/// told by the provider mark, the spinner and the badges, not by the name.
///
/// A row receding as a whole, label too, says something transient about it:
/// it is being deleted, or the Attention list keeps it after it was dealt
/// with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowInk {
    Full,
    /// Nothing open and nothing new: a quieter glyph, a full-strength label.
    Idle,
    /// Receding as a whole, glyph and label.
    Muted,
}

impl RowInk {
    pub(super) fn of(has_panes: bool, unread: bool) -> Self {
        if has_panes || unread {
            Self::Full
        } else {
            Self::Idle
        }
    }

    pub(super) fn listed(self, listing: Listing) -> Self {
        match listing {
            Listing::Live => self,
            Listing::Read | Listing::Handled => Self::Muted,
        }
    }

    /// Whether the glyph steps back from the label's full strength.
    pub(super) fn quiet_glyph(self) -> bool {
        self != Self::Full
    }

    pub(super) fn icon_color(self, theme: &cosmic::Theme) -> cosmic::iced::Color {
        if self.quiet_glyph() {
            design::muted_icon_color(theme)
        } else {
            theme.current_container().on.into()
        }
    }

    pub(super) fn text_class(self) -> theme::Text {
        match self {
            Self::Full | Self::Idle => theme::Text::default(),
            Self::Muted => theme::Text::Custom(design::muted_text),
        }
    }
}

/// How the Attention filter lists a row. A row kept because it was dealt
/// with under Attention holds its place but recedes, label and glyph, since
/// it is no longer news.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Listing {
    /// Listed, if at all, for what the row is now.
    #[default]
    Live,
    /// Kept because the user read its update.
    Read,
    /// Kept because its waiting agent carried on. Who answered it, if anyone
    /// did, is not known here.
    Handled,
}

impl Listing {
    /// Spoken after the row's name, as the muted ink shows it.
    fn accessible_suffix(self) -> &'static str {
        match self {
            Self::Live => "",
            Self::Read => ", read",
            Self::Handled => ", handled",
        }
    }
}

/// A row outside the channels that speaks for chats: that its idle ones will
/// run again by themselves, what its resting ones left running, and what its
/// stopped ones left unfinished. See
/// [`SidebarState::chat_rows`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ChatRow {
    /// A worktree's row, or a checkout's.
    Worktree(ProjectId, WorktreeId),
    /// The folded Worktrees row, which speaks for the linked worktrees' rows.
    Worktrees(ProjectId),
    /// A folded project's header, which speaks for every row under it.
    Project(ProjectId),
    /// A pane's own row.
    Card(CardId),
}

/// Everything a worktree row draws about the agents and panes in it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct WorktreeRowState {
    pub(super) attention: AttentionSummary,
    pub(super) unread: bool,
    pub(super) activity: Option<crate::agent::ActivityState>,
    pub(super) has_panes: bool,
    /// What its idle chats will run by themselves; see [`ChatRow`].
    pub(super) scheduled: Option<Arc<str>>,
    /// What its stopped chats left unfinished.
    pub(super) unfinished: Option<Unfinished>,
    /// What its chats left running while they do nothing themselves.
    pub(super) background: Option<Arc<str>>,
    /// When its chats were last at work, once none is.
    pub(super) last_active: Option<u64>,
    /// It is one of the rows picked with Ctrl or Shift.
    pub(super) picked: bool,
}

impl WorktreeRowState {
    fn ink(&self) -> RowInk {
        RowInk::of(self.has_panes, self.unread)
    }
}

/// The color a navigation row's leading glyph takes.
///
/// Worktree pull requests retain their state colors; channel identity stays
/// neutral, with activity shown separately in the indicator slot. Small and
/// `Copy` so the style closure resolves it against the drawing theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GlyphTone {
    Ink(RowInk),
    PullRequest(PullRequestTone),
}

impl GlyphTone {
    pub(super) fn color(self, theme: &cosmic::Theme) -> cosmic::iced::Color {
        match self {
            Self::Ink(ink) => ink.icon_color(theme),
            Self::PullRequest(tone) => tone.color(theme),
        }
    }
}

pub(super) fn channel_ink(channel: &SidebarChannel, listing: Listing) -> RowInk {
    deletion_ink(
        RowInk::of(channel.has_panes, channel.unread).listed(listing),
        channel.deletion.as_ref(),
    )
}

/// The kind of workspace a row stands for, which decides the glyph it leads
/// with wherever it is drawn.
#[derive(Debug, Clone, Copy)]
pub(super) enum WorkspaceGlyph<'a> {
    Channel,
    Worktree(&'a SidebarWorktree),
}

impl WorkspaceGlyph<'_> {
    fn icon(self) -> widget::icon::Handle {
        match self {
            Self::Channel => Icon::Channel.handle(),
            Self::Worktree(worktree) => worktree
                .chrome
                .pull_request
                .as_ref()
                .map_or_else(worktree_icon, pull_request_icon),
        }
    }

    /// A channel's identity stays neutral, its activity shown beside it; a
    /// worktree's pull request keeps its state's tone.
    pub(super) fn tone(self, ink: RowInk) -> GlyphTone {
        match self {
            Self::Channel => GlyphTone::Ink(ink),
            Self::Worktree(worktree) => worktree_glyph_tone(
                worktree.chrome.pull_request.as_ref().map(pull_request_tone),
                ink,
            ),
        }
    }
}

/// The glyph a channel or worktree row leads with, in the row's `ink`. Every
/// row and mark for a workspace draws its glyph with it, so a workspace looks
/// the same wherever it is drawn.
fn row_glyph<'a, Message: 'a>(
    kind: WorkspaceGlyph<'_>,
    ink: RowInk,
    size: u16,
) -> widget::Container<'a, Message, cosmic::Theme> {
    toned_glyph(kind.icon(), kind.tone(ink), size)
}

/// A workspace the sidebar lists, for drawing its row's glyph elsewhere.
#[derive(Debug, Clone, Copy)]
pub enum WorkspaceMark<'a> {
    /// A folder project, opened as a whole.
    Project(&'a SidebarProject),
    /// A folder outside any project.
    Folder,
    /// A worktree, or `None` for one no longer in the model, which keeps
    /// the plain worktree glyph.
    Worktree(Option<&'a SidebarWorktree>),
    /// A channel, or `None` for one no longer in the model, which keeps the
    /// plain channel glyph.
    Channel(Option<&'a SidebarChannel>),
    /// A bot, by its name.
    Bot(&'a str),
}

/// The glyph the expanded sidebar leads a workspace's row with, in its
/// column: a folder project's avatar, a worktree's pull request or branch,
/// and a channel's members or else its chat glyph. The workspace switcher
/// draws its rows with it, so a workspace is recognised by the same mark in
/// both places.
pub fn workspace_mark<Message: 'static>(
    mark: WorkspaceMark<'_>,
    ink: RowInk,
) -> Element<'static, Message> {
    let glyph = match mark {
        WorkspaceMark::Bot(name) => super::bots::bot_chip(name, f32::from(ROW_ICON_SIZE), false),
        WorkspaceMark::Project(project) => {
            crate::ui_controls::project_icon(project.avatar.as_ref(), ROW_ICON_SIZE)
        }
        WorkspaceMark::Folder => crate::ui_controls::project_icon(None, ROW_ICON_SIZE),
        WorkspaceMark::Worktree(Some(worktree)) => worktree_status_glyph(worktree, false, ink),
        WorkspaceMark::Worktree(None) => {
            ink_glyph(worktree_icon(), ink, CHILD_ROW_ICON_SIZE).into()
        }
        WorkspaceMark::Channel(channel) => channel
            .and_then(|channel| members::view(&channel.members, members::Ground::Row, ink))
            .unwrap_or_else(|| row_glyph(WorkspaceGlyph::Channel, ink, CHILD_ROW_ICON_SIZE).into()),
    };
    widget::container(glyph)
        .center_x(Length::Fixed(ROW_ICON_WIDTH))
        .into()
}

/// Any other glyph that stands in a row's glyph column, in the row's `ink`.
fn ink_glyph<'a, Message: 'a>(
    icon: widget::icon::Handle,
    ink: RowInk,
    size: u16,
) -> widget::Container<'a, Message, cosmic::Theme> {
    toned_glyph(icon, GlyphTone::Ink(ink), size)
}

fn toned_glyph<'a, Message: 'a>(
    icon: widget::icon::Handle,
    tone: GlyphTone,
    size: u16,
) -> widget::Container<'a, Message, cosmic::Theme> {
    widget::container(widget::icon(icon).size(size)).class(theme::Container::custom(move |theme| {
        cosmic::iced::widget::container::Style {
            // Resolved here, against the theme this frame is drawing with: this
            // builder runs once per visible row, and reaching for
            // `cosmic::theme::active()` locked the process-global theme and
            // cloned it that many times per frame.
            icon_color: Some(tone.color(theme)),
            ..Default::default()
        }
    }))
}

/// A neutral pull request carries no news, so its glyph follows the row's ink
/// like the plain worktree glyph it stands in for. A draft is always drawn
/// quiet: beside open rows that sets it apart, and beside idle rows, whose
/// glyphs are just as quiet, its draft glyph's shape is what tells it apart.
pub(super) fn worktree_glyph_tone(pull_request: Option<PullRequestTone>, ink: RowInk) -> GlyphTone {
    match pull_request {
        None | Some(PullRequestTone::Neutral) => GlyphTone::Ink(ink),
        Some(tone) => GlyphTone::PullRequest(tone),
    }
}

/// The one live indicator a channel row shows in its reserved slot.
///
/// Attention outranks the chat count: a channel whose agent is working or
/// waiting is the reason to look at the sidebar at all, and the count stays in
/// the row's accessible name and tooltip either way. A chat the provider will
/// run again by itself is next: without its mark a looping chat reads as
/// finished.
pub(super) fn channel_status(
    attention: AttentionSummary,
    unfinished: Option<&Unfinished>,
    chats: usize,
    scheduled: Option<&str>,
) -> Option<RowStatus<SidebarAction>> {
    unfinished_status(unfinished, attention)
        .or_else(|| attention_status(attention, StatusTooltip::Row))
        .or_else(|| scheduled.map(|_| scheduled_status()))
        .or_else(|| {
            (chats > 1).then(|| {
                let label = rail::count_label(chats);
                RowStatus {
                    width_bound: crate::ui_controls::count_badge_width_bound(&label),
                    // The row's name says how many chats it holds.
                    element: crate::ui_controls::decorative(crate::ui_controls::count_badge(
                        label,
                        Default::default(),
                    )),
                }
            })
        })
}

/// The one mark at the end of a worktree or checkout row: the most pressing
/// thing about it. What needs the user comes first, then what its agents do,
/// then its branch's review and checks, then the rest. Only what an agent
/// left running gives way to a review or a failed check, and what may not be
/// finished to a failed check alone. The row's tooltip and accessible name say
/// all of it.
pub(super) fn worktree_status(
    worktree: &SidebarWorktree,
    row_state: &WorktreeRowState,
    primary: bool,
    unreadable: bool,
    show_changes_icons: bool,
) -> Option<RowStatus<SidebarAction>> {
    let live = worktree_indicator(row_state);
    let attention = live.map_or_else(Default::default, WorktreeIndicator::attention);
    // Changes, reviews and checks are what the last read found, and nothing
    // brings them up to date.
    let indicators = if unreadable {
        WorktreeIndicators::default()
    } else {
        worktree_indicators(worktree)
    };
    let pull_request = indicators.pull_request;
    let checks = pull_request.and_then(SidebarPullRequest::active_checks);
    let failing = checks == Some(CheckStatus::Failing);
    let unfinished = row_state.unfinished.as_ref();
    let shown = if Unfinished::shows(unfinished, attention) {
        Some(AttentionState::Unconfirmed)
    } else {
        attention.state()
    };
    let gives_way = match shown {
        // Something left running asks nothing of anyone and can go on for
        // days, so it gives way to what the branch is held up by.
        Some(AttentionState::Background) => {
            failing || pull_request.is_some_and(SidebarPullRequest::review_requested)
        }
        // A failed check is something to act on; that work may not be
        // finished is only something to look into.
        Some(AttentionState::Unconfirmed) => failing,
        _ => false,
    };
    if let Some(status) = deletion_status(worktree.deletion.as_ref(), attention).or_else(|| {
        if gives_way {
            return None;
        }
        unfinished_status(unfinished, attention)
            .or_else(|| attention_status(attention, StatusTooltip::Row))
    }) {
        return Some(status);
    }
    let mark = |icon, label: &str, tone| status_icon(icon, label.to_owned(), tone);
    let element = if let Some(pr) = pull_request.filter(|pr| pr.review_requested()) {
        mark(
            Icon::ReviewRequired,
            if pr.review_requested_again {
                "Your review was requested again"
            } else {
                "Your review is requested"
            },
            BadgeTone::Neutral,
        )
    } else if let Some(checks @ (CheckStatus::Failing | CheckStatus::Pending)) = checks {
        check_indicator(checks)
    } else if live == Some(WorktreeIndicator::Scheduled) {
        return Some(scheduled_status());
    } else if let Some(label) = indicators.dirty.filter(|_| show_changes_icons) {
        mark(Icon::Changes, label, BadgeTone::Neutral)
    } else if checks == Some(CheckStatus::Passing) {
        check_indicator(CheckStatus::Passing)
    } else if worktree.locked {
        mark(Icon::Lock, "Locked worktree", BadgeTone::Neutral)
    } else if worktree.detached {
        mark(Icon::Info, "Detached HEAD", BadgeTone::Neutral)
    } else if primary {
        mark(Icon::Home, MAIN_CHECKOUT, BadgeTone::Neutral)
    } else {
        return None;
    };
    Some(RowStatus {
        element,
        width_bound: ROW_STATUS_WIDTH,
    })
}

/// What a project's own checkout is called, among its worktrees.
const MAIN_CHECKOUT: &str = "Main checkout";

/// What a worktree row's chats have to say; see [`worktree_status`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WorktreeIndicator {
    Attention(AttentionSummary),
    Scheduled,
}

impl WorktreeIndicator {
    fn attention(self) -> AttentionSummary {
        match self {
            Self::Attention(summary) => summary,
            Self::Scheduled => AttentionSummary::default(),
        }
    }
}

/// A worktree row's live state in words, all of it, though its mark shows
/// only the most pressing part or gives way to something else.
fn worktree_news(row_state: &WorktreeRowState) -> String {
    let attention =
        worktree_indicator(row_state).map_or_else(Default::default, WorktreeIndicator::attention);
    Unfinished::news(row_state.unfinished.as_ref(), attention)
}

pub(super) fn worktree_indicator(row_state: &WorktreeRowState) -> Option<WorktreeIndicator> {
    [
        row_state.attention,
        AttentionSummary::card(row_state.activity, row_state.unread, None),
    ]
    .into_iter()
    .find(|summary| summary.state().is_some())
    .map(WorktreeIndicator::Attention)
    .or(row_state
        .scheduled
        .is_some()
        .then_some(WorktreeIndicator::Scheduled))
}

/// What a row's tooltip and accessible name say of its chats the provider
/// will run again by themselves, as the chat's own footer mark names it.
pub(super) fn scheduled_line(scheduled: &str) -> String {
    format!("Scheduled: {scheduled}")
}

/// The loop mark of a row whose idle chats the provider will run again by
/// themselves. It is muted and asks nothing of the user, so it gives way to
/// every attention state. Rows describe the schedule in their own tooltip.
fn scheduled_status<Message: Clone + 'static>() -> RowStatus<Message> {
    RowStatus {
        element: crate::ui_controls::passive_icon(Icon::Repeat.handle(), ROW_ICON_SIZE),
        width_bound: ROW_STATUS_WIDTH,
    }
}

/// A state's mark at `size`, in its tone: the one drawing of each state that
/// every surface showing an agent's state uses.
pub fn attention_mark<'a, Message: Clone + 'a>(
    state: AttentionState,
    size: u16,
) -> Element<'a, Message> {
    let look = state.look();
    let ink = look.tone.color();
    match look.mark {
        attention::Mark::Spinner => crate::ui_controls::activity_spinner(f32::from(size), ink),
        attention::Mark::Dot => {
            // The dot is a third of the glyph box, centred in it, so it
            // takes the glyph's room in a row rather than moving its text.
            let dot = (f32::from(size) / 3.0).round();
            widget::container(
                widget::container(cosmic::iced::widget::Space::new())
                    .width(Length::Fixed(dot))
                    .height(Length::Fixed(dot))
                    .class(theme::Container::custom(move |theme| {
                        cosmic::iced::widget::container::Style {
                            background: Some(cosmic::iced::Background::Color(ink(theme))),
                            border: cosmic::iced::Border {
                                radius: (dot / 2.0).into(),
                                ..Default::default()
                            },
                            ..Default::default()
                        }
                    })),
            )
            .center(Length::Fixed(f32::from(size)))
            .into()
        }
        attention::Mark::Glyph(icon) => widget::container(widget::icon(icon.handle()).size(size))
            .class(theme::Container::custom(move |theme| {
                cosmic::iced::widget::container::Style {
                    icon_color: Some(ink(theme)),
                    ..Default::default()
                }
            }))
            .into(),
    }
}

/// A status glyph at `size`: an agent state's mark where the glyph names one,
/// else the glyph in the muted ink of an informative icon.
pub fn status_glyph<'a, Message: Clone + 'a>(glyph: Icon, size: u16) -> Element<'a, Message> {
    match AttentionState::of_glyph(glyph) {
        Some(state) => attention_mark(state, size),
        None => crate::ui_controls::passive_icon(glyph, size),
    }
}

/// A row's live state at its trailing end, or nothing when there is none.
///
/// It is one mark, the most pressing state's: what asks the user for
/// something, then a failure, and unread news only where nothing else takes
/// its place. The tooltip says the whole summary, counts too.
pub fn attention_indicator<Message: Clone + 'static>(
    summary: AttentionSummary,
) -> Option<Element<'static, Message>> {
    attention_status(summary, StatusTooltip::Mark).map(|status| status.element)
}

/// Like [`attention_indicator`], for a single pane (such as a workspace tab or
/// add-to-workspace row): uses concise pane wording (`"Unread"`, `"Working"`)
/// instead of counted aggregate wording (`"1 unread chat"`).
pub fn pane_attention_indicator<Message: Clone + 'static>(
    summary: AttentionSummary,
) -> Option<Element<'static, Message>> {
    pane_attention_indicator_naming(summary, None)
}

/// [`pane_attention_indicator`], whose tooltip says with `running`, where it
/// is known, what goes on in the background.
pub fn pane_attention_indicator_naming<Message: Clone + 'static>(
    summary: AttentionSummary,
    running: Option<&str>,
) -> Option<Element<'static, Message>> {
    attention_status(summary, StatusTooltip::PaneMark(running)).map(|status| status.element)
}

/// A folded project header's state at its end: as [`attention_indicator`],
/// but with unread news standing for work in progress beside it; see
/// [`AttentionSummary::folded_header_state`].
fn folded_project_indicator(summary: AttentionSummary) -> Option<Element<'static, SidebarAction>> {
    summary
        .folded_header_state()
        .map(|state| status_of(summary, state, StatusTooltip::Mark).element)
}

/// Which tooltip describes the status when the pointer rests on its mark.
pub(super) enum StatusTooltip<'a> {
    Row,
    Mark,
    /// With what goes on in the pane's background, where that is known.
    PaneMark(Option<&'a str>),
}

/// What a row draws at its end, with the most room it can take there, for a
/// control laid over the row's end that must cover it. The two come from one
/// place so they cannot disagree.
pub(super) struct RowStatus<Message> {
    pub(super) element: Element<'static, Message>,
    pub(super) width_bound: f32,
}

impl<Message> RowStatus<Message> {
    fn split(status: Option<Self>) -> (Option<Element<'static, Message>>, f32) {
        status.map_or((None, 0.0), |status| {
            (Some(status.element), status.width_bound)
        })
    }
}

pub(super) fn attention_status<Message: Clone + 'static>(
    summary: AttentionSummary,
    tooltip: StatusTooltip<'_>,
) -> Option<RowStatus<Message>> {
    summary
        .state()
        .map(|state| status_of(summary, state, tooltip))
}

/// What a row with `summary` draws at its end for `state`, the state it
/// shows.
fn status_of<Message: Clone + 'static>(
    summary: AttentionSummary,
    state: AttentionState,
    tooltip: StatusTooltip<'_>,
) -> RowStatus<Message> {
    let failure = summary
        .failure()
        .filter(|_| state == AttentionState::Failed || state.waits_on_user());
    let indicator = in_slot(attention_mark(state, ROW_ICON_SIZE));
    RowStatus {
        element: match tooltip {
            // The row's own name says it, in the summary's words, so it is
            // not read again after it.
            StatusTooltip::Row => crate::ui_controls::decorative(indicator),
            StatusTooltip::Mark => {
                // One state has its own words; with news or a failure it
                // stands for as well, each is counted.
                let alone =
                    summary.unread == 0 && (failure.is_none() || state == AttentionState::Failed);
                let tip = match failure {
                    _ if !alone => Cow::Owned(summary.description()),
                    Some(failure) => Cow::Borrowed(failure.label()),
                    None => Cow::Borrowed(summary.label(state)),
                };
                crate::interaction::tooltip(indicator, tip)
            }
            StatusTooltip::PaneMark(running) => {
                let tip = Cow::Owned(summary.pane_description_naming(running));
                crate::interaction::tooltip(indicator, tip)
            }
        },
        width_bound: ROW_STATUS_WIDTH,
    }
}

/// `mark` in the width of a row's status slot, so it lines up with the mark
/// on the next row.
fn in_slot<Message: 'static>(mark: Element<'static, Message>) -> Element<'static, Message> {
    widget::container(mark)
        .center_x(Length::Fixed(ROW_STATUS_WIDTH))
        .into()
}

/// What a project's header is marked for, its bots aside.
pub(super) fn header_marks(
    unfinished: Option<&Unfinished>,
    attention: AttentionSummary,
) -> rail::Badges {
    let mut marks = rail::Badges::folded(attention);
    if Unfinished::shows(unfinished, attention) {
        marks.news = Some(rail::News::Agent(AttentionState::Unconfirmed));
    }
    marks
}

/// The mark of a row whose stopped chats left something that neither a
/// failure nor a limit is, while nothing more pressing goes on there. The
/// row's tooltip and name say what.
fn unfinished_status(
    unfinished: Option<&Unfinished>,
    attention: AttentionSummary,
) -> Option<RowStatus<SidebarAction>> {
    Unfinished::shows(unfinished, attention).then(|| RowStatus {
        element: crate::ui_controls::decorative(in_slot(attention_mark(
            AttentionState::Unconfirmed,
            ROW_ICON_SIZE,
        ))),
        width_bound: ROW_STATUS_WIDTH,
    })
}

/// The mark of a row's deletion. One under way is the one live thing about
/// the row, and outranks whatever the row was doing before. A failed one is
/// for the user to answer, so only an agent waiting for them outranks it.
/// The row's tooltip and name say which it is, and why it failed.
fn deletion_status(
    deletion: Option<&RowDeletion>,
    attention: AttentionSummary,
) -> Option<RowStatus<SidebarAction>> {
    let mark = match deletion? {
        RowDeletion::Deleting => {
            crate::ui_controls::activity_spinner(f32::from(ROW_ICON_SIZE), design::muted_icon_color)
        }
        RowDeletion::Failed { .. } if attention.waits_on_user() => return None,
        RowDeletion::Failed { .. } => toned_icon(Icon::Warning, BadgeTone::Warning),
    };
    Some(RowStatus {
        element: crate::ui_controls::decorative(in_slot(mark)),
        width_bound: ROW_STATUS_WIDTH,
    })
}

/// A rail row's badge: its deletion's where that takes the expanded row's
/// status slot, see [`deletion_status`]; otherwise its live attention.
pub(super) fn rail_deletion_badges(
    deletion: Option<&RowDeletion>,
    attention: AttentionSummary,
    scheduled: bool,
) -> rail::Badges {
    match deletion {
        Some(RowDeletion::Deleting) => rail::Badges::busy(),
        Some(RowDeletion::Failed { .. }) if !attention.waits_on_user() => rail::Badges::warning(),
        _ => rail::Badges::attention(attention).scheduled(scheduled),
    }
}

/// A heading that folds its rows, which on the rail, where it is only a glyph,
/// has a tooltip. Elsewhere its words and chevron say as much. Its name and
/// whether it is open tell a screen reader either way.
fn disclosure_tip(
    control: Element<'static, SidebarAction>,
    tip: String,
    compact: bool,
) -> Element<'static, SidebarAction> {
    if !compact {
        return control;
    }
    beyond_name(
        control,
        NameShown::none(),
        String::new(),
        tip,
        String::new(),
    )
}

/// `control` with its row's tooltip beside it: what `tooltip` says that the row
/// doesn't, and when the row's chats were last at work, which is worded as the
/// tip opens.
fn row_tooltip(
    control: impl Into<Element<'static, SidebarAction>>,
    shown: NameShown,
    name: String,
    tooltip: String,
    last_active: Option<u64>,
    new_slot: bool,
    deletion: Option<&RowDeletion>,
    description: String,
) -> Element<'static, SidebarAction> {
    let deletion = deletion.cloned();
    crate::interaction::tooltip_beside_worded_on_open(
        control,
        move || {
            let line = last_active
                .and_then(|at| last_active_line(at, &crate::ui_controls::Calendar::now()));
            // What became of a deletion is told of the row by name.
            let said = match &deletion {
                Some(_) => &*tooltip,
                None => shown.beyond(&tooltip, &name),
            };
            let says = [said, line.as_deref().unwrap_or_default()]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            deletion_tooltip(
                &with_new_slot_hint(Cow::Owned(says), new_slot),
                deletion.as_ref(),
            )
        },
        description,
    )
}

/// When a row's chats were last at work: `Last active 2 days ago`.
pub(super) fn last_active_line(at: u64, calendar: &crate::ui_controls::Calendar) -> Option<String> {
    let at = crate::ui_controls::timestamp_ms(at)?;
    Some(format!("Last active {}", calendar.recent(at).in_sentence()))
}

/// A row's tooltip, with the deletion its mark stands for.
pub(super) fn deletion_tooltip(
    tooltip: &str,
    deletion: Option<&RowDeletion>,
) -> crate::interaction::TipBody<'static> {
    let tip = crate::interaction::RichTip::new(tooltip.to_owned());
    match deletion {
        Some(RowDeletion::Deleting) => tip.note("Deleting…").into(),
        Some(RowDeletion::Failed {
            reason,
            review: true,
            ..
        }) => tip.note(format!("Not deleted: {reason}")).into(),
        Some(RowDeletion::Failed { reason, .. }) => {
            tip.error(format!("Could not delete: {reason}")).into()
        }
        None => tooltip.to_owned().into(),
    }
}

/// A row being deleted reads as muted as a creation's row does, glyph and
/// label alike; the name stays so the user can tell which row it is.
fn deletion_ink(ink: RowInk, deletion: Option<&RowDeletion>) -> RowInk {
    if deletion == Some(&RowDeletion::Deleting) {
        RowInk::Muted
    } else {
        ink
    }
}

/// The answers a row's failed deletion offers: run it again, which first asks
/// again about a row that changed, or keep the row and stop asking.
struct FailedDeletionAnswers {
    retry: Option<SidebarAction>,
    retry_id: Id,
    dismiss: Option<SidebarAction>,
    dismiss_id: Id,
}

/// The controls that answer a row's failed deletion, for [`with_end_controls`].
/// `None` for a row whose deletion hasn't failed.
fn failed_deletion_controls(
    deletion: Option<&RowDeletion>,
    label: &str,
    answers: FailedDeletionAnswers,
) -> Option<Vec<Element<'static, SidebarAction>>> {
    let Some(RowDeletion::Failed {
        can_keep, review, ..
    }) = deletion
    else {
        return None;
    };
    let mut controls = vec![end_control(
        Icon::Refresh,
        if *review {
            format!("Review deleting {label} again")
        } else {
            format!("Retry deleting {label}")
        },
        answers.retry,
        answers.retry_id,
    )];
    if *can_keep {
        controls.push(end_control(
            Icon::Close,
            if *review {
                format!("Keep {label}")
            } else {
                format!("Keep {label} and dismiss the failed deletion")
            },
            answers.dismiss,
            answers.dismiss_id,
        ));
    }
    Some(controls)
}

/// A row's accessible name with the deletion it is part of.
fn with_deletion_name(
    name: Cow<'static, str>,
    kind: &str,
    label: &str,
    deletion: Option<&RowDeletion>,
) -> Cow<'static, str> {
    match deletion {
        None => name,
        Some(RowDeletion::Deleting) => Cow::Owned(format!("Deleting {kind} {label}")),
        Some(RowDeletion::Failed {
            reason,
            review: true,
            ..
        }) => Cow::Owned(format!("{name}, not deleted: {reason}")),
        Some(RowDeletion::Failed { reason, .. }) => {
            Cow::Owned(format!("{name}, could not be deleted: {reason}"))
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct ChannelRowProps {
    open: navigation::Activation,
    channel: SidebarChannel,
    listing: Listing,
    attention: AttentionSummary,
    modal_open: bool,
    compact: bool,
    selection_count: Option<usize>,
    query: Arc<str>,
    offers: ChannelOffers,
}

fn build_retained_channel_row(props: &ChannelRowProps) -> Element<'static, SidebarAction> {
    channel_view_with_open(
        props.open.clone(),
        &props.channel,
        props.listing,
        props.attention,
        props.modal_open,
        props.compact,
        props.selection_count,
        &props.query,
        props.offers,
    )
}

#[allow(clippy::too_many_arguments)]
fn retained_channel_view(
    project: &SidebarProject,
    channel: &SidebarChannel,
    listing: Listing,
    attention: AttentionSummary,
    modal_open: bool,
    compact: bool,
    selection_count: Option<usize>,
    query: Arc<str>,
    offers: ChannelOffers,
) -> Element<'static, SidebarAction> {
    let props = ChannelRowProps {
        open: navigation::Activation::open(navigation::Current::Channel(project, channel)),
        channel: channel.clone(),
        listing,
        attention,
        modal_open,
        compact,
        selection_count,
        query,
        offers,
    };
    crate::retained_subtree::view_pure_row(props, build_retained_channel_row)
}

/// `attention` is the news the row draws; see [`SidebarState::shown_attention`].
#[cfg(test)]
pub(super) fn channel_view(
    project: &SidebarProject,
    channel: &SidebarChannel,
    listing: Listing,
    attention: AttentionSummary,
    modal_open: bool,
    compact: bool,
    selection_count: Option<usize>,
    query: &str,
    offers: ChannelOffers,
) -> Element<'static, SidebarAction> {
    channel_view_with_open(
        navigation::Activation::open(navigation::Current::Channel(project, channel)),
        channel,
        listing,
        attention,
        modal_open,
        compact,
        selection_count,
        query,
        offers,
    )
}

#[allow(clippy::too_many_arguments)]
fn channel_view_with_open(
    open: navigation::Activation,
    channel: &SidebarChannel,
    listing: Listing,
    attention: AttentionSummary,
    modal_open: bool,
    compact: bool,
    selection_count: Option<usize>,
    query: &str,
    offers: ChannelOffers,
) -> Element<'static, SidebarAction> {
    let grid = RowGrid::child(compact);
    let deletion = channel.deletion.as_ref();
    let deleting = deletion == Some(&RowDeletion::Deleting);
    let ink = channel_ink(channel, listing);
    let shown = if compact {
        NameShown::none()
    } else {
        NameShown::default()
    };
    // Who is at work stands in for the glyph. A channel on its way out shows
    // only the muted glyph its label recedes with.
    let mark = (!deleting)
        .then(|| {
            members::view(
                &channel.members,
                if compact {
                    members::Ground::Rail
                } else {
                    members::Ground::Row
                },
                ink,
            )
        })
        .flatten();
    let has_members = mark.is_some();
    let glyph: Element<'static, SidebarAction> = mark.unwrap_or_else(|| {
        row_glyph(
            WorkspaceGlyph::Channel,
            ink,
            if compact {
                rail::CHILD_GLYPH
            } else {
                CHILD_ROW_ICON_SIZE
            },
        )
        .into()
    });
    let mut indicator_width = 0.0;
    let content = if compact {
        grid.rail(
            glyph,
            rail_deletion_badges(deletion, attention, channel.scheduled.is_some()),
        )
    } else {
        let title = shown.text(search_text(
            &channel.title,
            query,
            child_row_text_size(),
            ink.text_class(),
            TitleWeight::Row,
        ));
        let (indicator, width) =
            RowStatus::split(deletion_status(deletion, attention).or_else(|| {
                channel_status(
                    attention,
                    channel.unfinished.as_ref(),
                    // The mark and its badge show who is there, and the
                    // tooltip lists them, so the row's end keeps to news.
                    if has_members { 0 } else { channel.chats },
                    channel.scheduled.as_deref(),
                )
            }));
        indicator_width = width;
        grid.content(glyph, Some(title.width(Length::Fill).into()), indicator)
    };
    // A channel on its way out is not somewhere to go, nor something to
    // delete twice.
    let inert = modal_open || deleting;
    let action = grid
        .control(content, channel.selected)
        .id(channel.open_id.clone())
        .name(with_deletion_name(
            Cow::Owned(format!(
                "{}{}",
                channel.accessible_name,
                listing.accessible_suffix()
            )),
            "channel",
            &channel.title,
            deletion,
        ))
        .on_press_maybe(gated(SidebarAction::ActivateRow(open), inert))
        .acts_on_press(true);
    let controls = failed_deletion_controls(
        deletion,
        &channel.title,
        FailedDeletionAnswers {
            retry: gated(
                SidebarAction::RetryChannelDeletion {
                    channel_id: channel.id,
                },
                modal_open,
            ),
            retry_id: entity_id("channel.retry-delete", channel.id),
            dismiss: gated(
                SidebarAction::DismissChannelDeletion {
                    channel_id: channel.id,
                },
                modal_open,
            ),
            dismiss_id: entity_id("channel.dismiss-delete", channel.id),
        },
    )
    .unwrap_or_else(|| {
        vec![end_control(
            Icon::Delete,
            channel.delete_name.to_string(),
            gated(
                SidebarAction::DeleteChannel {
                    channel_id: channel.id,
                },
                inert,
            ),
            channel.delete_id.clone(),
        )]
    });
    let action = with_end_controls(
        row_tooltip(
            action,
            shown,
            channel.title.clone(),
            channel.tooltip.to_string(),
            channel.last_active,
            offers.new_slot,
            deletion,
            // The name says all the tip does; so for a pane's row too.
            String::new(),
        ),
        controls,
        grid,
        channel.selected,
        offers.picked,
        indicator_width,
    );
    crate::reorder::channel_target(
        grid.mount(channel_context_controls(
            action,
            channel.id,
            inert,
            selection_count,
            attention.unread != 0,
            channel.unfinished.as_ref().is_some_and(|left| left.settles),
            offers,
        )),
        channel.id,
        !inert,
    )
}

/// A child row's leading glyph, in the row's tone.
fn child_glyph(icon: Icon, tone: GlyphTone, compact: bool) -> Element<'static, SidebarAction> {
    widget::container(widget::icon(icon.handle()).size(if compact {
        rail::CHILD_GLYPH
    } else {
        CHILD_ROW_ICON_SIZE
    }))
    .class(theme::Container::custom(move |theme| {
        cosmic::iced::widget::container::Style {
            icon_color: Some(tone.color(theme)),
            ..Default::default()
        }
    }))
    .into()
}

/// A row's title followed by where it is, dimmed: "Codex chat · fix-sidebar".
/// The title keeps the width it needs and the place gives way first, since
/// the title is what tells two rows apart. Only once the place is gone does
/// the title itself fade.
pub(super) fn titled_label(
    title: &str,
    place: Option<&str>,
    query: &str,
    ink: RowInk,
    weight: TitleWeight,
    shown: &NameShown,
) -> Element<'static, SidebarAction> {
    let Some(place) = place else {
        return shown
            .text(search_text(
                title,
                query,
                child_row_text_size(),
                ink.text_class(),
                weight,
            ))
            .width(Length::Fill)
            .into();
    };
    // The title shrinks to its text and is laid out before the filling
    // place, so it fades only if the row cannot hold even that.
    widget::row::with_children(vec![
        shown
            .text(search_text(
                title,
                query,
                child_row_text_size(),
                ink.text_class(),
                weight,
            ))
            .into(),
        shown
            .text(crate::ui_controls::fade_text(format!(" · {place}")))
            .size(child_row_text_size())
            .line_height(cosmic::iced::widget::text::LineHeight::Absolute(
                ROW_TEXT_LINE.into(),
            ))
            .class(theme::Text::Custom(design::secondary_text))
            .width(Length::Fill)
            .into(),
    ])
    .align_y(Alignment::Center)
    .width(Length::Fill)
    .into()
}

/// Leading glyph for an unchanneled pane row: its provider mark where known,
/// drawn with the same box and ink as a channel row, else its pane icon.
fn pane_glyph(card: &SidebarCard, ink: RowInk, compact: bool) -> Element<'static, SidebarAction> {
    if let Some(provider) = card.provider {
        let mut members = members::Members::default();
        members.add_lead(members::Member::Agent(
            provider,
            crate::agent::standing::Standing::Idle,
        ));
        if let Some(mark) = members::view(
            &members,
            if compact {
                members::Ground::Rail
            } else {
                members::Ground::Row
            },
            ink,
        ) {
            return mark;
        }
    }
    child_glyph(card.icon(), GlyphTone::Ink(ink), compact)
}

/// One pane the list names on its own row: its kind, its title and the
/// checkout it runs in, or its folder outside every listed `project`, and its
/// news in the indicator slot. Opening it goes there, focuses the pane and
/// reads it.
pub(super) fn card_view(
    project: Option<&SidebarProject>,
    card: &SidebarCard,
    nav: &NavigationListState,
    drawn_followed_card: Option<CardId>,
    modal_open: bool,
    compact: bool,
) -> Element<'static, SidebarAction> {
    let grid = RowGrid::child(compact);
    let listing = nav.card_listing(card);
    let ink = RowInk::Full.listed(listing);
    let within = card.place(project);
    let glyph = pane_glyph(card, ink, compact);
    let name_shown = if compact {
        NameShown::none()
    } else {
        NameShown::default()
    };
    let shown = nav.shown_attention(card.attention);
    let scheduled = nav.row_schedule(ChatRow::Card(card.id));
    let unfinished = nav.row_unfinished(ChatRow::Card(card.id));
    let background = nav.row_background(ChatRow::Card(card.id));
    let content = if compact {
        grid.rail(
            glyph,
            rail::Badges::attention(shown).scheduled(scheduled.is_some()),
        )
    } else {
        grid.content(
            glyph,
            Some(titled_label(
                &card.title,
                within,
                &nav.query,
                ink,
                TitleWeight::Row,
                &name_shown,
            )),
            unfinished_status(unfinished, shown)
                .or_else(|| attention_status(shown, StatusTooltip::Row))
                .or_else(|| scheduled.map(|_| scheduled_status()))
                .map(|status| status.element),
        )
    };
    let place = within.map_or_else(String::new, |within| format!(" in {within}"));
    let told = Unfinished::news(unfinished, card.attention);
    let news = if told.is_empty() {
        String::new()
    } else {
        format!(", {told}")
    };
    let schedule = scheduled.map_or_else(String::new, |scheduled| {
        format!(", {}", scheduled_line(scheduled))
    });
    let left = unfinished.map_or_else(String::new, |left| format!(", {}", left.described));
    let running = background.map_or_else(String::new, |background| format!(", {background}"));
    let name = format!(
        "Open pane {}{place}{news}{left}{running}{schedule}{}",
        card.title,
        listing.accessible_suffix()
    );
    // The row says which checkout, but not the whole path of a folder.
    let named = match within.filter(|_| card.folder_path().is_none()) {
        Some(within) => format!("{} · {within}", card.title),
        None => card.title.clone(),
    };
    let mut tip = card
        .folder_path()
        .or(within.map(Cow::Borrowed))
        .map_or_else(
            || card.title.clone(),
            |within| format!("{} · {within}", card.title),
        );
    if let Some(provider) = card
        .provider
        .map(crate::agent::Provider::label)
        .filter(|provider| !card.title.eq_ignore_ascii_case(provider))
    {
        tip.push_str(" · ");
        tip.push_str(provider);
    }
    if !told.is_empty() {
        tip.push('\n');
        tip.push_str(&told);
    }
    if let Some(left) = unfinished {
        tip.push('\n');
        tip.push_str(&left.described);
    }
    if let Some(background) = background {
        tip.push('\n');
        tip.push_str(background);
    }
    if let Some(scheduled) = scheduled {
        tip.push('\n');
        tip.push_str(&scheduled_line(scheduled));
    }
    let new_slot = nav.opens_in_new_slot(SelectionRow::Card(card.id));
    let control = grid
        .control(content, drawn_followed_card == Some(card.id))
        .id(card.open_id.clone())
        .name(name)
        .on_press_maybe(gated(
            row_open(navigation::Current::Card(project, card)),
            modal_open,
        ))
        .acts_on_press(true);
    RowInteraction::selectable(
        grid.mount(card_context_controls(
            row_tooltip(
                control,
                name_shown,
                named,
                tip,
                nav.row_last_active(ChatRow::Card(card.id)),
                new_slot,
                None,
                String::new(),
            ),
            card.id,
            modal_open,
            unfinished.is_some_and(|left| left.settles),
            new_slot,
        )),
        SelectionRow::Card(card.id),
        nav,
        !modal_open,
    )
}

pub fn in_progress_focus_id() -> Id {
    stable_id("attention.in_progress")
}

/// Whether keyboard focus is on one of the Working rows drawn now.
///
/// Folding the section takes those rows out of the widget tree and their
/// focus with them, which would leave the next Tab to start over from the
/// window's first control. Only the tree drawn before the fold can say where
/// focus is, so a fold asks this first and then hands focus to the header.
pub fn in_progress_holds_focus(
    model: &SidebarModel,
    state: &SidebarState,
    compact: bool,
) -> cosmic::iced::Task<bool> {
    use cosmic::iced::advanced::widget::{Operation, operation};
    struct Probe {
        rows: Vec<Id>,
        inside: bool,
    }
    impl Operation<bool> for Probe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<bool>)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            _: cosmic::iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            self.inside |= state.is_focused() && id.is_some_and(|id| self.rows.contains(id));
        }
        // Unlike `find_focused`, this always answers, so the fold it gates
        // happens whether or not anything has focus.
        fn finish(&self) -> operation::Outcome<bool> {
            operation::Outcome::Some(self.inside)
        }
    }
    let rows = in_progress_rows(&model.projects, &model.other_folders, &state.nav, compact)
        .into_iter()
        .map(|row| selection_row_focus_id(row.row()))
        .collect();
    cosmic::iced::advanced::widget::operate(Probe {
        rows,
        inside: false,
    })
}

/// Which of `rows` has keyboard focus, if any.
pub fn focused_row(rows: Vec<SelectionRow>) -> cosmic::iced::Task<Option<SelectionRow>> {
    cosmic::iced::advanced::widget::operate(focused_row_probe(rows))
}

/// The operation behind [`focused_row`].
pub(super) fn focused_row_probe(
    rows: Vec<SelectionRow>,
) -> impl cosmic::iced::advanced::widget::Operation<Option<SelectionRow>> {
    use cosmic::iced::advanced::widget::{Operation, operation};
    struct Probe {
        rows: Vec<(Id, SelectionRow)>,
        focused: Option<SelectionRow>,
    }
    impl Operation<Option<SelectionRow>> for Probe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<Option<SelectionRow>>)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            _: cosmic::iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if state.is_focused()
                && let Some(id) = id
                && let Some((_, row)) = self.rows.iter().find(|(row_id, _)| row_id == id)
            {
                self.focused = Some(*row);
            }
        }
        // Always answers, so the caller hears that no row has focus too.
        fn finish(&self) -> operation::Outcome<Option<SelectionRow>> {
            operation::Outcome::Some(self.focused)
        }
    }
    Probe {
        rows: rows
            .into_iter()
            .map(|row| (selection_row_focus_id(row), row))
            .collect(),
        focused: None,
    }
}

/// The heading over the panes that run outside every listed project.
pub(super) const OTHER_FOLDERS: &str = "Other folders";

/// The panes outside every listed project, after the projects. Its heading
/// only names them: there is no project behind it to open or fold. The rail
/// has no room for words, so there its rows share a tray as a project's do.
fn other_folders_section(
    cards: &[&SidebarCard],
    nav: &NavigationListState,
    drawn_followed_card: Option<CardId>,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let mut column = widget::column::with_capacity(1 + cards.len()).width(Length::Fill);
    if !compact {
        column = column.push(
            widget::container(design::section_heading(OTHER_FOLDERS))
                .padding([space::XS, ROW_GUTTER]),
        );
    }
    for card in cards {
        column = column.push(card_view(
            None,
            card,
            nav,
            drawn_followed_card,
            modal_open,
            compact,
        ));
    }
    if compact {
        rail::group(column.into(), true)
    } else {
        column.into()
    }
}

/// The Attention list's last section, Working: channels and panes whose agents are
/// working and need nothing from the user yet. They are worth knowing about
/// but not acting on, so they sit below everything that is, folded under one
/// header until the user opens it, whose spinner says work goes on. Open, the
/// rows stand under the name of their project, as the list's own do.
pub(super) fn in_progress_section(
    rows: &[InProgressRow<'_>],
    nav: &NavigationListState,
    names_alike: &BTreeSet<ProjectId>,
    drawn_followed_card: Option<CardId>,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let collapsed = !nav.in_progress_open;
    let count = rows.len();
    // A channel can have more than one agent at work, so the header counts
    // agents, as its accessible name does, rather than the rows below it.
    let agents: usize = rows.iter().map(|row| row.attention().in_progress()).sum();
    let name = format!(
        "Working, {agents} agent{} working",
        if agents == 1 { "" } else { "s" }
    );
    let grid = RowGrid::child(compact);
    let glyph: Element<'static, SidebarAction> = if collapsed {
        Icon::ChevronRight
    } else {
        Icon::ChevronDown
    }
    .handle()
    .icon()
    .size(CHILD_ROW_ICON_SIZE)
    .into();
    let content = if compact {
        grid.rail(glyph, rail::Badges::in_progress(agents, collapsed))
    } else {
        // The count follows the label, as the Worktrees header's does.
        let label = widget::row::with_children(vec![
            design::body("Working").into(),
            crate::ui_controls::count_badge(agents.to_string(), Default::default()),
            widget::Space::new().width(Length::Fill).into(),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .width(Length::Fill);
        // Folded, the spinner says the hidden rows are still at work, before
        // the chevron as the Worktrees header's status is. Open, each row has
        // its own.
        let mark = collapsed.then(|| {
            crate::ui_controls::activity_spinner(f32::from(ROW_ICON_SIZE), design::activity_color)
        });
        widget::row::with_capacity(3)
            .align_y(Alignment::Center)
            .height(Length::Fill)
            .spacing(grid.gutter())
            .push(label)
            .push(mark.map(in_slot))
            .push(
                widget::container(glyph)
                    .center_x(Length::Fixed(ROW_ICON_WIDTH))
                    .center_y(Length::Fill),
            )
    };
    let tip = format!("{} {name}", if collapsed { "Expand" } else { "Collapse" });
    let header = grid
        .control(content, false)
        .id(in_progress_focus_id())
        .name(name)
        .on_press_maybe(gated(SidebarAction::ToggleInProgress, modal_open));
    let mut column = widget::column::with_capacity(1 + if collapsed { 0 } else { count })
        .width(Length::Fill)
        .push(grid.mount(disclosure_tip(
            crate::interaction::expanded(header, !collapsed),
            tip,
            compact,
        )));
    if !collapsed {
        let mut above = None;
        for row in rows {
            // What starts working while the pointer holds the list comes
            // last, so a project can be named again there until it settles.
            let project = row.project.map(|project| project.id);
            if !compact && above != Some(project) {
                column = column.push(in_progress_heading(row.project, names_alike));
            }
            above = Some(project);
            column = column.push(in_progress_row(
                *row,
                nav,
                drawn_followed_card,
                compact,
                modal_open,
            ));
        }
    }
    if compact {
        rail::group(column.into(), true)
    } else {
        column.into()
    }
}

/// The project whose Working rows follow, or that they are in none. It only
/// names them: the project's own row is what opens and folds it.
fn in_progress_heading(
    project: Option<&SidebarProject>,
    names_alike: &BTreeSet<ProjectId>,
) -> Element<'static, SidebarAction> {
    let (name, edge) = match project {
        Some(project) if names_alike.contains(&project.id) => {
            (project.name.clone(), crate::ui_controls::FadeEdge::Start)
        }
        Some(project) => (project.name.clone(), crate::ui_controls::FadeEdge::End),
        None => (OTHER_FOLDERS.to_owned(), crate::ui_controls::FadeEdge::End),
    };
    widget::container(
        crate::ui_controls::FadeText::section_heading(name)
            .edge(edge)
            .width(Length::Fill),
    )
    .padding([space::XS, ROW_GUTTER])
    .into()
}

/// A "Working" row, drawn like the row it stands for: its kind, its
/// title and, for a pane, its checkout, and its work in the indicator slot.
/// The heading above names its project, which its accessible name says too, as
/// does its tooltip where the row is cut: "Claude Code · cagents › fix-sidebar".
fn in_progress_row(
    row: InProgressRow<'_>,
    nav: &NavigationListState,
    drawn_followed_card: Option<CardId>,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let grid = RowGrid::child(compact);
    let place = row.place();
    let within = row.within();
    let shown = if compact {
        NameShown::none()
    } else {
        NameShown::default()
    };
    let (kind, title, glyph, tip_header, members_tip, tip_news, attention, selected, id, action) =
        match row.item {
            InProgressItem::Channel(channel) => {
                let glyph = members::view(
                    &channel.members,
                    if compact {
                        members::Ground::Rail
                    } else {
                        members::Ground::Row
                    },
                    RowInk::Full,
                )
                .unwrap_or_else(|| {
                    child_glyph(Icon::Channel, GlyphTone::Ink(RowInk::Full), compact)
                });
                let (members_tip, tip_news) = if channel.members.is_empty() {
                    (None, channel.attention.description())
                } else {
                    let described = channel.members.summary();
                    (
                        Some(channel.members.description()),
                        channel.attention.without(described).description(),
                    )
                };
                (
                    "channel",
                    &channel.title,
                    glyph,
                    format!("{} · {place}", channel.title),
                    members_tip,
                    tip_news,
                    channel.attention,
                    channel.selected,
                    channel.open_id.clone(),
                    row.project
                        .map(|project| row_open(navigation::Current::Channel(project, channel))),
                )
            }
            InProgressItem::Card(card) => {
                let mut tip_header = format!("{} · {place}", card.title);
                if let Some(provider) = card
                    .provider
                    .map(crate::agent::Provider::label)
                    .filter(|provider| !card.title.eq_ignore_ascii_case(provider))
                {
                    tip_header.push_str(" · ");
                    tip_header.push_str(provider);
                }
                (
                    "pane",
                    &card.title,
                    pane_glyph(card, RowInk::Full, compact),
                    tip_header,
                    None,
                    card.attention.description(),
                    card.attention,
                    drawn_followed_card == Some(card.id),
                    card.open_id.clone(),
                    Some(row_open(navigation::Current::Card(row.project, card))),
                )
            }
        };
    let content = if compact {
        grid.rail(glyph, rail::Badges::attention(attention))
    } else {
        grid.content(
            glyph,
            Some(titled_label(
                title,
                within,
                &nav.query,
                RowInk::Full,
                TitleWeight::Row,
                &shown,
            )),
            attention_status(attention, StatusTooltip::Row).map(|status| status.element),
        )
    };
    let news = attention.description();
    let control = grid
        .control(content, selected)
        .id(id)
        .name(format!("Open {kind} {title} in {place}, {news}"))
        .on_press_maybe(action.and_then(|action| gated(action, modal_open)))
        .acts_on_press(true);
    let mut tip = tip_header;
    if let Some(members) = members_tip {
        tip.push('\n');
        tip.push_str(&members);
    }
    if !tip_news.is_empty() {
        tip.push('\n');
        tip.push_str(&tip_news);
    }
    let tip = with_new_slot_hint(Cow::Owned(tip), nav.opens_in_new_slot(row.row())).into_owned();
    let control = grid.mount(beyond_name(
        control,
        shown,
        format!("{title} · {place}"),
        tip,
        String::new(),
    ));
    match row.item {
        InProgressItem::Channel(channel) => {
            let control = channel_context_controls(
                control,
                channel.id,
                modal_open,
                nav.rows.group_size(SelectionRow::Channel(channel.id)),
                channel.attention.unread != 0,
                channel.unfinished.as_ref().is_some_and(|left| left.settles),
                nav.channel_offers(channel.id),
            );
            RowInteraction::channel(
                crate::retained_subtree::live::<ChannelRowProps, _>(control),
                channel,
                nav,
                !modal_open,
            )
        }
        InProgressItem::Card(card) => {
            let control = card_context_controls(
                control,
                card.id,
                modal_open,
                nav.row_unfinished(ChatRow::Card(card.id))
                    .is_some_and(|left| left.settles),
                nav.opens_in_new_slot(SelectionRow::Card(card.id)),
            );
            RowInteraction::selectable(control, row.row(), nav, !modal_open)
        }
    }
}

/// One quick action at the end of a row; see [`with_end_controls`].
fn end_control(
    icon: Icon,
    label: String,
    action: Option<SidebarAction>,
    id: Id,
) -> Element<'static, SidebarAction> {
    let control = centered_icon_button(icon, ICON_CONTROL_SIZE, WORKTREE_ROW_HEIGHT)
        .class(sidebar_button_style(false))
        .id(id)
        .name(label.clone())
        .on_press_maybe(action);
    crate::interaction::tooltip(control, label)
}

/// Keep the row's primary button and its quick actions separate.
/// An expanded row shows the actions on hover or focus, over the end of the
/// row on the row's own fill, `selected` and `picked` saying whether that is
/// the open row's and one of several picked. The content keeps its whole width
/// either way, so nothing in the row moves when the pointer enters it. The rail
/// has no room for the actions at all.
///
/// The fill reaches `covers` in from the row's content edge where that is
/// further than the buttons, so a status wider than its reserved slot, such
/// as a long chat count, is hidden whole rather than peeking out beside
/// them.
pub(super) fn with_end_controls(
    content: Element<'static, SidebarAction>,
    controls: Vec<Element<'static, SidebarAction>>,
    grid: RowGrid,
    selected: bool,
    picked: bool,
    covers: f32,
) -> Element<'static, SidebarAction> {
    // A rail cell is one glyph wide: a hover-revealed control would land on
    // the badge and next to the glyph a press means to open. The row's
    // context menu and the Delete key still reach deletion.
    if grid.compact {
        return content;
    }
    let width = end_controls_width(controls.len(), covers) + END_CONTROLS_LEAD;
    let look = row_interaction::RowLook::default();
    let ground = end_controls_ground(controls, grid, selected, picked, width, true, look.clone());
    let controls = widget::container(ground)
        .align_right(Length::Fill)
        .height(grid.height())
        .into();
    RowInteraction::actions_on_ground(content, controls, look)
}

/// [`with_end_controls`] for a row whose end has to stay in sight, such as one
/// with a button there: the controls stand before it, over the title alone.
/// `room` lays out as wide as what `content` has at its end, and draws nothing.
pub(super) fn with_controls_before_end(
    content: Element<'static, SidebarAction>,
    controls: Vec<Element<'static, SidebarAction>>,
    grid: RowGrid,
    selected: bool,
    room: Element<'static, SidebarAction>,
) -> Element<'static, SidebarAction> {
    if grid.compact {
        return content;
    }
    let width = controls.len() as f32 * ICON_CONTROL_SIZE + END_CONTROLS_LEAD;
    let look = row_interaction::RowLook::default();
    let ground = end_controls_ground(controls, grid, selected, false, width, false, look.clone());
    let room = crate::ui_controls::decorative(RowGrid::status_slot(Some(room)));
    let controls = widget::container(
        widget::row::with_children(vec![ground, room]).align_y(Alignment::Center),
    )
    .padding(Padding::ZERO.right(grid.gutter()))
    .align_right(Length::Fill)
    .height(grid.height())
    .into();
    RowInteraction::actions_on_ground(content, controls, look)
}

/// `controls` at the end of `width` of a hovered row's fill, which rounds as
/// the row does where it `ends_row`.
fn end_controls_ground(
    controls: Vec<Element<'static, SidebarAction>>,
    grid: RowGrid,
    selected: bool,
    picked: bool,
    width: f32,
    ends_row: bool,
    look: row_interaction::RowLook,
) -> Element<'static, SidebarAction> {
    widget::container(widget::row::with_children(controls))
        .align_right(width)
        .height(grid.height())
        .align_y(Alignment::Center)
        .class(hovered_row_end(
            selected,
            picked,
            width,
            END_CONTROLS_LEAD,
            ends_row,
            look,
        ))
        .into()
}

/// How far [`with_end_controls`]'s fill fades in over the title before the
/// part of it that covers: as far as a title that runs out of room fades.
pub(super) const END_CONTROLS_LEAD: f32 = crate::interaction::OVERFLOW_FADE;

/// How far in from a row's end [`with_end_controls`]'s opaque fill reaches
/// for `count` controls, over a status `covers` wide at the end of the row's
/// content.
pub(super) fn end_controls_width(count: usize, covers: f32) -> f32 {
    (count as f32 * ICON_CONTROL_SIZE)
        .max(ROW_GUTTER + covers)
        .ceil()
}

/// The opaque fill of a row's trailing end under its controls: the row's own
/// fill, as `look` has it, laid over the sidebar's ground and what a `picked`
/// row has under it, rounded on the right as the row is where it `ends_row`.
/// Its first `lead` pixels of `width` fade in over the title beneath, so the
/// title gives way to the control rather than being cut at its edge.
fn hovered_row_end(
    selected: bool,
    picked: bool,
    width: f32,
    lead: f32,
    ends_row: bool,
    look: row_interaction::RowLook,
) -> theme::Container<'static> {
    theme::Container::custom(move |theme| {
        let mut ground: cosmic::iced::Color = theme.cosmic().primary(false).base.into();
        if picked {
            let under = row_interaction::picked_fill(theme);
            ground = design::mix(ground, under, under.a);
        }
        let fill = look.fill(theme, ground, selected);
        let radius = if ends_row {
            theme.cosmic().corner_radii.radius_s
        } else {
            [0.0; 4]
        };
        let opaque = (lead / width).clamp(0.0, 1.0);
        cosmic::iced::widget::container::Style {
            // iced points 0 rad upwards; a quarter turn runs the fill from
            // clear at the start towards its opaque end.
            background: Some(cosmic::iced::Background::Gradient(
                cosmic::iced::Gradient::Linear(
                    cosmic::iced::gradient::Linear::new(cosmic::iced::Radians(
                        std::f32::consts::FRAC_PI_2,
                    ))
                    .add_stop(0.0, cosmic::iced::Color { a: 0.0, ..fill })
                    .add_stop(opaque, fill)
                    .add_stop(1.0, fill),
                ),
            )),
            border: cosmic::iced::Border {
                radius: [0.0, radius[1], radius[2], 0.0].into(),
                ..Default::default()
            },
            ..Default::default()
        }
    })
}

/// The fill a row in [`sidebar_button_style`] shows over `ground`, made
/// opaque: what a control laid over the row's end paints so the row runs
/// on beneath it unseen.
pub fn opaque_row_fill(
    theme: &cosmic::Theme,
    ground: cosmic::iced::Color,
    pointer: design::Pointer,
    selected: bool,
) -> cosmic::iced::Color {
    design::highlight(theme, selected, pointer)
        .map_or(ground, |fill| design::mix(ground, fill, fill.a))
}

/// What a channel's row shows and offers besides what every channel's does,
/// from what the window shows now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ChannelOffers {
    /// It can be opened in a new slot of the workspace.
    pub(super) new_slot: bool,
    /// Some of its chats go on without the tab the person closed.
    pub(super) closed_tabs: bool,
    /// It is one of the rows picked with Ctrl or Shift.
    pub(super) picked: bool,
}

/// The commands a channel row offers on right-click.
///
/// Deleting a channel closes what it holds, so the application asks first.
fn channel_context_controls(
    content: impl Into<Element<'static, SidebarAction>>,
    channel_id: ChannelId,
    modal_open: bool,
    selection_count: Option<usize>,
    unread: bool,
    unfinished: bool,
    offers: ChannelOffers,
) -> Element<'static, SidebarAction> {
    use widget::menu::{Item, items};
    let Some(menu) = (!modal_open && selection_count.is_some()).then(|| {
        let mut entries = Vec::new();
        if selection_count == Some(1) {
            if offers.new_slot {
                entries.push(Item::Button(
                    NEW_SLOT_LABEL.into(),
                    Some(Icon::Grid.handle()),
                    ChannelContextCommand(channel_id, false, ChannelMenuCommand::OpenInNewSlot),
                ));
                entries.push(Item::Divider);
            }
            entries.push(Item::Button(
                "New chat".into(),
                Some(Icon::Chat.handle()),
                ChannelContextCommand(channel_id, false, ChannelMenuCommand::NewChat),
            ));
            entries.push(Item::Button(
                "New terminal".into(),
                Some(Icon::Terminal.handle()),
                ChannelContextCommand(channel_id, false, ChannelMenuCommand::NewTerminal),
            ));
            entries.push(Item::Divider);
            entries.push(Item::Button(
                "Rename channel".into(),
                Some(Icon::Rename.handle()),
                ChannelContextCommand(channel_id, false, ChannelMenuCommand::Rename),
            ));
            if unread {
                entries.push(Item::Button(
                    MARK_READ_LABEL.into(),
                    Some(Icon::Check.handle()),
                    ChannelContextCommand(channel_id, false, ChannelMenuCommand::MarkRead),
                ));
            }
            if unfinished {
                entries.push(Item::Button(
                    MARK_DONE_LABEL.into(),
                    Some(Icon::CompletedIssue.handle()),
                    ChannelContextCommand(channel_id, false, ChannelMenuCommand::MarkDone),
                ));
            }
            if offers.closed_tabs {
                entries.push(Item::Button(
                    REOPEN_TABS_LABEL.into(),
                    Some(Icon::Undo.handle()),
                    ChannelContextCommand(channel_id, false, ChannelMenuCommand::ReopenTabs),
                ));
            }
            entries.push(Item::Divider);
        }
        entries.push(Item::Button(
            match selection_count {
                Some(count) if count > 1 => SelectionRow::Channel(channel_id).deletion_label(count),
                _ => "Delete channel".to_owned(),
            },
            Some(Icon::Delete.handle()),
            ChannelContextCommand(
                channel_id,
                selection_count.unwrap_or(1) > 1,
                ChannelMenuCommand::Delete,
            ),
        ));
        items(&std::collections::HashMap::new(), entries)
    }) else {
        return content.into();
    };
    crate::interaction::context_menu(content, menu)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ChannelContextCommand(
    pub(super) ChannelId,
    pub(super) bool,
    pub(super) ChannelMenuCommand,
);

/// What a row's menu calls reading the news it shows.
pub(super) const MARK_READ_LABEL: &str = "Mark as read";

/// What a row's menu calls settling what its stopped chats left unfinished.
pub const MARK_DONE_LABEL: &str = "Mark as done";

/// What a channel's menu calls putting back the tabs of its chats that go on
/// without one.
pub(super) const REOPEN_TABS_LABEL: &str = "Reopen closed tabs";

/// What a row's menu calls opening it in a new slot of the workspace.
const NEW_SLOT_LABEL: &str = "Open in new slot";

/// How a row's tooltip says to open it in a new slot.
pub(super) const NEW_SLOT_HINT: &str = if cfg!(target_os = "macos") {
    "Middle-click or Cmd+Enter to open in a new slot"
} else {
    "Middle-click or Ctrl+Enter to open in a new slot"
};

/// `tooltip`, saying how to open the row in a new slot when it can be.
pub(super) fn with_new_slot_hint(tooltip: Cow<'_, str>, new_slot: bool) -> Cow<'_, str> {
    if new_slot && tooltip.is_empty() {
        NEW_SLOT_HINT.into()
    } else if new_slot {
        Cow::Owned(format!("{tooltip}\n{NEW_SLOT_HINT}"))
    } else {
        tooltip
    }
}

/// A pane row's menu: Open in new slot, marked with the workspace's own icon,
/// while the workspace shows, and Mark as done while its chat left something
/// unfinished. With neither, the row has none.
fn card_context_controls(
    content: impl Into<Element<'static, SidebarAction>>,
    card: CardId,
    modal_open: bool,
    unfinished: bool,
    new_slot: bool,
) -> Element<'static, SidebarAction> {
    if modal_open || !(new_slot || unfinished) {
        return content.into();
    }
    let mut entries = Vec::new();
    if new_slot {
        entries.push(widget::menu::Item::Button(
            NEW_SLOT_LABEL,
            Some(Icon::Grid.handle()),
            CardContextCommand::OpenInNewSlot(card),
        ));
    }
    if unfinished {
        entries.push(widget::menu::Item::Button(
            MARK_DONE_LABEL,
            Some(Icon::CompletedIssue.handle()),
            CardContextCommand::MarkDone(card),
        ));
    }
    let menu = widget::menu::items(&std::collections::HashMap::new(), entries);
    crate::interaction::context_menu(content, menu)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CardContextCommand {
    OpenInNewSlot(CardId),
    MarkDone(CardId),
}

impl widget::menu::Action for CardContextCommand {
    type Message = SidebarAction;

    fn message(&self) -> SidebarAction {
        match *self {
            Self::OpenInNewSlot(card) => SidebarAction::OpenInNewSlot(SelectionRow::Card(card)),
            Self::MarkDone(card) => SidebarAction::MarkDone(SelectionRow::Card(card)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ChannelMenuCommand {
    OpenInNewSlot,
    NewChat,
    NewTerminal,
    Delete,
    Rename,
    MarkRead,
    MarkDone,
    ReopenTabs,
}

impl widget::menu::Action for ChannelContextCommand {
    type Message = SidebarAction;

    fn message(&self) -> SidebarAction {
        match self.2 {
            ChannelMenuCommand::NewChat => return SidebarAction::NewChannelChat(self.0),
            ChannelMenuCommand::NewTerminal => return SidebarAction::NewChannelTerminal(self.0),
            ChannelMenuCommand::Rename => return SidebarAction::RenameChannel(self.0),
            ChannelMenuCommand::MarkRead => return SidebarAction::MarkChannelRead(self.0),
            ChannelMenuCommand::ReopenTabs => return SidebarAction::ReopenTabs(self.0),
            ChannelMenuCommand::MarkDone => {
                return SidebarAction::MarkDone(SelectionRow::Channel(self.0));
            }
            ChannelMenuCommand::OpenInNewSlot => {
                return SidebarAction::OpenInNewSlot(SelectionRow::Channel(self.0));
            }
            ChannelMenuCommand::Delete => {}
        }
        if self.1 {
            SidebarAction::DeleteSelectedRows
        } else {
            SidebarAction::DeleteChannel { channel_id: self.0 }
        }
    }
}

pub(super) fn worktree_accessible_name(
    worktree: &SidebarWorktree,
    primary: bool,
    unreadable: bool,
    row_state: &WorktreeRowState,
) -> Cow<'static, str> {
    let WorktreeRowState {
        has_panes,
        scheduled,
        unfinished,
        background,
        ..
    } = row_state;
    let mut name = if unreadable {
        worktree.unavailable_name(*has_panes)
    } else if *has_panes {
        worktree.chrome.accessible_name.to_string()
    } else {
        worktree.chrome.paneless_accessible_name.to_string()
    };
    if primary {
        name.push_str(", ");
        name.push_str(MAIN_CHECKOUT);
    }
    // Every agent in it, counted by what it is doing, as channel and pane
    // rows count theirs: three working are not one, and one waiting doesn't
    // hide the rest at work.
    let news = worktree_news(row_state);
    if !news.is_empty() {
        name.push_str(", ");
        name.push_str(&news);
    }
    if let Some(left) = unfinished {
        name.push_str(", ");
        name.push_str(&left.described);
    }
    if let Some(background) = background {
        name.push_str(", ");
        name.push_str(background);
    }
    if let Some(scheduled) = scheduled {
        name.push_str(", ");
        name.push_str(&scheduled_line(scheduled));
    }
    Cow::Owned(name)
}

/// What a worktree's row says on hover. One being deleted still tells the news
/// of its sessions, which the deletion's mark takes the place of. In a project
/// that couldn't be read, `failure` is why, and stands for what was last known
/// of the checkout.
pub(super) fn worktree_tooltip(
    worktree: &SidebarWorktree,
    primary: bool,
    failure: Option<&str>,
    row_state: &WorktreeRowState,
) -> String {
    let news = worktree_news(row_state);
    let mut tooltip = if failure.is_some() {
        worktree.unavailable_tooltip()
    } else {
        worktree.chrome.tooltip.to_string()
    };
    let deleting = worktree.deletion == Some(RowDeletion::Deleting);
    for line in failure
        .filter(|_| !deleting)
        .map(unreadable_caption)
        .into_iter()
        .chain(primary.then(|| MAIN_CHECKOUT.to_owned()))
        .chain((!news.is_empty()).then_some(news))
        .chain(
            row_state
                .unfinished
                .as_ref()
                .map(|left| left.described.to_string()),
        )
        .chain(row_state.background.as_deref().map(str::to_owned))
        .chain(row_state.scheduled.as_deref().map(scheduled_line))
    {
        tooltip.push('\n');
        tooltip.push_str(&line);
    }
    tooltip
}

/// What a worktree's own state contributes to an indicator, as inputs rather
/// than widgets.
///
/// The navigation rail's row and the context inspector both resolve their
/// badges through this, so the two cannot report the same worktree
/// differently.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorktreeIndicators<'a> {
    /// The dirty badge's label, such as `3 changes`.
    pub dirty: Option<&'a str>,
    /// The count that label states.
    pub dirty_count: Option<u64>,
    /// How many paths are unresolved conflicts.
    pub conflicted: u64,
    pub pull_request: Option<&'a SidebarPullRequest>,
    pub pending_checks: bool,
}

pub fn worktree_indicators(worktree: &SidebarWorktree) -> WorktreeIndicators<'_> {
    let pull_request = worktree.chrome.pull_request.as_ref();
    WorktreeIndicators {
        dirty: worktree.chrome.dirty_badge.as_deref(),
        dirty_count: worktree
            .dirty
            .as_ref()
            .filter(|dirty| dirty.is_dirty())
            .map(dirty_count),
        conflicted: worktree
            .dirty
            .as_ref()
            .map_or(0, |dirty| u64::from(dirty.conflicted)),
        pull_request,
        pending_checks: pull_request.is_some_and(SidebarPullRequest::has_pending_checks),
    }
}

pub(super) fn worktree_view(
    project: &SidebarProject,
    worktree: &SidebarWorktree,
    primary: bool,
    selection: Option<SidebarSelection>,
    modal_open: bool,
    github: GitHubOffer,
    menus: ProjectMenus<'_>,
    row_state: WorktreeRowState,
    compact: bool,
    selection_count: Option<usize>,
    query: &str,
    show_changes_icons: bool,
) -> Element<'static, SidebarAction> {
    let project_id = project.id;
    let WorktreeRowState {
        attention,
        unread: agent_update,
        activity,
        ..
    } = row_state;
    let scheduled = row_state.scheduled.as_deref();
    let chrome = &worktree.chrome;
    // Whether the checkout is still there is not known, so its row recedes
    // and keeps only what leads to the panes in it.
    let failure = project.read_failure();
    let unreadable = failure.is_some();
    // A merged pull request's worktree has served its purpose, so hovering
    // it offers to delete it.
    let quick_delete = !primary
        && !unreadable
        && worktree
            .pull_request()
            .is_some_and(|pr| pr.state == Some(WorktreePullRequestState::Merged));
    let grid = RowGrid::child(compact);
    let deletion = worktree.deletion.as_ref();
    let deleting = deletion == Some(&RowDeletion::Deleting);
    let ink = if unreadable {
        RowInk::Muted
    } else {
        row_state.ink()
    };
    let shown = if compact {
        NameShown::none()
    } else {
        NameShown::default()
    };
    let mut status_width = 0.0_f32;
    let content = if compact {
        // The rail is for live news only. Dirty changes and pending checks are
        // durable facts about the worktree, kept in its tooltip and accessible
        // name and in the expanded row; drawn here they made every worktree
        // look like it wanted attention.
        let mut attention = attention;
        attention.union(AttentionSummary::card(activity, agent_update, None));
        let glyph = if deleting || unreadable {
            worktree_glyph_muted(rail::CHILD_GLYPH)
        } else {
            row_glyph(WorkspaceGlyph::Worktree(worktree), ink, rail::CHILD_GLYPH)
        };
        grid.rail(
            glyph,
            rail_deletion_badges(deletion, attention, scheduled.is_some()),
        )
    } else {
        let label = shown
            .text(search_text(
                &chrome.label,
                query,
                child_row_text_size(),
                deletion_ink(ink, deletion).text_class(),
                TitleWeight::Row,
            ))
            .width(Length::Fill)
            .into();
        let (indicator, width) = RowStatus::split(worktree_status(
            worktree,
            &row_state,
            primary,
            unreadable,
            show_changes_icons,
        ));
        status_width = width;
        let glyph = if deleting || unreadable {
            worktree_glyph_muted(CHILD_ROW_ICON_SIZE).into()
        } else {
            worktree_status_icon(worktree, false, ink)
        };
        grid.content(glyph, Some(label), indicator)
    };
    let selected = selection
        == Some(SidebarSelection::Worktree {
            project_id,
            worktree_id: worktree.id,
        });
    // A worktree on its way out is not somewhere to go: opening it would start
    // sessions in a directory Git is about to remove.
    let inert = modal_open || deleting;
    let action = grid
        .control(content, selected)
        .id(worktree_row_id("worktree.open", project_id, worktree.id))
        .name(with_deletion_name(
            worktree_accessible_name(worktree, primary, unreadable, &row_state),
            "worktree",
            &chrome.label,
            deletion,
        ))
        .on_press_maybe(gated(
            row_open(navigation::Current::Worktree(project, worktree)),
            inert,
        ));
    let action: Element<'static, SidebarAction> = action.into();
    let description = if unreadable {
        let mut lines = Vec::new();
        if worktree.branch.is_some() {
            lines.push(worktree.path.display().to_string());
        }
        if !deleting && let Some(failure) = failure {
            lines.push(unreadable_caption(failure));
        }
        lines.join("\n")
    } else {
        chrome.description.to_string()
    };
    let action = row_tooltip(
        action,
        shown,
        chrome.label.to_string(),
        worktree_tooltip(worktree, primary, failure, &row_state),
        row_state.last_active,
        false,
        deletion,
        description,
    );
    let controls = failed_deletion_controls(
        deletion,
        &chrome.label,
        FailedDeletionAnswers {
            retry: gated(
                SidebarAction::RetryWorktreeDeletion {
                    project_id,
                    worktree_id: worktree.id,
                },
                modal_open || unreadable,
            ),
            retry_id: worktree_row_id("worktree.retry-delete", project_id, worktree.id),
            dismiss: gated(
                SidebarAction::DismissWorktreeDeletion {
                    project_id,
                    worktree_id: worktree.id,
                },
                modal_open,
            ),
            dismiss_id: worktree_row_id("worktree.dismiss-delete", project_id, worktree.id),
        },
    )
    .or_else(|| {
        quick_delete.then(|| {
            vec![end_control(
                Icon::Delete,
                chrome.delete_name.to_string(),
                gated(
                    SidebarAction::ProjectCommand {
                        project_id,
                        worktree_id: Some(worktree.id),
                        command: ProjectCommand::Delete,
                    },
                    inert,
                ),
                worktree_row_id("worktree.delete", project_id, worktree.id),
            )]
        })
    });
    let action = match controls {
        Some(controls) => with_end_controls(
            action,
            controls,
            grid,
            selected,
            row_state.picked,
            status_width,
        ),
        None => action,
    };
    grid.mount(context_controls(
        action,
        project_id,
        Some(worktree.id),
        inert,
        true,
        worktree.branch.is_some(),
        github,
        ProjectMenus {
            primary,
            unreadable,
            known_pull_request: worktree.pull_request().is_some(),
            unborn: worktree.unborn,
            ..menus
        },
        selection_count,
        RowOffers {
            unread: row_state.unread,
            unfinished: row_state
                .unfinished
                .as_ref()
                .is_some_and(|left| left.settles),
        },
    ))
}

/// The plain worktree glyph, muted: a worktree being created or deleted, or
/// one of a project that could not be read.
fn worktree_glyph_muted(size: u16) -> widget::Container<'static, SidebarAction, cosmic::Theme> {
    widget::container(widget::icon(worktree_icon()).size(size)).class(theme::Container::custom(
        |theme| cosmic::iced::widget::container::Style {
            icon_color: Some(design::muted_icon_color(theme)),
            ..Default::default()
        },
    ))
}

fn worktree_status_icon(
    worktree: &SidebarWorktree,
    update: bool,
    ink: RowInk,
) -> Element<'static, SidebarAction> {
    crate::interaction::tooltip(
        worktree_status_glyph(worktree, update, ink),
        if update {
            "Unread agent update".to_owned()
        } else if let Some(pr) = &worktree.chrome.pull_request {
            pr.state_words().into_owned()
        } else {
            "Worktree status".to_owned()
        },
    )
}

/// A worktree row's glyph, with the dot beside it that marks an update.
fn worktree_status_glyph<Message: 'static>(
    worktree: &SidebarWorktree,
    update: bool,
    ink: RowInk,
) -> Element<'static, Message> {
    let glyph = row_glyph(WorkspaceGlyph::Worktree(worktree), ink, CHILD_ROW_ICON_SIZE);
    let dot = widget::container(cosmic::iced::widget::Space::new().width(4).height(4)).class(
        theme::Container::Custom(Box::new(move |theme| {
            cosmic::iced::widget::container::Style {
                background: update.then(|| {
                    cosmic::iced::Background::Color((*theme.cosmic().accent_color()).into())
                }),
                border: cosmic::iced::Border {
                    radius: 2.0.into(),
                    ..Default::default()
                },
                ..Default::default()
            }
        })),
    );
    widget::row::with_children(vec![glyph.into(), dot.into()])
        .align_y(Alignment::Center)
        .into()
}

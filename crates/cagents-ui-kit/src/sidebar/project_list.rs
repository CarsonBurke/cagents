use super::*;

/// Whether opening search can reveal a focusable input. Compact navigation
/// uses a popover so the rail never squeezes a text input into its icon width.
pub fn search_is_reachable(model: &SidebarModel, _mode: SidebarMode) -> bool {
    model.has_project_rows()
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

/// Wrapper around `SharedRevisioned<Vec<SidebarProject>>` that checks revision
/// or pointer identity in O(1) and counts fallback content comparisons in
/// tests.
#[derive(Debug, Clone)]
struct ProjectsProp(SharedRevisioned<Vec<SidebarProject>>);

impl PartialEq for ProjectsProp {
    fn eq(&self, other: &Self) -> bool {
        SharedRevisioned::same_revision_or_ptr(&self.0, &other.0) || {
            #[cfg(test)]
            PROJECT_COMPARISONS.with(|count| count.set(count.get() + 1));
            *self.0 == *other.0
        }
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
    drawn_followed_card: Option<CardId>,
    device: Option<String>,
    nav: FastEq<NavigationListState>,
    unavailable_projects: FastEq<Vec<UnavailableProject>>,
    project_ranks: FastEq<HashMap<PathBuf, usize>>,
    external_editors: FastEq<Vec<SidebarEditor>>,
    projects: ProjectsProp,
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
            drawn_followed_card: state.drawn_followed_card(),
            device: model.device.clone(),
            nav: FastEq(state.nav.clone()),
            unavailable_projects: FastEq(model.unavailable_projects.clone()),
            project_ranks: FastEq(model.project_ranks.clone()),
            external_editors: FastEq(model.external_editors.clone()),
            projects: ProjectsProp(model.projects.clone()),
        }
    }

    fn project_menus(&self) -> ProjectMenus<'_> {
        ProjectMenus {
            editors: &self.external_editors,
            device: self.device.as_deref(),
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
                modal_open,
                state.automation_attention,
                shortcuts,
                corner
                    .controls
                    .filter(|controls| controls.edge == WindowControlsEdge::Leading),
            ))
            .padding([0.0, space::XS]),
        )
        // The rule beneath the header runs on from the window's, across
        // the pane's own layer.
        .push(design::window_horizontal_rule())
        .push(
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

    // Rows hold still while the pointer rests on the list; see `ListHold`.
    content = content.push(crate::interaction::hover_region(
        widget::container(
            if model.has_project_rows() && !matches!(model.data_state, SidebarDataState::Error(_)) {
                crate::retained_subtree::view_pure(
                    SidebarProjectsProps::capture(model, state, compact, modal_open),
                    build_project_list,
                )
            } else {
                body(model, state, compact, modal_open)
            },
        )
        .width(Length::Fill)
        .height(Length::Fill),
        state.list_held(),
        SidebarAction::ListHover,
    ));
    content = content.width(Length::Fill).height(Length::Fill);

    design::docked_primary_layer(
        crate::interaction::layer(
            widget::container(content)
                .width(Length::Fill)
                .height(Length::Fill)
                .into(),
            // The pane's fill sets it apart from the content, as the
            // inspector's does, so its edge draws no rule at rest. The compact
            // rail has one width, so its edge has no handle either: a drag
            // there would silently retune a width the rail does not render.
            widget::container(if compact {
                Element::from(cosmic::iced::widget::Space::new())
            } else {
                resize_handle(width, modal_open).into()
            })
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

pub(super) fn header<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    compact: bool,
    loading: bool,
    modal_open: bool,
    shortcuts: &crate::settings::KeyboardShortcuts,
) -> Element<'a, SidebarAction> {
    let mut actions: Vec<Element<'a, SidebarAction>> = Vec::with_capacity(5);
    if !model.projects.is_empty() {
        let attention = state.nav.filter == SidebarFilter::Attention;
        actions.push(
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
            .name("Show projects needing attention")
            .pressed(attention)
            .id(attention_filter_focus_id())
            .on_press_maybe(gated(
                SidebarAction::SetFilter(if attention {
                    SidebarFilter::All
                } else {
                    SidebarFilter::Attention
                }),
                modal_open,
            ))
            .into(),
        );
        if !state.nav.checkouts_withheld {
            actions.push(checkouts_toggle(state, modal_open, shortcuts));
        }
    }
    if model.has_project_rows() {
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
                    widget::container(search(state, false))
                        .width(DEFAULT_EXPANDED_WIDTH)
                        .into()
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
    children.push(design::heading("Projects").into());
    children.push(
        cosmic::iced::widget::Space::new()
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
const CHECKOUTS_TOGGLE_NAME: &str = "Show checkouts";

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
        (false, true) => "Show checkouts in every project",
        (true, true) => "Hide checkouts",
        (false, false) => "Show checkouts in the All view",
        (true, false) => "Hide checkouts in the All view",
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
fn window_gestures<'a>(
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

/// The publish form's remote branch field, which takes focus as the form
/// opens.
pub fn publish_branch_focus_id(key: &ActiveWorktreeKey) -> Id {
    publish_branch_focus_id_for(PanelScope::Standalone, key)
}

pub fn publish_branch_focus_id_for(scope: PanelScope, key: &ActiveWorktreeKey) -> Id {
    scope.entity("panel.publish.branch", key.worktree_id)
}

/// The pane's first row, which on macOS shares the window's top-left corner
/// with the traffic lights: the expanded row starts after them, and the
/// rail, too narrow for them, starts below them.
pub(super) fn utilities<'a>(
    compact: bool,
    modal_open: bool,
    automation_attention: usize,
    shortcuts: &crate::settings::KeyboardShortcuts,
    controls: Option<WindowControls>,
) -> Element<'a, SidebarAction> {
    // The container around this row and the row itself each pad by XS.
    let inset = |extent: f32, padding: f32| (extent - padding).max(0.0);
    let toggle = crate::ui_controls::icon_button(
        Icon::Sidebar,
        crate::workspace_widget::shortcut_tooltip(
            crate::workspace_widget::GlobalShortcut::ToggleProjects,
            shortcuts,
        ),
    )
    .on_press_maybe(gated(SidebarAction::ToggleProjects, modal_open))
    .id(Id::new("command.toggle-projects"))
    .into();
    let [settings, automations, work] =
        utility_controls(modal_open, automation_attention, Some(shortcuts));
    if compact {
        let children: Vec<Element<'a, SidebarAction>> = vec![toggle, settings, automations, work];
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
    // The row's spacing also follows the space kept for the controls.
    let leading = controls.map(|controls| {
        cosmic::iced::widget::Space::new()
            .width(inset(controls.width, 2.0 * space::XS + space::XXS))
            .into()
    });
    window_gestures(
        widget::row::with_children(
            leading
                .into_iter()
                .chain([
                    settings,
                    automations,
                    work,
                    cosmic::iced::widget::Space::new()
                        .width(Length::Fill)
                        .into(),
                    toggle,
                ])
                .collect::<Vec<_>>(),
        )
        .align_y(Alignment::Center)
        .spacing(space::XXS)
        .padding([0.0, space::XS])
        .height(Length::Fixed(HEADER_HEIGHT))
        .width(Length::Fill),
    )
}

fn utility_controls<'a>(
    modal_open: bool,
    automation_attention: usize,
    shortcuts: Option<&crate::settings::KeyboardShortcuts>,
) -> [Element<'a, SidebarAction>; 3] {
    let label = shortcuts.map_or_else(
        || crate::interaction::TipBody::from("Settings"),
        |shortcuts| {
            crate::workspace_widget::shortcut_tooltip(
                crate::workspace_widget::GlobalShortcut::OpenSettings,
                shortcuts,
            )
            .into()
        },
    );
    let settings: Element<'a, SidebarAction> =
        crate::ui_controls::icon_button(Icon::Settings, label)
            .on_press_maybe(gated(SidebarAction::OpenSettings, modal_open))
            .id(stable_id("settings"))
            .into();
    let automations = crate::ui_controls::counted(
        crate::ui_controls::icon_button(Icon::Alarm, automations_label(automation_attention))
            .on_press_maybe(gated(SidebarAction::OpenAutomations, modal_open))
            .id(stable_id("automations")),
        automation_attention,
    );
    let work = crate::ui_controls::icon_button(Icon::Board, "Work board")
        .on_press_maybe(gated(SidebarAction::OpenWork, modal_open))
        .id(stable_id("work"))
        .into();
    [settings, automations, work]
}

/// The Automations control's name, with the count its badge shows.
fn automations_label(paused: usize) -> String {
    match paused {
        0 => "Automations".to_owned(),
        count => format!("Automations, {count} paused until you act"),
    }
}

// The standalone editor still mounts its utility controls below its file pane.
pub(super) fn footer<'a>(compact: bool, modal_open: bool) -> Element<'a, SidebarAction> {
    let [settings, automations, work] = utility_controls(modal_open, 0, None);
    if compact {
        widget::column::with_children(vec![work, automations, settings])
            .align_x(Alignment::Center)
            .spacing(space::XS)
            .padding(space::XS)
            .width(Length::Fill)
            .into()
    } else {
        widget::row::with_children(vec![work, automations, settings])
            .align_y(Alignment::Center)
            .padding(space::XS)
            .width(Length::Fill)
            .into()
    }
}

/// The project filter input.
///
/// A text input with no `on_input` is disabled, which is what standing it down
/// means here: the pane keeps the focus it held when the dialog opened, so a
/// keystroke the overlay does not consume would otherwise still be typed into
/// this box.
pub(super) fn search<'a>(state: &'a SidebarState, modal_open: bool) -> Element<'a, SidebarAction> {
    let width = Length::Fill;
    let mut input =
        crate::ui_controls::field::search("Search projects, branches, channels", &state.nav.query)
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
    match &model.data_state {
        SidebarDataState::Loading => loading(),
        SidebarDataState::Error(message) => error(message, compact, modal_open),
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
    let projects = filtered_projects(
        &props.projects.0,
        props.project_menus(),
        nav,
        props.drawn_followed_card,
        compact,
    );
    let query = project_filter_query(nav, compact);
    let unavailable = props
        .unavailable_projects
        .iter()
        .filter(|project| {
            query.is_empty()
                || search_score(&fold(&project.name), query.as_ref()).is_some()
                || search_score(&fold(&project.repository.to_string_lossy()), query.as_ref())
                    .is_some()
        })
        .collect::<Vec<_>>();
    let in_progress = in_progress_rows(&props.projects.0, nav, compact);
    let in_progress = (!in_progress.is_empty()).then(|| {
        in_progress_section(
            &in_progress,
            nav,
            props.drawn_followed_card,
            compact,
            modal_open,
        )
    });
    let sticky_viewport = row_interaction::StickyViewport::default();
    if projects.is_empty() && unavailable.is_empty() {
        let searching = (!compact || nav.controls_expanded) && !nav.query.trim().is_empty();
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
                        widget::column::with_children(vec![
                            empty(nav, compact, modal_open),
                            in_progress,
                        ])
                        .into()
                    }
                }
                None => empty(nav, compact, modal_open),
            },
            nav.filter,
            sticky_viewport,
        );
    }

    // Search results are revealed while their input is available, including
    // the compact popover. Otherwise preserve explicit project collapses.
    let searching = (!compact || nav.controls_expanded) && !nav.query.trim().is_empty();
    let selection = nav.drawn_selection();
    let rows = projects.len() + unavailable.len();
    let mut column =
        widget::column::with_capacity(rows).spacing(if compact { space::XS } else { space::S });
    let mut ids = Vec::with_capacity(rows);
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
                ));
                ids.push(Some(project_id));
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

    let mut column = RowInteraction::projects(
        column.into(),
        ids,
        !modal_open && !compact,
        sticky_viewport.clone(),
    );
    // Under the pointer, the control neither comes nor goes: it would move
    // the In progress rows below it.
    if nav
        .list_hold
        .get()
        .map_or(lists_kept_attention_rows(&projects), |hold| hold.hide_read)
    {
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
        widget::container(column)
            .padding(RowGrid::list_padding(compact))
            .width(Length::Fill)
            .into(),
        nav.filter,
        sticky_viewport,
    )
}

/// Whether the Attention list holds a row only because it was dealt with
/// there and has not needed attention since.
pub(super) fn lists_kept_attention_rows(projects: &[FilteredProject<'_>]) -> bool {
    projects.iter().any(|project| {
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
/// hide kept rows that hiding still drops. Its name extends the visible
/// "Hide read" to say it drops handled rows too, keeping the label within it.
fn hide_read_attention(compact: bool, modal_open: bool) -> Element<'static, SidebarAction> {
    let action = gated(SidebarAction::HideReadAttention, modal_open);
    let id = stable_id("attention.hide_read");
    if compact {
        return icon_action(Icon::Hide, "Hide read and handled rows", action, id);
    }
    widget::container(
        crate::ui_controls::button::quiet("Hide read")
            .name("Hide read and handled rows")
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
                .class(cosmic::style::iced::Scrollable::Minimal)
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
fn pane_fill(theme: &cosmic::Theme) -> cosmic::iced::Color {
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
        .center(Length::Fill)
        .padding(space::M)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

pub(super) fn error<'a>(
    message: &'a str,
    compact: bool,
    modal_open: bool,
) -> Element<'a, SidebarAction> {
    if compact {
        return widget::container(
            widget::column::with_children(vec![
                Icon::Warning.handle().icon().size(STATUS_ICON_SIZE).into(),
                icon_action(
                    Icon::Refresh,
                    format!("Couldn't load projects. {message}. Try again"),
                    gated(SidebarAction::Refresh, modal_open),
                    stable_id("error.retry"),
                ),
            ])
            .spacing(space::S)
            .align_x(Alignment::Center),
        )
        .center(Length::Fill)
        .height(Length::Fill)
        .into();
    }
    widget::container(
        widget::column::with_children(vec![
            Icon::Warning.handle().icon().size(STATUS_ICON_SIZE).into(),
            design::heading("Couldn’t load projects").into(),
            design::caption(message)
                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                .into(),
            crate::ui_controls::button::secondary("Try again")
                .id(stable_id("error.retry"))
                .on_press_maybe(gated(SidebarAction::Refresh, modal_open))
                .into(),
        ])
        .align_x(Alignment::Center)
        .spacing(space::S),
    )
    .center(Length::Fill)
    .padding(space::L)
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

pub(super) fn empty(
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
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
                "No projects",
                "Open a folder to add a project.",
                "Open folder",
                SidebarAction::OpenRepositoryPicker,
            ),
            SidebarFilter::Attention => (
                Icon::Check,
                "No unread updates",
                "No panes currently need your attention.",
                "Show all",
                SidebarAction::SetFilter(SidebarFilter::All),
            ),
        }
    };
    if compact {
        return icon_action(
            icon_name,
            format!("{title}. {detail} {action_label}"),
            gated(action, modal_open),
            stable_id("empty.action"),
        );
    }
    let action_icon = if searching {
        Icon::Clear
    } else if nav.filter == SidebarFilter::All {
        Icon::OpenFolder
    } else {
        Icon::Tree
    };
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

    const fn child(compact: bool) -> Self {
        Self {
            kind: RowKind::Child,
            compact,
        }
    }

    pub(super) fn gutter(self) -> f32 {
        if self.compact { 0.0 } else { ROW_GUTTER }
    }

    fn height(self) -> f32 {
        match self.kind {
            RowKind::Project => PROJECT_HEADER_HEIGHT,
            RowKind::Child => WORKTREE_ROW_HEIGHT,
        }
    }

    /// The scroll viewport's own inset, rail included.
    ///
    /// The rail belongs to the content inside the viewport rather than to a
    /// container around the scrollable: an outer gutter moves the thumb along
    /// with the content and leaves the two touching exactly as before. The
    /// compact rail mirrors the scrollbar's rail on the left, which leaves
    /// exactly [`rail::CELL_WIDTH`] centred in the pane.
    fn list_padding(compact: bool) -> Padding {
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
    /// by the live indicator while there is one.
    ///
    /// Durable badges - primary, detached, locked, dirty, checks - are pushed
    /// after this and inherit the gutter: they are facts about a worktree
    /// rather than live activity, so they neither compete with the indicator
    /// nor move when an agent wakes up.
    fn content<'a>(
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
                // The indicator's column is laid out only while it has
                // something in it, so an idle row's label reaches its end.
                let width = if status.is_some() {
                    ROW_STATUS_WIDTH
                } else {
                    0.0
                };
                let status = at_least(slot(status), width, Alignment::Center);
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

    /// A rail row's content: its glyph and corner badges, and nothing else.
    fn rail<'a>(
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
    fn control<'a>(
        self,
        content: RowContent<'a>,
        selected: bool,
    ) -> button::Button<'a, SidebarAction> {
        if self.compact {
            return rail::control(content.into(), selected);
        }
        button::custom(content)
            .class(match self.kind {
                RowKind::Project => row_button_style::<false, false, SIDEBAR_FILL>(selected),
                RowKind::Child => row_button_style::<true, false, SIDEBAR_FILL>(selected),
            })
            .selected(selected)
            .padding([0.0, self.gutter()])
            .width(Length::Fill)
            .height(Length::Fixed(self.height()))
    }

    /// Navigation rows share the entire list width and the same icon column.
    fn mount<'a>(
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
    let reserve = commands.len() as f32 * ICON_CONTROL_SIZE;
    let identity = RowInteraction::actions(
        identity,
        widget::container(
            widget::row::with_children(commands)
                .align_y(Alignment::Center)
                .height(PROJECT_HEADER_HEIGHT),
        )
        .align_right(Length::Fill)
        .into(),
        reserve,
    );
    widget::row::with_children(vec![identity, disclosure])
        .align_y(Alignment::Center)
        .width(Length::Fill)
        .into()
}

/// What a folded project holds: the badge's short form, and the full
/// description its accessible name reads.
pub(super) struct FoldedContents {
    pub(super) badge: String,
    pub(super) described: String,
}

impl FoldedContents {
    /// `channels` channels and `others` of `noun` (worktrees or panes). One
    /// kind is named; a mix is counted as items in the badge, and broken
    /// down in the description.
    pub(super) fn of(channels: usize, others: usize, noun: &str) -> Self {
        let counted = |count: usize, noun: &str| match count {
            1 => format!("1 {noun}"),
            count => format!("{count} {noun}s"),
        };
        match (channels, others) {
            (channels, 0) => {
                let text = counted(channels, "channel");
                Self {
                    badge: text.clone(),
                    described: text,
                }
            }
            (0, others) => {
                let text = counted(others, noun);
                Self {
                    badge: text.clone(),
                    described: text,
                }
            }
            (channels, others) => Self {
                badge: counted(channels + others, "item"),
                described: format!(
                    "{}, {}",
                    counted(channels, "channel"),
                    counted(others, noun)
                ),
            },
        }
    }
}

#[derive(Default)]
pub(super) struct ProjectIdentityDetails<'a> {
    contents: Option<&'a str>,
    scheduled: Option<&'a str>,
    /// What the header's trailing indicator shows, which its name says in
    /// the words the indicator's tooltip does, as a channel or pane row's
    /// name says its own.
    attention: AttentionSummary,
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
    let label = (!compact).then(|| project_name_label(project, query));
    let mut name = if compact {
        chrome.compact_open_name.to_string()
    } else {
        chrome.open_name.to_string()
    };
    if let Some(contents) = details.contents {
        name.push_str(", ");
        name.push_str(contents);
    }
    let attention = details.attention.description();
    if !attention.is_empty() {
        name.push_str(", ");
        name.push_str(&attention);
    }
    if let Some(scheduled) = details.scheduled {
        name.push_str(", ");
        name.push_str(&scheduled_line(scheduled));
    }
    let control = grid
        .control(
            grid.content(project_icon(project, ROW_ICON_SIZE), label, None),
            selected,
        )
        .id(chrome.open_id.clone())
        .name(name)
        .on_press_maybe(
            project_heading_action(project).and_then(|action| gated(action, modal_open)),
        );
    let tip: Cow<'static, str> = if compact {
        Cow::Owned(chrome.compact_open_name.to_string())
    } else {
        Cow::Owned(project.folder().display().to_string())
    };
    grid.mount(crate::interaction::tooltip(control, tip))
}

pub(super) fn row_open(current: navigation::Current<'_>) -> SidebarAction {
    SidebarAction::ActivateRow(navigation::Activation::open(current))
}

pub(super) fn project_heading_action(project: &SidebarProject) -> Option<SidebarAction> {
    navigation::Activation::project_heading(project).map(SidebarAction::ActivateRow)
}

/// The project's name, on one line, fading rather than wrapping so a long
/// name cannot change a header's height.
fn project_name_label(project: &SidebarProject, query: &str) -> Element<'static, SidebarAction> {
    name_label(&project.name, query)
}

fn name_label(name: &str, query: &str) -> Element<'static, SidebarAction> {
    search_label(
        name,
        query,
        design::TEXT_HEADING,
        theme::Text::default(),
        true,
    )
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
        let label = crate::ui_controls::fade_text(operation.label.to_string())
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
        let control = crate::interaction::tooltip(control, operation.detail.to_string());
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
        grid.mount(crate::interaction::tooltip(
            control,
            operation.detail.to_string(),
        ))
    })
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

/// A project whose checkout could not be read, or that waits on its device.
///
/// The row keeps the project's name, because the reader's first question is
/// which project is unreadable, and is drawn by [`stand_in_row`] as every
/// unavailable project's is. The project's worktrees, channels and pull
/// requests are not drawn, because the read which would have listed them is
/// the read that failed and rows left over from an earlier one would claim a
/// structure the project cannot currently be shown to have. Worktree
/// operations are drawn, because a `git worktree add` this application is
/// running is still running, and its cancel is the only way to stop it.
///
/// A project waiting on its device has nothing listed yet. Its row says,
/// quietly and as the window's chats and terminals do, that it loads once
/// the device is back, with no warning and no Try again: the window's banner
/// already names the outage, and a read now could only fail the same way.
fn unreachable_project<'a>(
    project: &'a SidebarProject,
    nav: &NavigationListState,
    stand_in: StandIn<'a>,
    compact: bool,
    modal_open: bool,
    sticky_viewport: row_interaction::StickyViewport,
) -> Element<'static, SidebarAction> {
    let chrome = &project.chrome;
    let waiting = matches!(stand_in, StandIn::Waiting(_));
    stand_in_row(
        StandInRow {
            name: &project.name,
            avatar: project.avatar.as_ref(),
            icon: if waiting {
                project_icon(project, ROW_ICON_SIZE)
            } else {
                toned_icon(Icon::Warning, BadgeTone::Warning)
            },
            stand_in,
            reloading: project.reloading,
            retry: project_heading_action(project),
            remove: (!waiting).then_some(SidebarAction::ProjectCommand {
                project_id: project.id,
                worktree_id: None,
                command: ProjectCommand::Remove,
            }),
            open_id: Some(chrome.open_id.clone()),
            retry_id: Some(chrome.retry_id.clone()),
            selection: Some(SelectionRow::Project(project.id)),
            operations: if compact {
                compact_operation_rows(project, modal_open).collect()
            } else {
                operation_rows(project, modal_open).collect()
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
    stand_in_row(
        StandInRow {
            name: &project.name,
            avatar: None,
            icon: toned_icon(Icon::Warning, BadgeTone::Warning),
            stand_in: StandIn::Unreadable(&project.reason),
            reloading: project.reloading,
            retry: (!project.reloading)
                .then(|| SidebarAction::RetryUnavailableProject(project.repository.clone())),
            remove: Some(SidebarAction::RemoveUnavailableProject(
                project.repository.clone(),
            )),
            open_id: None,
            retry_id: None,
            selection: None,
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
    remove: Option<SidebarAction>,
    open_id: Option<Id>,
    retry_id: Option<Id>,
    selection: Option<SelectionRow>,
    /// The project's worktree operations, already laid out for the mode.
    operations: Vec<Element<'static, SidebarAction>>,
}

/// One row for every project that cannot be listed: its name under a
/// warning, the reason beneath it, aligned with the name, and the two ways
/// out of the state, Try again and Remove. Pressing the header tries again,
/// and its context menu offers both, which is how the compact rail, with no
/// room for buttons, reaches Remove.
fn stand_in_row(
    row: StandInRow<'_>,
    nav: &NavigationListState,
    compact: bool,
    modal_open: bool,
    sticky_viewport: row_interaction::StickyViewport,
) -> Element<'static, SidebarAction> {
    let grid = RowGrid::project(compact);
    let waiting = matches!(row.stand_in, StandIn::Waiting(_));
    // A dialog disables both buttons rather than hiding either, so the row
    // keeps its shape while the dialog covers it.
    let removable = row.remove.is_some();
    let retry = row.retry.and_then(|action| gated(action, modal_open));
    let remove = row.remove.and_then(|action| gated(action, modal_open));
    let (description, caption) = match row.stand_in {
        StandIn::Unreadable(reason) => {
            let reason = crate::ui_controls::sentence(reason);
            let progress = if row.reloading {
                "Trying again"
            } else {
                "Try again"
            };
            (
                format!("Couldn’t read project {}. {reason} {progress}", row.name),
                // A raw failure such as Git's needs saying what it stopped.
                format!("Couldn’t read this project. {reason}"),
            )
        }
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
        grid.content(row.icon, Some(name_label(row.name, &nav.query)), None)
    };
    let mut control = grid
        .control(content, false)
        .name(description.clone())
        .on_press_maybe(retry.clone());
    if let Some(id) = row.open_id {
        control = control.id(id);
    }
    let control = grid.mount(crate::interaction::tooltip(control, description.clone()));
    let control = stand_in_menu(control, retry.clone(), remove.clone());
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
    let mut failure = widget::column::with_capacity(2)
        .spacing(space::XS)
        .width(Length::Fill)
        .push(design::caption(caption).wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph));
    if !waiting {
        // Each control is named after its project, because two unreadable
        // projects would otherwise offer a reader two controls announced
        // identically.
        let mut try_again = crate::ui_controls::button::secondary(if row.reloading {
            "Trying again…"
        } else {
            "Try again"
        })
        .name(description)
        .on_press_maybe(retry);
        if let Some(id) = row.retry_id {
            try_again = try_again.id(id);
        }
        let mut actions = widget::row::with_capacity(2)
            .spacing(space::XS)
            .align_y(Alignment::Center)
            .push(try_again);
        if removable {
            actions = actions.push(
                crate::ui_controls::button::quiet("Remove…")
                    .name(format!("Remove project {}", row.name))
                    .on_press_maybe(remove),
            );
        }
        failure = failure.push(actions);
    }
    let mut details = widget::column::with_capacity(row.operations.len() + 1)
        .spacing(space::XS)
        // The reason and its actions start where the project's name does.
        .push(widget::container(failure).padding(Padding {
            left: ROW_GUTTER + design::list::TEXT_INDENT,
            ..Padding::ZERO
        }));
    for operation in row.operations {
        details = details.push(operation);
    }
    // Grouped like every other project row, because the enclosing list
    // hit-tests each row's header through `sticky_header_bounds` whether the
    // row pins its header or not, and an ungrouped row would put the drag
    // origin over the reason and the retry once it scrolled past the top.
    RowInteraction::group(header, details.into(), sticky_viewport)
}

/// The header's context menu: Try again, while it can run, and Remove.
fn stand_in_menu(
    content: Element<'static, SidebarAction>,
    retry: Option<SidebarAction>,
    remove: Option<SidebarAction>,
) -> Element<'static, SidebarAction> {
    use widget::menu::{Item, items};
    if retry.is_none() && remove.is_none() {
        return content;
    }
    crate::interaction::context_menu_lazy(content, move || {
        let mut entries = Vec::with_capacity(2);
        if let Some(retry) = &retry {
            entries.push(Item::Button(
                "Try again".to_owned(),
                Some(Icon::Refresh.handle()),
                StandInCommand(retry),
            ));
        }
        if let Some(remove) = &remove {
            entries.push(Item::Button(
                "Remove project…".to_owned(),
                Some(Icon::Delete.handle()),
                StandInCommand(remove),
            ));
        }
        items(&std::collections::HashMap::new(), entries)
    })
}

/// A stand-in row's menu entry, which presses what the row's own control
/// does.
#[derive(Clone, Copy, Debug)]
struct StandInCommand<'a>(&'a SidebarAction);

impl PartialEq for StandInCommand<'_> {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}

impl Eq for StandInCommand<'_> {}

impl widget::menu::Action for StandInCommand<'_> {
    type Message = SidebarAction;

    fn message(&self) -> SidebarAction {
        self.0.clone()
    }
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
    let count = project
        .worktrees
        .iter()
        .filter(|worktree| !project.is_primary_worktree(&worktree.path))
        .count();
    let attention = if expanded {
        AttentionSummary::default()
    } else {
        nav.grouped_attention(project)
    };
    // Folded, the row speaks for the linked worktrees' rows, loop marks too.
    let scheduled = (!expanded)
        .then(|| nav.row_schedule(ScheduledRow::Worktrees(project.id)))
        .flatten();
    let mut name = format!(
        "{} Worktrees ({count}){}",
        if expanded { "Collapse" } else { "Expand" },
        if attention.state().is_some() {
            format!(", {}", attention.description())
        } else {
            String::new()
        }
    );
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
        let status = attention_status(attention, StatusTooltip::Row)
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
    let control = grid
        .control(content, false)
        .id(worktree_group_focus_id(project.id))
        .name(name.clone())
        .on_press_maybe(gated(
            SidebarAction::ToggleWorktrees(project.id),
            modal_open,
        ));
    RowInteraction::worktree_disclosure(
        grid.mount(crate::interaction::tooltip(control, name)),
        project.id,
        !modal_open,
    )
}

/// Whether the project's checkouts sit behind a "Worktrees" disclosure. The
/// Attention list lists no checkout rows, so it has none to fold away.
fn has_worktree_group(project: &SidebarProject, nav: &NavigationListState) -> bool {
    nav.filter != SidebarFilter::Attention
        && nav.worktree_display(project.id) == crate::settings::SidebarWorktrees::Grouped
        && project
            .worktrees
            .iter()
            .any(|worktree| !project.is_primary_worktree(&worktree.path))
}

pub(super) fn primary_worktree_id(project: &SidebarProject) -> Option<WorktreeId> {
    project
        .worktrees
        .iter()
        .find(|worktree| project.is_primary_worktree(&worktree.path))
        .map(|worktree| worktree.id)
}

pub(super) fn member_is_grouped(primary: Option<WorktreeId>, row: SelectionRow) -> bool {
    matches!(row, SelectionRow::Worktree(_, id) if Some(id) != primary)
}

pub(super) fn ordered_members<T>(
    members: &mut [T],
    project: &SidebarProject,
    nav: &NavigationListState,
    row: impl Fn(&T) -> SelectionRow,
) {
    if nav.query.trim().is_empty() {
        apply_partial_navigation_order(members, &project.navigation_order, |entry| {
            navigation_item(project, row(entry))
        });
    } else {
        let ranks = navigation_search_ranks(project, &fold(nav.query.trim()));
        members.sort_by_cached_key(|entry| ranks.get(&row(entry)).copied().unwrap_or(usize::MAX));
    }
    if nav.worktree_display(project.id) != crate::settings::SidebarWorktrees::Expanded {
        // Stable partition preserves the relative channel and worktree orders.
        let primary = primary_worktree_id(project);
        members.sort_by_key(|entry| member_is_grouped(primary, row(entry)));
    }
}

fn member_rows(
    members: Vec<(SelectionRow, Element<'static, SidebarAction>)>,
    project: &SidebarProject,
    nav: &NavigationListState,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let ids = members.iter().map(|(row, _)| *row).collect();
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
    let content = widget::column::with_children(members.into_iter().map(|(_, element)| element))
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

pub(super) fn project_view<'a>(
    project: &FilteredProject<'a>,
    expanded: bool,
    compact: bool,
    selection: Option<SidebarSelection>,
    modal_open: bool,
    sticky_viewport: row_interaction::StickyViewport,
) -> Element<'static, SidebarAction> {
    let entity = project.project;
    let nav = project.nav;
    let chrome = &entity.chrome;
    let project_id = entity.id;
    if let Some(stand_in) = entity.stand_in() {
        return unreachable_project(entity, nav, stand_in, compact, modal_open, sticky_viewport);
    }
    let selection = header_selection(entity, nav, project.drawn_followed_card, selection);
    if compact {
        return compact_project(project, expanded, selection, modal_open, sticky_viewport);
    }

    let worktree_count = project.worktrees.len();
    let has_children =
        worktree_count > 0 || !project.channels.is_empty() || !project.cards.is_empty();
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
    // A folded header speaks for every row under it, loop marks too, and a
    // Folder's for its root, which has no row of its own.
    let scheduled = if !expanded {
        nav.row_schedule(ScheduledRow::Project(project_id))
    } else if entity.kind == ProjectKind::Folder && !attention_list {
        nav.row_schedule(ScheduledRow::Worktree(project_id, folder_root(entity)))
    } else {
        None
    }
    .filter(|_| header_attention.state().is_none());
    // A folded project says what it holds in words, so the count can't be
    // read as a count of the status mark beside it.
    let contents = (!expanded).then(|| {
        let (others, noun) = if nav.lists_panes(entity) {
            (entity.panes.len(), "pane")
        } else {
            (entity.worktrees.len(), "worktree")
        };
        FoldedContents::of(entity.channels.len(), others, noun)
    });
    let project_identity = project_identity_row(
        entity,
        selection == Some(SidebarSelection::Project(project_id)),
        modal_open,
        false,
        &nav.query,
        ProjectIdentityDetails {
            contents: contents
                .as_ref()
                .map(|contents| contents.described.as_str()),
            scheduled,
            attention: header_attention,
        },
    );

    let disclosure: Element<'static, SidebarAction> = if has_children {
        icon_action(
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
            gated(SidebarAction::ToggleProject(project_id), modal_open),
            chrome.toggle_id.clone(),
        )
    } else {
        cosmic::iced::widget::Space::new()
            .width(Length::Fixed(ICON_CONTROL_SIZE))
            .height(Length::Fixed(ICON_CONTROL_SIZE))
            .into()
    };
    let add_worktree = icon_action(
        Icon::WorktreeAdd,
        chrome.new_worktree_name.to_string(),
        gated(
            SidebarAction::NewWorktree {
                project_id,
                repository: entity.repository.clone(),
            },
            modal_open,
        ),
        chrome.new_worktree_id.clone(),
    );
    let add_channel = icon_action(
        Icon::ChannelAdd,
        chrome.new_channel_name.to_string(),
        gated(SidebarAction::NewChannel { project_id }, modal_open),
        chrome.new_channel_id.clone(),
    );
    let mut identity = widget::row::with_children(vec![project_identity])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .width(Length::Fill);
    // The badge and the indicator sit beside the header's control rather
    // than in it, and its name already says both, so assistive technology
    // hears them once, as part of the control they describe.
    if let Some(contents) = contents {
        identity = identity.push(crate::ui_controls::decorative(
            crate::ui_controls::count_badge(contents.badge, Default::default()),
        ));
    }
    // The adjacent identity's tooltip shows the project path.
    // Folded, the header speaks for every row under it, so its unread count
    // stands for their work; open, the rows show their own.
    let indicator = if expanded {
        attention_indicator(header_attention)
    } else {
        folded_project_indicator(header_attention)
    };
    if let Some(indicator) = indicator.or_else(|| {
        scheduled.map(|scheduled| {
            crate::interaction::tooltip(scheduled_status().element, scheduled_line(scheduled))
        })
    }) {
        identity = identity.push(crate::ui_controls::decorative(indicator));
    }
    let header = project_header_row(
        identity.into(),
        if entity.kind == ProjectKind::Git {
            vec![add_channel, add_worktree]
        } else {
            vec![add_channel]
        },
        disclosure,
    );
    let header = context_controls_with_display(
        header,
        project_id,
        None,
        modal_open,
        entity.kind == ProjectKind::Git,
        true,
        entity.github_ready,
        project.menus,
        nav.rows.group_size(SelectionRow::Project(project_id)),
        nav.checkout_choices(entity.id),
    );
    let header =
        RowInteraction::selectable(header, SelectionRow::Project(project_id), nav, !modal_open);
    let mut column = widget::column::with_capacity(worktree_count + 2);
    for row in operation_rows(entity, modal_open) {
        column = column.push(row);
    }

    if expanded {
        let mut members = Vec::new();
        for channel in &project.channels {
            members.push((
                SelectionRow::Channel(channel.id),
                RowInteraction::selectable(
                    channel_view(
                        entity,
                        channel,
                        nav.channel_listing(channel),
                        nav.shown_attention(channel.attention),
                        modal_open,
                        false,
                        nav.rows.group_size(SelectionRow::Channel(channel.id)),
                        &nav.query,
                        nav.opens_in_new_slot(SelectionRow::Channel(channel.id)),
                    ),
                    SelectionRow::Channel(channel.id),
                    nav,
                    !modal_open && channel.deletion != Some(RowDeletion::Deleting),
                ),
            ));
        }
        for &worktree in project
            .worktrees
            .iter()
            .filter(|worktree| nav.shows_worktree(entity, worktree))
        {
            members.push((
                SelectionRow::Worktree(project_id, worktree.id),
                RowInteraction::selectable(
                    worktree_view(
                        entity,
                        worktree,
                        entity.is_primary_worktree(&worktree.path),
                        selection,
                        modal_open,
                        entity.github_ready,
                        project.menus,
                        nav.worktree_row_state(project_id, worktree.id),
                        false,
                        nav.rows
                            .group_size(SelectionRow::Worktree(project_id, worktree.id)),
                        &nav.query,
                        !nav.hide_worktree_changes_icons,
                    ),
                    SelectionRow::Worktree(project_id, worktree.id),
                    nav,
                    !modal_open && worktree.deletion != Some(RowDeletion::Deleting),
                ),
            ));
        }
        for card in &project.cards {
            members.push((
                SelectionRow::Card(card.id),
                card_view(
                    entity,
                    card,
                    nav,
                    project.drawn_followed_card,
                    modal_open,
                    false,
                ),
            ));
        }
        ordered_members(&mut members, entity, nav, |(row, _)| *row);
        if has_worktree_group(entity, nav) {
            let primary = primary_worktree_id(entity);
            let (grouped, top): (Vec<_>, Vec<_>) = members
                .into_iter()
                .partition(|(row, _)| member_is_grouped(primary, *row));
            column = column.push(member_rows(top, entity, nav, modal_open));
            column = column.push(worktree_group_row(entity, nav, false, modal_open));
            column = column.push(member_rows(grouped, entity, nav, modal_open));
        } else {
            column = column.push(member_rows(members, entity, nav, modal_open));
        }
    }

    RowInteraction::group(header, column.into(), sticky_viewport)
}

/// The key a Folder's root goes by, which has no worktree row.
pub(super) fn folder_root(project: &SidebarProject) -> WorktreeId {
    WorktreeId::from_uuid(project.id.as_uuid())
}

pub fn is_primary_worktree(repository: &Path, worktree: &Path) -> bool {
    crate::workspace_model::primary_checkout(repository) == worktree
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
    scheduled: Option<&str>,
) -> Element<'static, SidebarAction> {
    let (initials, color) = project_identity(&project.name);
    let chip = rail::project_chip(project.avatar.as_ref(), initials, color, false);
    let news = nav.project_attention(project.id).description();
    let mut description = project.name.clone();
    for worktree in &project.worktrees {
        use std::fmt::Write as _;
        let selected = nav.selection
            == Some(SidebarSelection::Worktree {
                project_id: project.id,
                worktree_id: worktree.id,
            });
        let _ = write!(
            description,
            "\n{}{}: {}",
            if selected { "Selected " } else { "" },
            worktree.label(),
            status_summary(
                worktree.detached,
                worktree.locked,
                worktree.dirty.as_ref(),
                worktree.untracked_omitted,
                worktree.ahead,
                worktree.behind
            )
        );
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
    if let Some(scheduled) = scheduled {
        let line = scheduled_line(scheduled);
        description.push('\n');
        description.push_str(&line);
        tip.push('\n');
        tip.push_str(&line);
    }
    let grid = RowGrid::project(true);
    let control = grid
        .control(
            grid.rail(
                chip,
                badge
                    .map_or_else(rail::Badges::default, |summary| {
                        rail::Badges::attention(nav.shown_attention(summary))
                    })
                    .scheduled(scheduled.is_some()),
            ),
            selected,
        )
        .id(project.chrome.open_id.clone())
        .name(description)
        .on_press_maybe(
            project_heading_action(project).and_then(|action| gated(action, modal_open)),
        );
    grid.mount(crate::interaction::tooltip(control, tip))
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
    for row in compact_operation_rows(entity, modal_open) {
        column = column.push(row);
    }
    let mut members = Vec::new();
    let drawn_channels: Vec<&SidebarChannel> = project
        .channels
        .iter()
        .copied()
        .filter(|channel| expanded && compact_rail_shows_channel(nav, channel))
        .collect();
    for channel in &drawn_channels {
        members.push((
            SelectionRow::Channel(channel.id),
            RowInteraction::selectable(
                channel_view(
                    entity,
                    channel,
                    nav.channel_listing(channel),
                    nav.shown_attention(channel.attention),
                    modal_open,
                    true,
                    nav.rows.group_size(SelectionRow::Channel(channel.id)),
                    &nav.query,
                    nav.opens_in_new_slot(SelectionRow::Channel(channel.id)),
                ),
                SelectionRow::Channel(channel.id),
                nav,
                !modal_open && channel.deletion != Some(RowDeletion::Deleting),
            ),
        ));
    }
    for &worktree in project.worktrees.iter().filter(|worktree| {
        expanded
            && nav.shows_worktree(entity, worktree)
            && compact_rail_shows_worktree(nav, entity.id, worktree)
    }) {
        members.push((
            SelectionRow::Worktree(entity.id, worktree.id),
            RowInteraction::selectable(
                worktree_view(
                    entity,
                    worktree,
                    entity.is_primary_worktree(&worktree.path),
                    selection,
                    modal_open,
                    entity.github_ready,
                    project.menus,
                    nav.worktree_row_state(entity.id, worktree.id),
                    true,
                    nav.rows
                        .group_size(SelectionRow::Worktree(entity.id, worktree.id)),
                    &nav.query,
                    !nav.hide_worktree_changes_icons,
                ),
                SelectionRow::Worktree(entity.id, worktree.id),
                nav,
                !modal_open && worktree.deletion != Some(RowDeletion::Deleting),
            ),
        ));
    }
    for card in project.cards.iter().filter(|_| expanded) {
        members.push((
            SelectionRow::Card(card.id),
            card_view(
                entity,
                card,
                nav,
                project.drawn_followed_card,
                modal_open,
                true,
            ),
        ));
    }
    if !nav.query.trim().is_empty() {
        let ranks = navigation_search_ranks(entity, &fold(nav.query.trim()));
        members.sort_by_cached_key(|(row, _)| ranks.get(row).copied().unwrap_or(usize::MAX));
    }
    let has_children = !members.is_empty() || !entity.operations.is_empty();
    // Drawn children carry their own badges, so only an empty group needs
    // the full project aggregate. In All, a Folder root has no row of its
    // own and hidden checkouts leave their panes' rows, so the chip keeps
    // what no drawn channel or pane carries. The Attention list draws every
    // row it counts, in its main section or In progress, so its chip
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
    let header = context_controls_with_display(
        compact_project_identity(
            entity,
            selected,
            modal_open,
            nav,
            badge,
            // A chip with nothing under it speaks for every row it folds,
            // and a Folder's in All for its root.
            if members.is_empty() {
                nav.row_schedule(ScheduledRow::Project(entity.id))
            } else if entity.kind == ProjectKind::Folder && nav.filter == SidebarFilter::All {
                nav.row_schedule(ScheduledRow::Worktree(entity.id, folder_root(entity)))
            } else {
                None
            },
        ),
        entity.id,
        None,
        modal_open,
        entity.kind == ProjectKind::Git,
        true,
        entity.github_ready,
        project.menus,
        nav.rows.group_size(SelectionRow::Project(entity.id)),
        nav.checkout_choices(entity.id),
    );
    let header =
        RowInteraction::selectable(header, SelectionRow::Project(entity.id), nav, !modal_open);
    let primary = primary_worktree_id(entity);
    if nav.worktree_display(entity.id) != crate::settings::SidebarWorktrees::Expanded {
        members.sort_by_key(|(row, _)| member_is_grouped(primary, *row));
    }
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

    fn text_class(self) -> theme::Text {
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

/// A row outside the channels that says its idle chats will run again by
/// themselves; see [`SidebarState::scheduled_rows`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ScheduledRow {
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
    /// What its idle chats will run by themselves; see [`ScheduledRow`].
    pub(super) scheduled: Option<Arc<str>>,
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
        WorkspaceMark::Project(project) => project_icon(project, ROW_ICON_SIZE),
        WorkspaceMark::Folder => folder_icon(ROW_ICON_SIZE),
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
    chats: usize,
    scheduled: Option<&str>,
) -> Option<RowStatus<SidebarAction>> {
    attention_status(attention, StatusTooltip::Row)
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

/// The one live indicator a worktree or checkout row shows in its reserved
/// slot. Every attention state outranks the loop mark, which asks nothing of
/// the user; without it a looping chat's row reads as finished between runs.
pub(super) fn worktree_status(row_state: &WorktreeRowState) -> Option<RowStatus<SidebarAction>> {
    match worktree_indicator(row_state)? {
        // The row tooltip describes the checkout and its schedule. Live
        // attention still needs the mark's own tooltip.
        // The row's name says the same news and its agent's state, so the
        // mark is not read again after it.
        WorktreeIndicator::Attention(summary) => attention_status(summary, StatusTooltip::Mark)
            .map(|status| RowStatus {
                element: crate::ui_controls::decorative(status.element),
                width_bound: status.width_bound,
            }),
        WorktreeIndicator::Scheduled => Some(scheduled_status()),
    }
}

/// Which of its states a worktree row's slot shows; see [`worktree_status`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WorktreeIndicator {
    Attention(AttentionSummary),
    Scheduled,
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
/// Unread news on its own is an accent count badge, the same pill the
/// projects rail pins to a glyph. A more urgent state keeps its own mark at
/// the end, where every row's state sits, with the unread count badged beside
/// it: the count stays the accent's, so a red or yellow mark never reads as
/// a count of failures or waits. The tooltip says the whole summary.
pub fn attention_indicator<Message: Clone + 'static>(
    summary: AttentionSummary,
) -> Option<Element<'static, Message>> {
    attention_status(summary, StatusTooltip::Mark).map(|status| status.element)
}

/// A folded project header's state at its end: as [`attention_indicator`],
/// but with the unread count standing for work in progress beside it; see
/// [`AttentionSummary::folded_header_state`].
fn folded_project_indicator(summary: AttentionSummary) -> Option<Element<'static, SidebarAction>> {
    summary
        .folded_header_state()
        .map(|state| status_of(summary, state, StatusTooltip::Mark).element)
}

/// Which tooltip describes the status when the pointer rests on its mark.
pub(super) enum StatusTooltip {
    Row,
    Mark,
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
    tooltip: StatusTooltip,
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
    tooltip: StatusTooltip,
) -> RowStatus<Message> {
    if summary.unread == 0 {
        let mark = attention_mark(state, ROW_ICON_SIZE);
        return RowStatus {
            element: match tooltip {
                StatusTooltip::Row => crate::ui_controls::decorative(mark),
                StatusTooltip::Mark => crate::interaction::tooltip(mark, state.look().label),
            },
            width_bound: ROW_STATUS_WIDTH,
        };
    }
    let label = rail::count_label(summary.unread);
    let count_width = crate::ui_controls::count_badge_width_bound(&label);
    let count = crate::ui_controls::count_badge(label, crate::ui_controls::CountTone::Accent);
    let (indicator, width_bound) = if state == AttentionState::Unread {
        (count, count_width)
    } else {
        // The mark keeps the slot's own width, so it lines up with the bare
        // mark on the next row.
        let mark = widget::container(attention_mark(state, ROW_ICON_SIZE))
            .center_x(Length::Fixed(ROW_STATUS_WIDTH));
        (
            widget::row::with_children(vec![count, mark.into()])
                .spacing(ATTENTION_COUNT_GAP)
                .align_y(Alignment::Center)
                .into(),
            count_width + ATTENTION_COUNT_GAP + ROW_STATUS_WIDTH,
        )
    };
    RowStatus {
        element: match tooltip {
            // The row's own name says the count, in the summary's words, so
            // its digits are not read again after it.
            StatusTooltip::Row => crate::ui_controls::decorative(indicator),
            StatusTooltip::Mark => crate::interaction::tooltip(indicator, summary.description()),
        },
        width_bound,
    }
}

/// Between an unread count and the more urgent mark it sits beside.
pub(super) const ATTENTION_COUNT_GAP: f32 = space::XS;

/// A deletion under way takes the reserved slot: it is the one live thing
/// about the row, and outranks whatever the row was doing before.
fn deleting_indicator() -> Element<'static, SidebarAction> {
    crate::interaction::tooltip(
        crate::ui_controls::activity_spinner(f32::from(ROW_ICON_SIZE), design::muted_icon_color),
        "Deleting…",
    )
}

/// A failed deletion is a fact about the row until it is retried, so it is a
/// badge after the reserved slot and leaves live activity where it was. The
/// rail shows it as a warning badge instead; see [`rail_deletion_badges`].
fn deletion_failed_badge(reason: &str) -> Element<'static, SidebarAction> {
    status_icon(Icon::Warning, reason.to_owned(), BadgeTone::Warning)
}

/// A rail row's badges: a deletion under way or failed takes them over, as it
/// takes over the expanded row's status slot; otherwise its live attention.
pub(super) fn rail_deletion_badges(
    deletion: Option<&RowDeletion>,
    attention: AttentionSummary,
    scheduled: bool,
) -> rail::Badges {
    match deletion {
        Some(RowDeletion::Deleting) => rail::Badges::busy(),
        Some(RowDeletion::Failed { .. }) => rail::Badges::warning(),
        None => rail::Badges::attention(attention).scheduled(scheduled),
    }
}

/// A row's tooltip. The rail has no room for the expanded row's "Deleting…"
/// caption or its failure badge, so its tooltip says what they would.
fn rail_tooltip(
    tooltip: &str,
    deletion: Option<&RowDeletion>,
    compact: bool,
) -> crate::interaction::TipBody<'static> {
    let tip = crate::interaction::RichTip::new(tooltip.to_owned());
    match deletion.filter(|_| compact) {
        Some(RowDeletion::Deleting) => tip.note("Deleting…").into(),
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

/// The answers a row's failed deletion offers: run it again, or keep the row
/// and stop asking.
struct FailedDeletionAnswers {
    retry: Option<SidebarAction>,
    retry_id: Id,
    dismiss: Option<SidebarAction>,
    dismiss_id: Id,
}

/// Mounts a row with the trailing answers a failed deletion offers.
fn with_failed_deletion_answers(
    row: Element<'static, SidebarAction>,
    deletion: Option<&RowDeletion>,
    compact: bool,
    label: &str,
    answers: FailedDeletionAnswers,
) -> Element<'static, SidebarAction> {
    let Some(RowDeletion::Failed { can_keep, .. }) = deletion.filter(|_| !compact) else {
        return row;
    };
    let mut row = widget::row::with_capacity(3)
        .align_y(Alignment::Center)
        .push(row)
        .push(icon_action(
            Icon::Refresh,
            format!("Retry deleting {label}"),
            answers.retry,
            answers.retry_id,
        ));
    if *can_keep {
        row = row.push(icon_action(
            Icon::Close,
            format!("Keep {label} and dismiss the failed deletion"),
            answers.dismiss,
            answers.dismiss_id,
        ));
    }
    row.into()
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
        Some(RowDeletion::Failed { reason, .. }) => {
            Cow::Owned(format!("{name}, could not be deleted: {reason}"))
        }
    }
}

/// `attention` is the news the row draws; see [`SidebarState::shown_attention`].
pub(super) fn channel_view(
    project: &SidebarProject,
    channel: &SidebarChannel,
    listing: Listing,
    attention: AttentionSummary,
    modal_open: bool,
    compact: bool,
    selection_count: Option<usize>,
    query: &str,
    new_slot: bool,
) -> Element<'static, SidebarAction> {
    let grid = RowGrid::child(compact);
    let deletion = channel.deletion.as_ref();
    let deleting = deletion == Some(&RowDeletion::Deleting);
    let ink = channel_ink(channel, listing);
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
    let mut content = if compact {
        grid.rail(
            glyph,
            rail_deletion_badges(deletion, attention, channel.scheduled.is_some()),
        )
    } else {
        let label = search_label(
            &channel.title,
            query,
            CHILD_ROW_TEXT_SIZE,
            ink.text_class(),
            false,
        );
        let (indicator, width) = match deletion {
            Some(RowDeletion::Deleting) => (Some(deleting_indicator()), ROW_STATUS_WIDTH),
            // The mark and its badge show who is there, and the tooltip
            // lists them, so the row's end keeps to news.
            _ if has_members => RowStatus::split(
                attention_status(attention, StatusTooltip::Row)
                    .or_else(|| channel.scheduled.as_ref().map(|_| scheduled_status())),
            ),
            _ => RowStatus::split(channel_status(
                attention,
                channel.chats,
                channel.scheduled.as_deref(),
            )),
        };
        indicator_width = width;
        grid.content(glyph, Some(label), indicator)
    };
    if !compact {
        match deletion {
            Some(RowDeletion::Deleting) => content = content.push(design::caption("Deleting…")),
            Some(RowDeletion::Failed { reason, .. }) => {
                content = content.push(deletion_failed_badge(reason))
            }
            None => {}
        }
    }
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
        .on_press_maybe(gated(
            row_open(navigation::Current::Channel(project, channel)),
            inert,
        ));
    let action = row_quick_delete(
        crate::interaction::tooltip(
            action,
            rail_tooltip(
                &with_new_slot_hint(Cow::Borrowed(&channel.tooltip), new_slot),
                deletion,
                compact,
            ),
        ),
        &channel.delete_name,
        gated(
            SidebarAction::DeleteChannel {
                channel_id: channel.id,
            },
            inert,
        ),
        channel.delete_id.clone(),
        compact,
        channel.selected,
        indicator_width,
    );
    crate::reorder::channel_target(
        grid.mount(with_failed_deletion_answers(
            channel_context_controls(action, channel.id, inert, selection_count, new_slot),
            deletion,
            compact,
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
) -> Element<'static, SidebarAction> {
    let Some(place) = place else {
        return search_label(title, query, CHILD_ROW_TEXT_SIZE, ink.text_class(), false);
    };
    // The title shrinks to its text and is laid out before the filling
    // place, so it fades only if the row cannot hold even that.
    widget::row::with_children(vec![
        search_text(title, query, CHILD_ROW_TEXT_SIZE, ink.text_class(), false).into(),
        crate::ui_controls::fade_text(format!(" · {place}"))
            .size(CHILD_ROW_TEXT_SIZE)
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

/// One pane the Attention list names on its own row: its kind, its title and
/// the checkout it runs in, and its news in the indicator slot. Opening it
/// goes to that checkout, focuses the pane and reads it.
pub(super) fn card_view(
    project: &SidebarProject,
    card: &SidebarCard,
    nav: &NavigationListState,
    drawn_followed_card: Option<CardId>,
    modal_open: bool,
    compact: bool,
) -> Element<'static, SidebarAction> {
    let grid = RowGrid::child(compact);
    let listing = nav.card_listing(card);
    let ink = RowInk::Full.listed(listing);
    let checkout = card.checkout(project);
    let glyph = child_glyph(card.icon(), GlyphTone::Ink(ink), compact);
    let shown = nav.shown_attention(card.attention);
    let scheduled = nav.row_schedule(ScheduledRow::Card(card.id));
    let content = if compact {
        grid.rail(
            glyph,
            rail::Badges::attention(shown).scheduled(scheduled.is_some()),
        )
    } else {
        grid.content(
            glyph,
            Some(titled_label(&card.title, checkout, &nav.query, ink)),
            attention_status(shown, StatusTooltip::Row)
                .or_else(|| scheduled.map(|_| scheduled_status()))
                .map(|status| status.element),
        )
    };
    let place = checkout.map_or_else(String::new, |checkout| format!(" in {checkout}"));
    let news = card.attention.description();
    let news = if news.is_empty() {
        news
    } else {
        format!(", {news}")
    };
    let schedule = scheduled.map_or_else(String::new, |scheduled| {
        format!(", {}", scheduled_line(scheduled))
    });
    let name = format!(
        "Open pane {}{place}{news}{schedule}{}",
        card.title,
        listing.accessible_suffix()
    );
    let mut tip = checkout.map_or_else(
        || card.title.clone(),
        |checkout| format!("{} · {checkout}", card.title),
    );
    let news = card.attention.description();
    if !news.is_empty() {
        tip.push('\n');
        tip.push_str(&news);
    }
    if let Some(scheduled) = scheduled {
        tip.push('\n');
        tip.push_str(&scheduled_line(scheduled));
    }
    let new_slot = nav.opens_in_new_slot(SelectionRow::Card(card.id));
    let tip = with_new_slot_hint(Cow::Owned(tip), new_slot).into_owned();
    let control = grid
        .control(content, drawn_followed_card == Some(card.id))
        .id(card.open_id.clone())
        .name(name)
        .on_press_maybe(gated(
            row_open(navigation::Current::Card(project, card)),
            modal_open,
        ));
    RowInteraction::selectable(
        grid.mount(card_context_controls(
            crate::interaction::tooltip(control, tip),
            card.id,
            modal_open,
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

/// Whether keyboard focus is on one of the In progress rows drawn now.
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
    let rows = in_progress_rows(&model.projects, &state.nav, compact)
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

/// The Attention list's last section: channels and panes whose agents are
/// working and need nothing from the user yet. They are worth knowing about
/// but not acting on, so they sit below everything that is, under one header
/// the user can fold; folded, the header's spinner still says work goes on.
pub(super) fn in_progress_section(
    rows: &[InProgressRow<'_>],
    nav: &NavigationListState,
    drawn_followed_card: Option<CardId>,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let collapsed = nav.in_progress_collapsed;
    let count = rows.len();
    // A channel can have more than one agent at work, so the header counts
    // agents, as its accessible name does, rather than the rows below it.
    let agents: usize = rows.iter().map(|row| row.attention().working).sum();
    let name = format!(
        "{} In progress, {agents} agent{} working",
        if collapsed { "Expand" } else { "Collapse" },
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
        // The count follows the label, as the Worktrees header's does. Folded,
        // a spinner in the indicator slot says the hidden rows are still at
        // work.
        let label = widget::row::with_children(vec![
            design::body("In progress").into(),
            crate::ui_controls::count_badge(agents.to_string(), Default::default()),
            widget::Space::new().width(Length::Fill).into(),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .width(Length::Fill);
        let indicator = collapsed.then(|| {
            crate::ui_controls::activity_spinner(f32::from(ROW_ICON_SIZE), design::activity_color)
        });
        grid.content(
            Icon::AgentWorking.handle().icon().size(CHILD_ROW_ICON_SIZE),
            Some(label.into()),
            indicator,
        )
        .push(
            widget::container(glyph)
                .center_x(Length::Fixed(ROW_ICON_WIDTH))
                .center_y(Length::Fill),
        )
    };
    let header = grid
        .control(content, false)
        .id(in_progress_focus_id())
        .name(name.clone())
        .on_press_maybe(gated(SidebarAction::ToggleInProgress, modal_open));
    let mut column = widget::column::with_capacity(1 + if collapsed { 0 } else { count })
        .width(Length::Fill)
        .push(grid.mount(crate::interaction::tooltip(header, name)));
    if !collapsed {
        for row in rows {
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

/// An "In progress" row, drawn like the row it stands for: its kind, its
/// title and where it is, and its work in the indicator slot. The section
/// gathers rows from every project, so the place names the project, and for
/// a pane also its checkout: "Claude Code · cagents › fix-sidebar".
fn in_progress_row(
    row: InProgressRow<'_>,
    nav: &NavigationListState,
    drawn_followed_card: Option<CardId>,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    let grid = RowGrid::child(compact);
    let place = row.place();
    let (kind, title, icon, attention, selected, id, action) = match row.item {
        InProgressItem::Channel(channel) => (
            "channel",
            &channel.title,
            Icon::Channel,
            channel.attention,
            channel.selected,
            channel.open_id.clone(),
            row_open(navigation::Current::Channel(row.project, channel)),
        ),
        InProgressItem::Card(card) => (
            "pane",
            &card.title,
            card.icon(),
            card.attention,
            drawn_followed_card == Some(card.id),
            card.open_id.clone(),
            row_open(navigation::Current::Card(row.project, card)),
        ),
    };
    let glyph = child_glyph(icon, GlyphTone::Ink(RowInk::Full), compact);
    let content = if compact {
        grid.rail(glyph, rail::Badges::attention(attention))
    } else {
        grid.content(
            glyph,
            Some(titled_label(title, Some(&place), &nav.query, RowInk::Full)),
            attention_status(attention, StatusTooltip::Row).map(|status| status.element),
        )
    };
    let news = attention.description();
    let control = grid
        .control(content, selected)
        .id(id)
        .name(format!("Open {kind} {title} in {place}, {news}"))
        .on_press_maybe(gated(action, modal_open));
    let tip = format!("{title} · {place}\n{news}");
    let tip = with_new_slot_hint(Cow::Owned(tip), nav.opens_in_new_slot(row.row())).into_owned();
    let control = grid.mount(crate::interaction::tooltip(control, tip));
    let control = match row.item {
        InProgressItem::Channel(channel) => channel_context_controls(
            control,
            channel.id,
            modal_open,
            nav.rows.group_size(SelectionRow::Channel(channel.id)),
            nav.opens_in_new_slot(SelectionRow::Channel(channel.id)),
        ),
        InProgressItem::Card(card) => card_context_controls(
            control,
            card.id,
            modal_open,
            nav.opens_in_new_slot(SelectionRow::Card(card.id)),
        ),
    };
    RowInteraction::selectable(control, row.row(), nav, !modal_open)
}

/// Keep the row's primary button and its destructive quick action separate.
/// An expanded row shows the button on hover or focus, over the end of the
/// row on the row's own hovered fill, `selected` saying whether that is the
/// selected row's. The content keeps its whole width either way, so nothing
/// in the row moves when the pointer enters it. The rail has no room for the
/// action at all.
///
/// The fill reaches `covers` in from the row's content edge where that is
/// further than the button, so a status wider than its reserved slot, such
/// as a long unread count, is hidden whole rather than peeking out beside
/// the button.
fn row_quick_delete(
    content: Element<'static, SidebarAction>,
    label: &str,
    action: Option<SidebarAction>,
    id: Id,
    compact: bool,
    selected: bool,
    covers: f32,
) -> Element<'static, SidebarAction> {
    // A rail cell is one glyph wide: a hover-revealed delete would land on
    // the badges and next to the glyph a press means to open. The row's
    // context menu and the Delete key still reach it.
    if compact {
        return content;
    }
    let control = centered_icon_button(Icon::Delete, ICON_CONTROL_SIZE, WORKTREE_ROW_HEIGHT)
        .class(sidebar_button_style(false))
        .id(id)
        .name(label.to_owned())
        .on_press_maybe(action);
    let width = quick_delete_width(covers) + QUICK_DELETE_LEAD;
    let ground = widget::container(crate::interaction::tooltip(control, label.to_owned()))
        .align_right(width)
        .height(WORKTREE_ROW_HEIGHT)
        .align_y(Alignment::Center)
        .class(hovered_row_end(selected, width, QUICK_DELETE_LEAD));
    let controls = widget::container(ground).align_right(Length::Fill).into();
    RowInteraction::actions(content, controls, 0.0)
}

/// How far [`row_quick_delete`]'s fill fades in over the title before the
/// part of it that covers: as far as a title that runs out of room fades.
pub(super) const QUICK_DELETE_LEAD: f32 = crate::interaction::OVERFLOW_FADE;

/// How far in from a row's end [`row_quick_delete`]'s opaque fill reaches
/// over a status `covers` wide at the end of the row's content.
pub(super) fn quick_delete_width(covers: f32) -> f32 {
    ICON_CONTROL_SIZE.max(ROW_GUTTER + covers).ceil()
}

/// The opaque fill of a hovered row's trailing end: the row's hovered fill
/// laid over the sidebar's ground, rounded on the right as the row is. Its
/// first `lead` pixels of `width` fade in over the title beneath, so the
/// title gives way to the control rather than being cut at its edge.
fn hovered_row_end(selected: bool, width: f32, lead: f32) -> theme::Container<'static> {
    theme::Container::custom(move |theme| {
        let ground: cosmic::iced::Color = theme.cosmic().primary(false).base.into();
        let fill = opaque_row_fill(theme, ground, HOVERED_ROW_ALPHA, selected);
        let radius = theme.cosmic().corner_radii.radius_s;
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
/// on beneath it unseen. `pointer` is how much the pointer deepens it:
/// nothing, [`HOVERED_ROW_ALPHA`] or [`PRESSED_ROW_ALPHA`].
pub fn opaque_row_fill(
    theme: &cosmic::Theme,
    ground: cosmic::iced::Color,
    pointer: f32,
    selected: bool,
) -> cosmic::iced::Color {
    let ink: cosmic::iced::Color = theme.current_container().on.into();
    let alpha = pointer + if selected { SELECTED_ROW_ALPHA } else { 0.0 };
    design::mix(ground, ink, alpha)
}

/// The commands a channel row offers on right-click.
///
/// A channel is the only navigation row whose contents exist nowhere else, so
/// deleting one is destructive and the entry says so with an ellipsis: the
/// application answers it with a confirmation rather than a removal.
fn channel_context_controls(
    content: impl Into<Element<'static, SidebarAction>>,
    channel_id: ChannelId,
    modal_open: bool,
    selection_count: Option<usize>,
    new_slot: bool,
) -> Element<'static, SidebarAction> {
    use widget::menu::{Item, items};
    let Some(menu) = (!modal_open && selection_count.is_some()).then(|| {
        let mut entries = vec![Item::Button(
            match selection_count {
                Some(count) if count > 1 => format!(
                    "{}…",
                    SelectionRow::Channel(channel_id).deletion_label(count)
                ),
                _ => "Delete channel…".to_owned(),
            },
            Some(Icon::Delete.handle()),
            ChannelContextCommand(
                channel_id,
                selection_count.unwrap_or(1) > 1,
                ChannelMenuCommand::Delete,
            ),
        )];
        if selection_count == Some(1) {
            entries.insert(
                0,
                Item::Button(
                    "Rename channel…".into(),
                    Some(Icon::Rename.handle()),
                    ChannelContextCommand(channel_id, false, ChannelMenuCommand::Rename),
                ),
            );
            entries.insert(
                1,
                Item::Button(
                    "Mark as read".into(),
                    Some(Icon::Check.handle()),
                    ChannelContextCommand(channel_id, false, ChannelMenuCommand::MarkRead),
                ),
            );
        }
        if selection_count == Some(1) {
            entries.insert(2, Item::Divider);
            if new_slot {
                entries.insert(0, Item::Divider);
                entries.insert(
                    0,
                    Item::Button(
                        NEW_SLOT_LABEL.into(),
                        Some(Icon::Grid.handle()),
                        ChannelContextCommand(channel_id, false, ChannelMenuCommand::OpenInNewSlot),
                    ),
                );
            }
        }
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
    if new_slot {
        Cow::Owned(format!("{tooltip}\n{NEW_SLOT_HINT}"))
    } else {
        tooltip
    }
}

/// A pane row's menu, which holds only Open in new slot, marked with the
/// workspace's own icon, while the workspace shows; otherwise the row has
/// none, as before.
fn card_context_controls(
    content: impl Into<Element<'static, SidebarAction>>,
    card: CardId,
    modal_open: bool,
    new_slot: bool,
) -> Element<'static, SidebarAction> {
    if modal_open || !new_slot {
        return content.into();
    }
    let menu = widget::menu::items(
        &std::collections::HashMap::new(),
        vec![widget::menu::Item::Button(
            NEW_SLOT_LABEL,
            Some(Icon::Grid.handle()),
            CardContextCommand(card),
        )],
    );
    crate::interaction::context_menu(content, menu)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CardContextCommand(pub(super) CardId);

impl widget::menu::Action for CardContextCommand {
    type Message = SidebarAction;

    fn message(&self) -> SidebarAction {
        SidebarAction::OpenInNewSlot(SelectionRow::Card(self.0))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ChannelMenuCommand {
    OpenInNewSlot,
    Delete,
    Rename,
    MarkRead,
}

impl widget::menu::Action for ChannelContextCommand {
    type Message = SidebarAction;

    fn message(&self) -> SidebarAction {
        match self.2 {
            ChannelMenuCommand::Rename => return SidebarAction::RenameChannel(self.0),
            ChannelMenuCommand::MarkRead => return SidebarAction::MarkChannelRead(self.0),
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
    WorktreeRowState {
        attention,
        has_panes,
        scheduled,
        ..
    }: &WorktreeRowState,
) -> Cow<'static, str> {
    let mut name = if *has_panes {
        worktree.chrome.accessible_name.to_string()
    } else {
        worktree.chrome.paneless_accessible_name.to_string()
    };
    // Every agent in it, counted by what it is doing, as channel and pane
    // rows count theirs: three working are not one, and one waiting doesn't
    // hide the rest at work.
    let news = attention.description();
    if !news.is_empty() {
        name.push_str(", ");
        name.push_str(&news);
    }
    if let Some(scheduled) = scheduled {
        name.push_str(", ");
        name.push_str(&scheduled_line(scheduled));
    }
    Cow::Owned(name)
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
    github_ready: bool,
    menus: ProjectMenus<'_>,
    row_state: WorktreeRowState,
    compact: bool,
    selection_count: Option<usize>,
    query: &str,
    show_changes_icons: bool,
) -> Element<'static, SidebarAction> {
    let project_id = project.id;
    let WorktreeRowState {
        unread: agent_update,
        activity,
        ..
    } = row_state;
    let scheduled = row_state.scheduled.as_deref();
    let chrome = &worktree.chrome;
    // A merged pull request's worktree has served its purpose, so hovering
    // it offers to delete it.
    let quick_delete = !primary
        && worktree
            .pull_request()
            .is_some_and(|pr| pr.state == Some(WorktreePullRequestState::Merged));
    // A worktree's badges follow its status, so the delete covers them as
    // well as the end of its name.
    let grid = RowGrid::child(compact);
    let deletion = worktree.deletion.as_ref();
    let deleting = deletion == Some(&RowDeletion::Deleting);
    let ink = row_state.ink();
    // How much of the row's end its status takes, while nothing follows it.
    let mut status_width = 0.0;
    let mut content = if compact {
        // The rail is for live news only. Dirty changes and pending checks are
        // durable facts about the worktree, kept in its tooltip and accessible
        // name and in the expanded row; drawn here they made every worktree
        // look like it wanted attention.
        let mut attention = row_state.attention;
        attention.union(AttentionSummary::card(activity, agent_update, None));
        let glyph = if deleting {
            worktree_glyph_muted(rail::CHILD_GLYPH)
        } else {
            row_glyph(WorkspaceGlyph::Worktree(worktree), ink, rail::CHILD_GLYPH)
        };
        grid.rail(
            glyph,
            rail_deletion_badges(deletion, attention, scheduled.is_some()),
        )
    } else {
        let label = search_label(
            &chrome.label,
            query,
            CHILD_ROW_TEXT_SIZE,
            deletion_ink(ink, deletion).text_class(),
            false,
        );
        let (indicator, width) = match deletion {
            Some(RowDeletion::Deleting) => (Some(deleting_indicator()), ROW_STATUS_WIDTH),
            _ => RowStatus::split(worktree_status(&row_state)),
        };
        status_width = width;
        let glyph = if deleting {
            worktree_glyph_muted(CHILD_ROW_ICON_SIZE).into()
        } else {
            worktree_status_icon(worktree, false, ink)
        };
        grid.content(glyph, Some(label), indicator)
    };
    if !compact {
        match deletion {
            Some(RowDeletion::Deleting) => content = content.push(design::caption("Deleting…")),
            Some(RowDeletion::Failed { reason, .. }) => {
                content = content.push(deletion_failed_badge(reason))
            }
            None => {}
        }
    }
    // Durable attributes, after the live status: each is a fact about the
    // worktree rather than live activity, so none of them moves while an agent
    // starts or stops working. The rail has no room for any of them, and a
    // worktree on its way out has no use for them.
    // A badge after the status ends the row instead, and the delete covers
    // it as it always has.
    if !compact && !deleting {
        let indicators = worktree_indicators(worktree);
        if show_changes_icons && let Some(label) = indicators.dirty {
            content = content.push(status_icon(
                Icon::Changes,
                label.to_owned(),
                BadgeTone::Neutral,
            ));
            status_width = 0.0;
        }
        if let Some(pr) = indicators.pull_request.filter(|pr| pr.review_requested()) {
            content = content.push(crate::interaction::tooltip(
                design::caption(if pr.review_requested_again {
                    "Review again"
                } else {
                    "Review"
                }),
                if pr.review_requested_again {
                    "Your review was requested again"
                } else {
                    "Your review is requested"
                },
            ));
            status_width = 0.0;
        }
        if let Some(checks) = indicators
            .pull_request
            .and_then(SidebarPullRequest::active_checks)
            && matches!(
                checks,
                CheckStatus::Failing | CheckStatus::Pending | CheckStatus::Passing
            )
        {
            content = content.push(check_indicator(checks));
            status_width = 0.0;
        }
        if primary {
            content = content.push(status_icon(
                Icon::Home,
                "Primary worktree",
                BadgeTone::Neutral,
            ));
            status_width = 0.0;
        }
        if worktree.detached {
            content = content.push(status_icon(Icon::Info, "Detached HEAD", BadgeTone::Neutral));
            status_width = 0.0;
        }
        if worktree.locked {
            content = content.push(status_icon(
                Icon::Lock,
                "Locked worktree",
                BadgeTone::Neutral,
            ));
            status_width = 0.0;
        }
    }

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
        .id(chrome.open_id.clone())
        .name(with_deletion_name(
            worktree_accessible_name(worktree, &row_state),
            "worktree",
            &chrome.label,
            deletion,
        ))
        .on_press_maybe(gated(
            row_open(navigation::Current::Worktree(project, worktree)),
            inert,
        ));
    let action: Element<'static, SidebarAction> = action.into();
    let tooltip = match scheduled.filter(|_| !deleting) {
        Some(scheduled) => Cow::Owned(format!("{}\n{}", chrome.tooltip, scheduled_line(scheduled))),
        None => Cow::Borrowed(chrome.tooltip.as_ref()),
    };
    let action = crate::interaction::tooltip(action, rail_tooltip(&tooltip, deletion, compact));
    let action = if quick_delete {
        row_quick_delete(
            action,
            &chrome.delete_name,
            gated(
                SidebarAction::ProjectCommand {
                    project_id,
                    worktree_id: Some(worktree.id),
                    command: ProjectCommand::Delete,
                },
                inert,
            ),
            chrome.delete_id.clone(),
            compact,
            selected,
            status_width,
        )
    } else {
        action
    };
    grid.mount(with_failed_deletion_answers(
        context_controls(
            action,
            project_id,
            Some(worktree.id),
            inert,
            true,
            worktree.branch.is_some(),
            github_ready,
            menus,
            selection_count,
        ),
        deletion,
        compact,
        &chrome.label,
        FailedDeletionAnswers {
            retry: gated(
                SidebarAction::RetryWorktreeDeletion {
                    project_id,
                    worktree_id: worktree.id,
                },
                modal_open,
            ),
            retry_id: entity_id("worktree.retry-delete", worktree.id),
            dismiss: gated(
                SidebarAction::DismissWorktreeDeletion {
                    project_id,
                    worktree_id: worktree.id,
                },
                modal_open,
            ),
            dismiss_id: entity_id("worktree.dismiss-delete", worktree.id),
        },
    ))
}

fn project_icon<Message: 'static>(
    project: &SidebarProject,
    size: u16,
) -> Element<'static, Message> {
    match &project.avatar {
        Some(handle) => cosmic::iced::widget::image(handle.clone())
            .width(size)
            .height(size)
            .into(),
        None => folder_icon(size),
    }
}

/// A folder with no avatar of its own.
fn folder_icon<Message: 'static>(size: u16) -> Element<'static, Message> {
    widget::container(Icon::Folder.handle().icon().size(size))
        .class(theme::Container::custom(move |theme| {
            cosmic::iced::widget::container::Style {
                icon_color: Some(design::muted_icon_color(theme)),
                ..Default::default()
            }
        }))
        .into()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectCommand {
    CopyPath,
    CopyBranch,
    PullRequest,
    NewWorktreeFromBranch,
    MoveUp,
    MoveDown,
    ResetSidebarOrder,
    Reveal,
    NewTerminal,
    NewChannel,
    NewWorktree,
    RepositoryUrl,
    OpenEditor(String),
    Delete,
    Remove,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ContextCommand<'a> {
    Project(ProjectId, Option<WorktreeId>, &'a ProjectCommand, bool),
    Display(ProjectId, Option<crate::settings::SidebarWorktrees>),
    /// Shows the project's hidden checkouts: its own Hidden mode gives way
    /// to the default, and a Hidden default is shown in every project, since
    /// it overrides each project's own mode.
    ShowCheckouts(ProjectId, crate::settings::SidebarWorktrees),
}

impl widget::menu::Action for ContextCommand<'_> {
    type Message = SidebarAction;

    fn message(&self) -> SidebarAction {
        match self {
            Self::Project(_, _, _, true) => SidebarAction::DeleteSelectedRows,
            Self::Project(project, worktree, command, false) => SidebarAction::ProjectCommand {
                project_id: *project,
                worktree_id: *worktree,
                command: (*command).clone(),
            },
            Self::Display(project, mode) => SidebarAction::SetWorktreeDisplay {
                project_id: *project,
                mode: *mode,
            },
            Self::ShowCheckouts(_, global) if !global.shows_checkouts() => {
                SidebarAction::ToggleCheckouts
            }
            Self::ShowCheckouts(project, _) => SidebarAction::SetWorktreeDisplay {
                project_id: *project,
                mode: None,
            },
        }
    }
}

pub(super) fn project_channel_command_label(worktree: Option<WorktreeId>) -> &'static str {
    if worktree.is_some() {
        "New thread"
    } else {
        "New channel"
    }
}

fn project_menu_group(command: &ProjectCommand) -> u8 {
    match command {
        ProjectCommand::NewTerminal
        | ProjectCommand::NewChannel
        | ProjectCommand::NewWorktree
        | ProjectCommand::NewWorktreeFromBranch => 0,
        ProjectCommand::CopyPath | ProjectCommand::CopyBranch => 1,
        ProjectCommand::Reveal
        | ProjectCommand::OpenEditor(_)
        | ProjectCommand::RepositoryUrl
        | ProjectCommand::PullRequest => 2,
        ProjectCommand::MoveUp | ProjectCommand::MoveDown | ProjectCommand::ResetSidebarOrder => 3,
        ProjectCommand::Delete | ProjectCommand::Remove => 4,
    }
}

fn project_menu_icon(command: &ProjectCommand) -> Icon {
    match command {
        ProjectCommand::NewTerminal => Icon::Terminal,
        ProjectCommand::NewChannel => Icon::ChannelAdd,
        ProjectCommand::NewWorktree
        | ProjectCommand::NewWorktreeFromBranch
        | ProjectCommand::CopyBranch => Icon::Branch,
        ProjectCommand::CopyPath => Icon::CopyPath,
        ProjectCommand::Reveal | ProjectCommand::OpenEditor(_) => Icon::OpenFolder,
        ProjectCommand::RepositoryUrl => Icon::Browser,
        ProjectCommand::PullRequest => Icon::Changes,
        ProjectCommand::MoveUp => Icon::ChevronUp,
        ProjectCommand::MoveDown => Icon::ChevronDown,
        ProjectCommand::ResetSidebarOrder => Icon::History,
        ProjectCommand::Delete | ProjectCommand::Remove => Icon::Delete,
    }
}

/// What a window's project and checkout menus can offer beyond the row
/// itself: this computer's external editors, and the device the window
/// works on, if it isn't this computer.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ProjectMenus<'a> {
    pub(super) editors: &'a [SidebarEditor],
    pub(super) device: Option<&'a str>,
}

/// The commands a device window's menu offers for a project row
/// (`worktree_id` `None`) or a checkout row, alone or as one of several
/// selected rows. The app checks that its device routing runs every one.
pub fn device_menu_commands(
    project_id: ProjectId,
    worktree_id: Option<WorktreeId>,
    device: &str,
) -> Vec<ProjectCommand> {
    [None, Some(2)]
        .into_iter()
        .flat_map(|selection_count| {
            project_menu_commands(
                project_id,
                worktree_id,
                true,
                true,
                ProjectMenus {
                    editors: &[],
                    device: Some(device),
                },
                selection_count,
            )
        })
        .map(|(_, _, command)| command)
        .collect()
}

/// The commands a project or checkout row's menu lists, before grouping.
/// A device window lists only what runs on the device, and says where: its
/// files open in cagents' own browser, its GitHub commands use the device's
/// gh, and this computer's editors are left out rather than offered as dead
/// ends.
pub(super) fn project_menu_commands(
    project_id: ProjectId,
    worktree_id: Option<WorktreeId>,
    git: bool,
    github_ready: bool,
    menus: ProjectMenus<'_>,
    selection_count: Option<usize>,
) -> Vec<(String, Option<icon::Handle>, ProjectCommand)> {
    let local = menus.device.is_none();
    let mut commands = vec![
        (
            match menus.device {
                Some(device) => format!("Browse files on {device}"),
                None => "Show in file manager".to_owned(),
            },
            None,
            ProjectCommand::Reveal,
        ),
        ("New terminal".to_owned(), None, ProjectCommand::NewTerminal),
        (
            project_channel_command_label(worktree_id).to_owned(),
            None,
            ProjectCommand::NewChannel,
        ),
    ];
    if git {
        commands.push(("New worktree".to_owned(), None, ProjectCommand::NewWorktree));
    }
    commands.push(("Copy path".into(), None, ProjectCommand::CopyPath));
    if worktree_id.is_some() {
        if git {
            commands.push(("Copy branch".into(), None, ProjectCommand::CopyBranch));
            commands.push((
                "New worktree from this branch…".into(),
                None,
                ProjectCommand::NewWorktreeFromBranch,
            ));
            if github_ready {
                commands.push((
                    "Open or create pull request…".into(),
                    None,
                    ProjectCommand::PullRequest,
                ));
            }
        }
    } else {
        commands.push(("Move project up".into(), None, ProjectCommand::MoveUp));
        commands.push(("Move project down".into(), None, ProjectCommand::MoveDown));
        commands.push((
            "Reset sidebar order".into(),
            None,
            ProjectCommand::ResetSidebarOrder,
        ));
    }
    // Editors run on this computer, so a device window has none to offer.
    commands.extend(menus.editors.iter().filter(|_| local).map(|editor| {
        (
            editor.name.clone(),
            Some(editor_icon(editor)),
            ProjectCommand::OpenEditor(editor.id.clone()),
        )
    }));
    if github_ready {
        commands.push((
            "Open repository on GitHub".to_owned(),
            None,
            ProjectCommand::RepositoryUrl,
        ));
    }
    if selection_count != Some(1) {
        commands.clear();
    }
    if let Some(count) = selection_count {
        // Every row names its own kind, so one label covers both counts.
        let (row, command) = match worktree_id {
            Some(worktree_id) => (
                SelectionRow::Worktree(project_id, worktree_id),
                ProjectCommand::Delete,
            ),
            None => (SelectionRow::Project(project_id), ProjectCommand::Remove),
        };
        let label = if count > 1 {
            row.deletion_label(count)
        } else {
            format!("{} {}", row.deletion_verb(), row.noun(1))
        };
        commands.push((format!("{label}…"), None, command));
    }
    commands
}

pub(super) fn context_controls<'a>(
    content: impl Into<Element<'a, SidebarAction>>,
    project_id: ProjectId,
    worktree_id: Option<WorktreeId>,
    modal_open: bool,
    git: bool,
    has_branch: bool,
    github_ready: bool,
    menus: ProjectMenus<'_>,
    selection_count: Option<usize>,
) -> Element<'a, SidebarAction> {
    context_controls_with_display(
        content,
        project_id,
        worktree_id,
        modal_open,
        git,
        has_branch,
        github_ready,
        menus,
        selection_count,
        None,
    )
}

fn context_controls_with_display<'a>(
    content: impl Into<Element<'a, SidebarAction>>,
    project_id: ProjectId,
    worktree_id: Option<WorktreeId>,
    modal_open: bool,
    git: bool,
    has_branch: bool,
    github_ready: bool,
    menus: ProjectMenus<'_>,
    selection_count: Option<usize>,
    display: Option<(
        crate::settings::SidebarWorktrees,
        Option<crate::settings::SidebarWorktrees>,
    )>,
) -> Element<'a, SidebarAction> {
    use widget::menu::{Item, items};
    let editors = menus.editors.to_vec();
    let device = menus.device.map(str::to_owned);
    if modal_open || selection_count.is_none() {
        return content.into();
    }
    crate::interaction::context_menu_lazy(content, move || {
        let mut commands = project_menu_commands(
            project_id,
            worktree_id,
            git,
            github_ready,
            ProjectMenus {
                editors: &editors,
                device: device.as_deref(),
            },
            selection_count,
        );
        commands.sort_by_key(|(_, _, command)| project_menu_group(command));
        let mut previous_group = None;
        let mut entries = Vec::new();
        for (label, icon, command) in &commands {
            let group = project_menu_group(command);
            if previous_group.is_some_and(|previous| previous != group) {
                entries.push(Item::Divider);
            }
            previous_group = Some(group);
            let item = if !has_branch
                && matches!(
                    command,
                    ProjectCommand::CopyBranch
                        | ProjectCommand::NewWorktreeFromBranch
                        | ProjectCommand::PullRequest
                ) {
                Item::ButtonDisabled
            } else {
                Item::Button
            };
            entries.push(item(
                if !has_branch
                    && matches!(
                        command,
                        ProjectCommand::CopyBranch
                            | ProjectCommand::NewWorktreeFromBranch
                            | ProjectCommand::PullRequest
                    )
                {
                    format!("{label} (detached HEAD)")
                } else {
                    label.clone()
                },
                Some(
                    icon.clone()
                        .unwrap_or_else(|| project_menu_icon(command).handle()),
                ),
                ContextCommand::Project(
                    project_id,
                    worktree_id,
                    command,
                    selection_count.is_some_and(|count| count > 1)
                        && matches!(command, ProjectCommand::Delete | ProjectCommand::Remove),
                ),
            ));
            if let Some((global, override_mode)) = display.filter(|_| {
                selection_count == Some(1) && git && *command == ProjectCommand::NewWorktree
            }) {
                if !global.shows_checkouts() {
                    entries.push(Item::Button(
                        "Show checkouts in every project".into(),
                        Some(worktree_icon()),
                        ContextCommand::ShowCheckouts(project_id, global),
                    ));
                } else if override_mode.is_some_and(|mode| !mode.shows_checkouts()) {
                    entries.push(Item::Button(
                        "Show checkouts".into(),
                        Some(worktree_icon()),
                        ContextCommand::ShowCheckouts(project_id, global),
                    ));
                }
            }
        }
        if let Some((global, override_mode)) = display.filter(|_| selection_count == Some(1) && git)
        {
            // A hidden default hides every project's checkouts, whatever
            // mode the project has; that mode applies once they show, so
            // the choices lead with showing them.
            let mut choices = Vec::new();
            if !global.shows_checkouts() {
                choices.push(Item::Button(
                    "Show checkouts in every project".into(),
                    Some(worktree_icon()),
                    ContextCommand::ShowCheckouts(project_id, global),
                ));
                choices.push(Item::Divider);
            }
            choices.push(Item::CheckBox(
                if global.shows_checkouts() {
                    format!("Use default ({})", global.label())
                } else {
                    "Use default (Hidden in every project)".to_owned()
                },
                None,
                override_mode.is_none(),
                ContextCommand::Display(project_id, None),
            ));
            choices.extend(
                crate::settings::SidebarWorktrees::ALL
                    .into_iter()
                    .map(|mode| {
                        Item::CheckBox(
                            mode.label().into(),
                            None,
                            override_mode == Some(mode),
                            ContextCommand::Display(project_id, Some(mode)),
                        )
                    }),
            );
            entries.push(Item::Divider);
            entries.push(Item::Folder("Checkouts in sidebar".into(), choices));
        }
        items(&std::collections::HashMap::new(), entries)
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileContextCommand<'a> {
    Manage {
        key: &'a ActiveWorktreeKey,
        path: &'a RepoPath,
        command: FileCommand,
    },
    Editor {
        key: &'a ActiveWorktreeKey,
        path: &'a RepoPath,
        editor_id: &'a str,
    },
}

impl widget::menu::Action for FileContextCommand<'_> {
    type Message = SidebarAction;

    fn message(&self) -> SidebarAction {
        match self {
            Self::Manage { key, path, command } => SidebarAction::FileCommand {
                key: (*key).clone(),
                path: (*path).clone(),
                command: *command,
            },
            Self::Editor {
                key,
                path,
                editor_id,
            } => SidebarAction::OpenFileInEditor {
                key: (*key).clone(),
                path: (*path).clone(),
                editor_id: (*editor_id).to_owned(),
            },
        }
    }
}

/// What a file row's menu can offer beyond copying its path: the host's
/// willingness to mutate the working tree, this computer's external editors,
/// and the device the window works on, if it isn't this computer.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct FileMenus<'a> {
    pub(super) editors: &'a [SidebarEditor],
    pub(super) file_management: bool,
    pub(super) device: Option<&'a str>,
}

impl<'a> FileMenus<'a> {
    pub(super) fn of(model: &'a SidebarModel) -> Self {
        let device = model.device.as_deref();
        Self {
            // Editors run on this computer, so a device's files have none.
            editors: if device.is_some() {
                &[]
            } else {
                &model.external_editors
            },
            file_management: device.is_none()
                && model.file_management
                && matches!(model.data_state, SidebarDataState::Ready),
            device,
        }
    }
}

/// The file commands a row offers, in the order its menu draws them.
///
/// `file_management` is the host's willingness to mutate the working tree, so
/// it gates Rename and Duplicate and nothing else: copying a path is a
/// clipboard write, and a row that offers no command at all reads as dead
/// chrome. Directories are copyable for the same reason, and only the two
/// mutations have nothing to do on one. A device's file shows in its own
/// folder in cagents' device browser, since this computer's file manager
/// can't reach it.
pub(super) fn file_commands(
    directory: bool,
    menus: FileMenus<'_>,
) -> impl Iterator<Item = (String, Icon, FileCommand)> {
    let reveal = match menus.device {
        Some(device) => format!("Browse folder on {device}"),
        None => "Reveal in file manager".to_owned(),
    };
    [
        ("Rename…".to_owned(), Icon::Rename, FileCommand::Rename),
        (
            "Duplicate file…".to_owned(),
            Icon::Copy,
            FileCommand::CopyFile,
        ),
        (
            "Copy path".to_owned(),
            Icon::CopyPath,
            FileCommand::CopyPath,
        ),
        (
            "Copy relative path".to_owned(),
            Icon::CopyRelativePath,
            FileCommand::CopyRelativePath,
        ),
        (reveal, Icon::OpenFolder, FileCommand::RevealInFileManager),
    ]
    .into_iter()
    .filter(move |(_, _, command)| {
        !matches!(command, FileCommand::Rename | FileCommand::CopyFile)
            || (menus.file_management && !directory)
    })
}

/// The right-click menu for one file-tree row. Every row has one: see
/// [`file_commands`].
pub(super) fn file_context_controls<'a>(
    content: Element<'a, SidebarAction>,
    key: &ActiveWorktreeKey,
    row: &FileRow,
    menus: FileMenus<'a>,
    blocked: bool,
) -> Element<'a, SidebarAction> {
    if blocked {
        return content;
    }
    let path = &row.path;
    let editors = menus.editors;
    let mut entries = Vec::with_capacity(5 + editors.len());
    let mut previous_group = None;
    for (label, icon, command) in file_commands(row.directory, menus) {
        let group = match command {
            FileCommand::Rename | FileCommand::CopyFile => 0,
            FileCommand::CopyPath | FileCommand::CopyRelativePath => 1,
            FileCommand::RevealInFileManager => 2,
        };
        if previous_group.is_some_and(|previous| previous != group) {
            entries.push(widget::menu::Item::Divider);
        }
        previous_group = Some(group);
        entries.push(widget::menu::Item::Button(
            label,
            Some(icon.handle()),
            FileContextCommand::Manage { key, path, command },
        ));
    }
    if !row.directory {
        entries.extend(editors.iter().map(|editor| {
            widget::menu::Item::Button(
                editor.name.clone(),
                Some(editor_icon(editor)),
                FileContextCommand::Editor {
                    key,
                    path,
                    editor_id: &editor.id,
                },
            )
        }));
    }
    crate::interaction::context_menu(
        content,
        widget::menu::items(&std::collections::HashMap::new(), entries),
    )
}

fn editor_icon(editor: &SidebarEditor) -> icon::Handle {
    if Path::new(&editor.icon).is_absolute() {
        icon::from_path(PathBuf::from(&editor.icon))
    } else {
        icon::from_name(editor.icon.as_str()).handle()
    }
}

/// The plain worktree glyph, muted: a worktree being created or deleted.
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
            pr.state_words()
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

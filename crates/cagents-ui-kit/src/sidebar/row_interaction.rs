use super::{
    ActiveWorktreeKey, ChangeArea, ChangeGesture, MEMBER_ACTION_WIDTH, PROJECT_HEADER_HEIGHT,
    ProjectId, RepoPath, SidebarAction, SidebarFilter,
};
use crate::interaction::{PinnedHeaders, RowMark, over_tooltip_control};
use cosmic::iced::advanced::Renderer as _;
#[cfg(target_os = "linux")]
use cosmic::iced::event::{PlatformSpecific, wayland};
use cosmic::iced::{
    Color, Event, Length, Point, Rectangle, Size, Vector,
    advanced::{
        Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
        widget::{Id, Operation, Tree, operation, tree},
    },
    keyboard, mouse, window,
};
use cosmic::{Element, Renderer, Theme};
use std::{borrow::Cow, cell::Cell, rc::Rc};

/// Broadcasts that leave focus alone: redraw, the runtime's resize
/// request, pointer motion and wheel scrolling.
///
/// A row scrolled out of the list's view can let these pass it by. It
/// can't be under the pointer, and either isn't drawn or, as a member
/// passing under its group's pinned header, is drawn hidden by it.
/// Whatever its widgets would note from these, such as their hover
/// status, they note from the redraw that precedes their next visible
/// draw. Keys, modifier changes, presses and releases still reach every
/// row, since a focused or pressed row may be scrolled away.
fn routine(event: &Event) -> bool {
    match event {
        Event::Window(window::Event::RedrawRequested(_))
        | Event::Mouse(mouse::Event::CursorMoved { .. } | mouse::Event::WheelScrolled { .. }) => {
            true
        }
        #[cfg(target_os = "linux")]
        Event::PlatformSpecific(PlatformSpecific::Wayland(
            wayland::Event::RequestResize | wayland::Event::Frame(..),
        )) => true,
        _ => false,
    }
}

#[cfg(test)]
thread_local! {
    /// How many times a row walked its controls to find its focus.
    pub(super) static FOCUS_WALKS: Cell<usize> = const { Cell::new(0) };
}

/// A key's press or release that doesn't move focus, which only a row
/// with focus, the pointer, a menu or a drag can act on. Keys that move
/// focus still reach every row: the tooltip of the control they move it
/// to watches for them while it has none, to open for a key's focus.
fn is_inert_key(event: &Event) -> bool {
    matches!(
        event,
        Event::Keyboard(
            keyboard::Event::KeyPressed { .. } | keyboard::Event::KeyReleased { .. }
        ) if !crate::interaction::moves_focus(event)
    )
}

/// One coordinate shared by the list and its groups, refreshed on each widget
/// callback, including operations/accessibility before the next draw.
#[derive(Clone, Default)]
pub(super) struct StickyViewport(Rc<Cell<f32>>, Rc<Cell<Option<f32>>>);

impl StickyViewport {
    fn content_top(&self, layout: Layout<'_>) -> f32 {
        self.1.get().unwrap_or(layout.bounds().y) + layout.virtual_offset().y
    }
}

/// Where the pointer and the keyboard are on a row, for what its actions are
/// drawn on, which has to look as the row does beside it. Refreshed before each
/// draw of them.
#[derive(Clone, Default)]
pub(super) struct RowLook(Rc<Cell<(bool, bool)>>);

impl RowLook {
    /// The fill of a row in [`super::sidebar_button_style`] over `ground`, made
    /// opaque.
    pub(super) fn fill(&self, theme: &Theme, ground: Color, selected: bool) -> Color {
        let (pointed, focused) = self.0.get();
        if focused && !selected && !crate::interaction::pointer_pressed_last() {
            let fill = crate::design::focus_fill(theme);
            return crate::design::mix(ground, fill, fill.a);
        }
        let pointer = if pointed {
            crate::design::Pointer::Over
        } else {
            crate::design::Pointer::Away
        };
        super::opaque_row_fill(theme, ground, pointer, selected)
    }
}

/// What a row picked with Ctrl or Shift has under it.
pub(super) fn picked_fill(theme: &Theme) -> Color {
    Color::from(theme.current_container().on).scale_alpha(0.08)
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum HeaderPass {
    Draw,
    /// The layer a pinned header draws in.
    Clip,
}

#[cfg(test)]
std::thread_local! {
    static HEADER_GEOMETRY: std::cell::RefCell<Option<(HeaderPass, Vec<Rectangle>)>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn capture_headers(pass: HeaderPass, collect: impl FnOnce()) -> Vec<Rectangle> {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            HEADER_GEOMETRY.with(|headers| {
                headers.replace(None);
            });
        }
    }
    HEADER_GEOMETRY.with(|headers| {
        assert!(headers.replace(Some((pass, Vec::new()))).is_none());
    });
    let _reset = Reset;
    collect();
    HEADER_GEOMETRY.with(|headers| headers.take().unwrap().1)
}

#[cfg(test)]
fn record_header(pass: HeaderPass, layout: Layout<'_>) {
    record_rectangle(pass, layout.bounds(), layout);
}

/// Records `rectangle`, in `layout`'s space, as the header's report is.
#[cfg(test)]
fn record_rectangle(pass: HeaderPass, rectangle: Rectangle, layout: Layout<'_>) {
    HEADER_GEOMETRY.with(|headers| {
        if let Some((current, headers)) = headers.borrow_mut().as_mut()
            && *current == pass
        {
            headers.push(rectangle - layout.virtual_offset());
        }
    });
}

pub(super) use crate::sticky_tree::RevealInset;

fn sticky_header_bounds(group: Rectangle, height: f32, top: f32) -> Rectangle {
    Rectangle {
        y: top
            .max(group.y)
            .min(group.y + (group.height - height).max(0.0)),
        height,
        ..group
    }
}

enum Kind {
    WorktreeDisclosure {
        project: ProjectId,
        enabled: bool,
    },
    Selectable {
        row: super::SelectionRow,
        /// This row is in the explicit multi-selection.
        selected: bool,
        /// Some row is, so Escape has a selection to clear.
        any_selected: bool,
        enabled: bool,
        /// A middle-click opens the row in a new slot of the workspace,
        /// which shows.
        new_slot: bool,
    },
    FilteredScroll {
        filter: SidebarFilter,
        viewport: StickyViewport,
    },
    Search {
        enabled: bool,
    },
    /// Rows the pointer puts in another order: a project's channels and
    /// worktrees, each dragged by its row, or, with no `project`, the
    /// projects, each dragged by its grip alone.
    Reorder {
        /// One per row, in order. A row with none, an unavailable
        /// project, is neither dragged nor dropped before.
        ids: Vec<Option<super::SelectionRow>>,
        disabled: Vec<super::SelectionRow>,
        project: Option<ProjectId>,
        /// The project that follows the last of `ids` where a filter hides
        /// it, so that the end of this list isn't the end of them all.
        beyond: Option<ProjectId>,
        enabled: bool,
        viewport: StickyViewport,
    },
    Group {
        viewport: StickyViewport,
    },
    /// `reserve` is the width the overlay controls cover at the row's
    /// trailing edge. It is subtracted from the base row only while those
    /// controls are on screen, which is the whole point of drawing them
    /// over the row instead of beside it.
    Actions {
        reserve: f32,
        look: RowLook,
    },
    /// One control of a list whose rows keep the keyboard as others come and
    /// go.
    Listed {
        mark: RowMark,
        keys: Option<Box<RowKeys>>,
    },
}

/// What keys do on a control. A key with nothing to do is left alone.
#[derive(Default)]
pub(super) struct RowKeys {
    pub(super) space: Option<SidebarAction>,
    pub(super) delete: Option<SidebarAction>,
    pub(super) escape: Option<SidebarAction>,
    /// Ctrl+Z.
    pub(super) undo: Option<SidebarAction>,
    pub(super) select: Option<RowSelect>,
    /// Says so to a screen reader, where the control doesn't already.
    pub(super) described: Option<Cow<'static, str>>,
}

/// The file a row picks with the pointer or the keyboard.
pub(super) struct RowSelect {
    pub(super) key: ActiveWorktreeKey,
    pub(super) area: ChangeArea,
    pub(super) path: RepoPath,
    /// Whether it can be picked; a plain click lets go of the others anyway.
    pub(super) offered: bool,
    pub(super) picked: bool,
    /// The file drawn as open. A press on another pane's list gives that pane
    /// the focus first, and by the time the click is answered none may be.
    pub(super) open: Option<RepoPath>,
}

impl RowSelect {
    fn action(&self, gesture: ChangeGesture) -> SidebarAction {
        SidebarAction::SelectChanges {
            key: self.key.clone(),
            area: self.area,
            path: self.path.clone(),
            gesture,
            open: self.open.clone().filter(|_| gesture == ChangeGesture::Join),
        }
    }

    /// What a press on the row with `modifiers` held does to what is picked,
    /// and whether it does that instead of opening the file.
    fn pressed(&self, modifiers: keyboard::Modifiers) -> (ChangeGesture, bool) {
        let additive = modifiers.control() || modifiers.logo();
        if self.offered && modifiers.shift() {
            (ChangeGesture::Range { extend: additive }, true)
        } else if self.offered && additive {
            (ChangeGesture::Join, true)
        } else {
            (ChangeGesture::Anchor, false)
        }
    }
}

impl RowKeys {
    /// What a key press asks for. A held key acts once: the keyboard goes to
    /// the next file as one leaves the list, so a repeat would run on through
    /// them. Only picking a range goes on.
    fn pressed(
        &self,
        key: &keyboard::Key,
        physical_key: keyboard::key::Physical,
        modifiers: keyboard::Modifiers,
        repeat: bool,
    ) -> Option<SidebarAction> {
        use keyboard::key::Named;
        let select = self.select.as_ref().filter(|select| select.offered);
        if let keyboard::Key::Named(key @ (Named::ArrowUp | Named::ArrowDown)) = key {
            return select
                .filter(|_| modifiers == keyboard::Modifiers::SHIFT)
                .map(|select| {
                    select.action(ChangeGesture::Step {
                        down: *key == Named::ArrowDown,
                    })
                });
        }
        if repeat {
            return None;
        }
        let space = is_space(key, physical_key);
        if modifiers.is_empty() {
            return match key {
                _ if space => self.space.clone(),
                keyboard::Key::Named(Named::Delete | Named::Backspace) => self.delete.clone(),
                keyboard::Key::Named(Named::Escape) => self.escape.clone(),
                _ => None,
            };
        }
        if modifiers == keyboard::Modifiers::SHIFT && space {
            return select.map(|select| select.action(ChangeGesture::Toggle));
        }
        if modifiers == keyboard::Modifiers::COMMAND {
            return match crate::interaction::latin_key(key, physical_key) {
                Some('a') => select.map(|select| select.action(ChangeGesture::Group)),
                Some('z') => self.undo.clone(),
                _ => None,
            };
        }
        None
    }
}

/// Whether a key is Space, which with Shift held may be named by its place
/// alone.
fn is_space(key: &keyboard::Key, physical_key: keyboard::key::Physical) -> bool {
    matches!(key, keyboard::Key::Character(key) if key.as_str() == " ")
        || physical_key == keyboard::key::Physical::Code(keyboard::key::Code::Space)
}

/// How near a drag must come to the list's top or bottom to scroll it.
const DRAG_EDGE: f32 = 32.0;

/// Which of the list's edges a drag may scroll toward: those whose zone
/// it has been outside of since it began.
#[derive(Clone, Copy, Default)]
struct EdgesArmed {
    top: bool,
    bottom: bool,
}

impl EdgesArmed {
    fn saw(self, point: Point, viewport: &Rectangle) -> Self {
        Self {
            top: self.top || point.y >= viewport.y + DRAG_EDGE,
            bottom: self.bottom || point.y <= viewport.y + viewport.height - DRAG_EDGE,
        }
    }
}

#[derive(Default)]
struct State {
    modifiers: keyboard::Modifiers,
    /// Where the row's own target sits, relative to the row, so that it
    /// follows the row when a pinned header or the list moves it.
    selection_area: Option<Rectangle>,
    /// The row a press went down on, and where in the window. A drag is
    /// measured from there: opening the row can shorten the list, which
    /// then scrolls beneath a hand that stays still.
    origin: Option<(super::SelectionRow, Point)>,
    dragging: bool,
    edges_armed: EdgesArmed,
    drop: Option<(Option<super::SelectionRow>, f32)>,
    hovered: bool,
    focused: bool,
    /// Whether any control in the row has focus, such as its delete
    /// button, not only the row's own target.
    focus_within: bool,
    /// Whether the row's own target has it, in a row with actions over it.
    base_focused: bool,
    /// Whether these and `selection_area` are current: they are found again
    /// after each event that may move focus and each operation that moves it
    /// or finds it moved, and lapse when the row is rebuilt or laid out again.
    focus_known: bool,
    /// Whether the last layout narrowed the base row for its actions.
    revealed: bool,
    /// Whether the hidden overlay action strip (`index == 1` of
    /// `Kind::Actions`) has already processed a `Cursor::Unavailable` event
    /// since it was last shown, so routine redraws and pointer moves can skip
    /// it while it stays hidden and overlay-free.
    actions_settled: bool,
    /// Local layout cache for `Kind::Actions { reserve > 0.0 }` so hover/focus
    /// reveal can re-lay out only the base row without invalidating the entire
    /// sidebar subtree when the outer row size is unchanged.
    actions_layout: Option<Box<ActionsLayout>>,
    /// Whether something in the row, such as a menu, was open the last
    /// time the window collected overlays.
    overlaid: Cell<bool>,
    header_node: Option<layout::Node>,
    scroll: Option<Box<FilterScrollState>>,
}

struct ActionsLayout {
    limits: layout::Limits,
    base_node: Option<layout::Node>,
}

impl State {
    /// Where the row's own target is drawn in `layout`.
    fn selection_bounds(&self, layout: Layout<'_>) -> Option<Rectangle> {
        self.selection_area
            .map(|area| area + (layout.position() - Point::ORIGIN))
    }
}

struct FilterScrollState {
    active: SidebarFilter,
    saved: [Option<tree::State>; 2],
}

impl FilterScrollState {
    fn index(filter: SidebarFilter) -> usize {
        match filter {
            SidebarFilter::All => 0,
            SidebarFilter::Attention => 1,
        }
    }
}

pub(super) struct RowInteraction<'a> {
    children: Vec<Element<'a, SidebarAction>>,
    kind: Kind,
    /// What a rebuilt list finds the row's widgets by, wherever it moved.
    id: Option<Id>,
}

#[derive(Default)]
struct FocusWithin(bool, Option<Id>, Option<Rectangle>, bool, bool);

impl Operation for FocusWithin {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn focusable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        self.3 |= state.is_focused();
        self.4 = state.is_focused();
        if self.1.as_ref().is_none_or(|target| Some(target) == id) {
            self.0 |= state.is_focused();
            self.2 = Some(bounds);
        }
    }
}

/// What an operation left of the focus in a row's controls.
#[derive(Default)]
struct FocusNoted {
    /// Whether the operation gave a control focus or took it.
    moved: bool,
    /// Whether a control has focus after it.
    held: bool,
}

/// Passes an operation on to a row's controls, noting what it leaves of
/// their focus.
struct NotingFocus<'a> {
    operation: &'a mut dyn Operation,
    noted: &'a mut FocusNoted,
}

impl Operation for NotingFocus<'_> {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        let noted = &mut *self.noted;
        self.operation.traverse(&mut |operation| {
            operate(&mut NotingFocus {
                operation,
                noted: &mut *noted,
            });
        });
    }
    fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
        self.operation.container(id, bounds);
    }
    fn scrollable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        content_bounds: Rectangle,
        translation: Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        self.operation
            .scrollable(id, bounds, content_bounds, translation, state);
    }
    fn focusable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        let before = state.is_focused();
        self.operation.focusable(id, bounds, state);
        let held = state.is_focused();
        self.noted.moved |= held != before;
        self.noted.held |= held;
    }
    fn text_input(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        state: &mut dyn operation::TextInput,
    ) {
        self.operation.text_input(id, bounds, state);
    }
    fn text(&mut self, id: Option<&Id>, bounds: Rectangle, text: &str) {
        self.operation.text(id, bounds, text);
    }
    fn custom(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
        self.operation.custom(id, bounds, state);
    }
}

impl<'a> RowInteraction<'a> {
    pub(super) fn selectable(
        content: Element<'a, SidebarAction>,
        row: super::SelectionRow,
        nav: &super::NavigationListState,
        enabled: bool,
    ) -> Element<'a, SidebarAction> {
        Element::new(Self::selectable_row(content, row, nav, enabled))
    }

    /// A channel's row, whether among its project's or in Working. `content`
    /// is a [`retained_subtree`] of the same props in both, so a channel that
    /// goes from one to the other keeps its widgets' state, such as keyboard
    /// focus.
    ///
    /// [`retained_subtree`]: crate::retained_subtree
    pub(super) fn channel(
        content: Element<'a, SidebarAction>,
        channel: &super::SidebarChannel,
        nav: &super::NavigationListState,
        enabled: bool,
    ) -> Element<'a, SidebarAction> {
        let row = super::SelectionRow::Channel(channel.id);
        Element::new(Self {
            id: Some(channel.row_id.clone()),
            ..Self::selectable_row(content, row, nav, enabled)
        })
    }

    fn selectable_row(
        content: Element<'a, SidebarAction>,
        row: super::SelectionRow,
        nav: &super::NavigationListState,
        enabled: bool,
    ) -> Self {
        Self {
            children: vec![content],
            kind: Kind::Selectable {
                row,
                selected: nav.rows.contains(row),
                any_selected: !nav.rows.is_empty(),
                enabled,
                new_slot: nav.opens_in_new_slot(row),
            },
            id: None,
        }
    }

    pub(super) fn worktree_disclosure(
        content: Element<'a, SidebarAction>,
        project: ProjectId,
        enabled: bool,
    ) -> Element<'a, SidebarAction> {
        Element::new(Self {
            children: vec![content],
            kind: Kind::WorktreeDisclosure { project, enabled },
            id: None,
        })
    }

    pub(super) fn filtered_scroll(
        content: Element<'a, SidebarAction>,
        filter: SidebarFilter,
        viewport: StickyViewport,
    ) -> Element<'a, SidebarAction> {
        Element::new(Self {
            children: vec![content],
            kind: Kind::FilteredScroll { filter, viewport },
            id: None,
        })
    }

    pub(super) fn search(
        content: Element<'a, SidebarAction>,
        enabled: bool,
    ) -> Element<'a, SidebarAction> {
        Element::new(Self {
            children: vec![content],
            kind: Kind::Search { enabled },
            id: None,
        })
    }

    pub(super) fn projects(
        content: Element<'a, SidebarAction>,
        ids: Vec<Option<ProjectId>>,
        beyond: Option<ProjectId>,
        enabled: bool,
        viewport: StickyViewport,
    ) -> Element<'a, SidebarAction> {
        Element::new(Self {
            children: vec![content],
            kind: Kind::Reorder {
                ids: ids
                    .into_iter()
                    .map(|id| id.map(super::SelectionRow::Project))
                    .collect(),
                disabled: Vec::new(),
                project: None,
                beyond,
                enabled,
                viewport,
            },
            id: None,
        })
    }

    pub(super) fn members(
        content: Element<'a, SidebarAction>,
        project: ProjectId,
        ids: Vec<super::SelectionRow>,
        disabled: Vec<super::SelectionRow>,
        enabled: bool,
    ) -> Element<'a, SidebarAction> {
        Element::new(Self {
            children: vec![content],
            kind: Kind::Reorder {
                ids: ids.into_iter().map(Some).collect(),
                disabled,
                project: Some(project),
                beyond: None,
                enabled,
                viewport: StickyViewport::default(),
            },
            id: None,
        })
    }

    pub(super) fn group(
        header: Element<'a, SidebarAction>,
        members: Element<'a, SidebarAction>,
        viewport: StickyViewport,
    ) -> Element<'a, SidebarAction> {
        Element::new(Self {
            children: vec![header, members],
            kind: Kind::Group { viewport },
            id: None,
        })
    }

    /// `reserve` is how much of the row's trailing edge `actions` covers
    /// once it is visible; pass `0.0` when the strip paints its own
    /// background and the base row may run underneath it.
    pub(super) fn actions(
        base: Element<'a, SidebarAction>,
        actions: Element<'a, SidebarAction>,
        reserve: f32,
    ) -> Element<'a, SidebarAction> {
        Element::new(Self {
            children: vec![base, actions],
            kind: Kind::Actions {
                reserve,
                look: RowLook::default(),
            },
            id: None,
        })
    }

    /// [`Self::actions`] that cover the row's end with a ground of their own,
    /// drawn as `look` says the row is.
    pub(super) fn actions_on_ground(
        base: Element<'a, SidebarAction>,
        actions: Element<'a, SidebarAction>,
        look: RowLook,
    ) -> Element<'a, SidebarAction> {
        Element::new(Self {
            children: vec![base, actions],
            kind: Kind::Actions { reserve: 0.0, look },
            id: None,
        })
    }

    /// `control`, whose only focusable is the one `mark` names, answers
    /// `keys` while it has the keyboard.
    pub(super) fn listed(
        control: Element<'a, SidebarAction>,
        mark: RowMark,
        keys: Option<RowKeys>,
    ) -> Element<'a, SidebarAction> {
        Element::new(Self {
            children: vec![control],
            kind: Kind::Listed {
                mark,
                keys: keys.map(Box::new),
            },
            id: None,
        })
    }

    fn capture_viewport_origin(&self, layout: Layout<'_>) {
        if let Kind::FilteredScroll { viewport, .. } = &self.kind {
            // The scrollable is this wrapper's direct child. Its viewport
            // origin is distinct from the padded project content origin.
            viewport.1.set(Some(layout.child(0).bounds().y));
        }
    }

    /// Whether the row is one of several picked on purpose.
    fn selected(&self) -> bool {
        match &self.kind {
            Kind::Selectable { selected, .. } => *selected,
            Kind::Listed {
                keys: Some(keys), ..
            } => keys.select.as_ref().is_some_and(|select| select.picked),
            _ => false,
        }
    }

    /// Whether `focus` finds this row's focus, rather than leaving it to
    /// the members of a container.
    fn tracks_focus(&self) -> bool {
        matches!(
            self.kind,
            Kind::Selectable { .. }
                | Kind::WorktreeDisclosure { .. }
                | Kind::Actions { .. }
                | Kind::Listed { .. }
                | Kind::Search { .. }
        )
    }

    fn focus(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer) {
        let mut focus = FocusWithin::default();
        #[cfg(test)]
        if self.tracks_focus() {
            FOCUS_WALKS.with(|walks| walks.set(walks.get() + 1));
        }
        match self.kind {
            Kind::Selectable { row, .. } => focus.1 = Some(super::selection_row_focus_id(row)),
            Kind::WorktreeDisclosure { project, .. } => {
                focus.1 = Some(super::worktree_group_focus_id(project))
            }
            Kind::Actions { .. } | Kind::Listed { .. } => {}
            Kind::Search { .. } => focus.1 = Some(super::search_focus_id()),
            _ => return,
        }
        let mut base_focused = false;
        for (index, ((child, tree), layout)) in self
            .children
            .iter_mut()
            .zip(&mut tree.children)
            .zip(child_layouts(
                &self.kind,
                tree.state.downcast_ref::<State>(),
                layout,
            ))
            .enumerate()
        {
            child
                .as_widget_mut()
                .operate(tree, layout, renderer, &mut focus);
            if index == 0 {
                // A button comes after what is in it, so the row's own is the
                // last.
                base_focused = focus.4;
            }
        }
        let state = tree.state.downcast_mut::<State>();
        state.focused = focus.0;
        state.base_focused = base_focused;
        state.selection_area = focus
            .2
            .map(|bounds| bounds - (layout.position() - Point::ORIGIN));
        state.focus_within = focus.3;
        state.focus_known = true;
    }

    /// Re-lays out just the base row of a `Kind::Actions { reserve > 0.0 }`
    /// when its hover/focus reveal changes. If the outer row dimensions are
    /// unchanged (the normal case for single-line sidebar rows), caches the
    /// updated base layout node locally and requests a redraw without
    /// invalidating the surrounding layout or retained subtree.
    fn sync_actions_layout(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        shell: &mut Shell<'_, SidebarAction>,
    ) {
        let Kind::Actions { reserve, .. } = self.kind else {
            return;
        };
        if reserve <= 0.0 {
            return;
        }
        let (want, limits) = {
            let state = tree.state.downcast_ref::<State>();
            let want = state.hovered || state.focused;
            if want == state.revealed {
                return;
            }
            (want, state.actions_layout.as_ref().map(|a| a.limits))
        };
        let Some(limits) = limits else {
            shell.invalidate_layout();
            return;
        };
        let next_reserve = if want { reserve } else { 0.0 };
        let base = self.children[0].as_widget_mut().layout(
            &mut tree.children[0],
            renderer,
            &limits.shrink(Size::new(next_reserve, 0.0)),
        );
        let size = layout.bounds().size();
        if (base.size().width + next_reserve - size.width).abs() <= 0.5
            && (base.size().height - size.height).abs() <= 0.5
        {
            let state = tree.state.downcast_mut::<State>();
            state.revealed = want;
            state.focus_known = false;
            if let Some(actions_layout) = state.actions_layout.as_mut() {
                actions_layout.base_node = Some(base);
            }
            shell.request_redraw();
        } else {
            shell.invalidate_layout();
        }
    }

    /// The channel or worktree a press at `point` would drag.
    fn member_at(&self, layout: Layout<'_>, point: Point) -> Option<super::SelectionRow> {
        let Kind::Reorder {
            ids,
            enabled: true,
            project: Some(_),
            disabled,
            ..
        } = &self.kind
        else {
            return None;
        };
        ids.iter()
            .zip(layout.children().next()?.children())
            .filter_map(|(id, row)| Some((id.as_ref()?, row)))
            .find_map(|(id, row)| {
                let bounds = row.bounds();
                // Leave the controls at its end to their own presses.
                let handle = Rectangle {
                    width: (bounds.width - MEMBER_ACTION_WIDTH).max(0.0),
                    ..bounds
                };
                (handle.contains(point) && !disabled.contains(id)).then_some(*id)
            })
    }

    fn drop_at(&self, layout: Layout<'_>, point: Point) -> (Option<super::SelectionRow>, f32) {
        let Kind::Reorder {
            ids,
            viewport,
            project,
            ..
        } = &self.kind
        else {
            unreachable!();
        };
        for (id, row) in ids
            .iter()
            .zip(layout.children().next().unwrap().children())
            .filter_map(|(id, row)| Some((id.as_ref()?, row)))
        {
            let header = if project.is_some() {
                row.bounds()
            } else {
                sticky_header_bounds(row.bounds(), PROJECT_HEADER_HEIGHT, viewport.0.get())
            };
            if point.y < header.y + header.height / 2.0 {
                return (Some(*id), header.y);
            }
        }
        (None, layout.bounds().y + layout.bounds().height)
    }
}

/// The project a row of the project list is, if it is one.
fn listed_project(row: Option<super::SelectionRow>) -> Option<ProjectId> {
    match row? {
        super::SelectionRow::Project(project) => Some(project),
        _ => None,
    }
}

/// Retain the header's layout node rather than cloning a layout subtree on
/// every frame. All widget entrypoints receive this same translated layout;
/// the actual header widget, tree, focus and menu state exist only once.
fn child_layouts<'a>(
    kind: &Kind,
    state: &'a State,
    layout: Layout<'a>,
) -> impl DoubleEndedIterator<Item = Layout<'a>> + ExactSizeIterator + use<'a> {
    let top = match kind {
        Kind::Group { viewport } => Some(viewport.0.get()),
        _ => None,
    };
    let base_override = match kind {
        Kind::Actions { .. } => state
            .actions_layout
            .as_ref()
            .and_then(|actions| actions.base_node.as_ref()),
        _ => None,
    };
    layout.children().enumerate().map(move |(index, child)| {
        let child = if index == 0
            && let Some(top) = top
        {
            let node = state.header_node.as_ref().expect("group has been laid out");
            let header = sticky_header_bounds(layout.bounds(), node.size().height, top);
            Layout::with_offset(Vector::new(header.x, header.y), node)
        } else if index == 0
            && let Some(node) = base_override
        {
            let origin = layout.position() - Point::ORIGIN;
            Layout::with_offset(Vector::new(origin.x, origin.y), node)
        } else {
            child
        };
        child.with_virtual_offset(layout.virtual_offset())
    })
}

impl Widget<SidebarAction, Theme, Renderer> for RowInteraction<'_> {
    fn id(&self) -> Option<Id> {
        self.id.clone()
    }

    fn set_id(&mut self, id: Id) {
        // A row without a name has no id of its own to keep.
        if self.id.is_some() {
            self.id = Some(id);
        }
    }

    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State {
            modifiers: crate::interaction::held_modifiers(),
            scroll: match self.kind {
                Kind::FilteredScroll { filter: active, .. } => Some(Box::new(FilterScrollState {
                    active,
                    saved: [None, None],
                })),
                _ => None,
            },
            ..State::default()
        })
    }

    fn children(&self) -> Vec<Tree> {
        self.children.iter().map(Tree::new).collect()
    }

    fn diff(&mut self, tree: &mut Tree) {
        if let Kind::FilteredScroll { filter, .. } = self.kind {
            let state = tree.state.downcast_mut::<State>();
            let scroll = state.scroll.as_mut().expect("filtered scroll state");
            if scroll.active != filter {
                // Swap the native scroll state before reconciling shorter
                // content. No queued viewport event can overwrite another
                // filter's offset, and only one row subtree stays mounted.
                let next = scroll.saved[FilterScrollState::index(filter)]
                    .take()
                    .unwrap_or_else(|| self.children[0].as_widget().state());
                scroll.saved[FilterScrollState::index(scroll.active)] =
                    Some(std::mem::replace(&mut tree.children[0].state, next));
                scroll.active = filter;
            }
        }
        tree.diff_children(&mut self.children);
        let state = tree.state.downcast_mut::<State>();
        state.focus_known = false;
        state.actions_settled = false;
        if let Some(actions_layout) = state.actions_layout.as_mut() {
            actions_layout.base_node = None;
        }
        if let Kind::Reorder {
            ids,
            disabled,
            enabled,
            ..
        } = &self.kind
        {
            let state = tree.state.downcast_mut::<State>();
            if !enabled
                || state
                    .origin
                    .is_some_and(|(id, _)| !ids.contains(&Some(id)) || disabled.contains(&id))
            {
                *state = State::default();
            }
        }
    }

    fn size(&self) -> Size<Length> {
        if matches!(self.kind, Kind::Group { .. }) {
            Size::new(Length::Fill, Length::Shrink)
        } else {
            self.children[0].as_widget().size()
        }
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        // Where the row's target sits may change with the layout.
        tree.state.downcast_mut::<State>().focus_known = false;
        // Overlay controls are on screen only while the row is hovered or
        // focused, so only then does the base row lose the width they
        // cover. Every other frame the title is measured against the whole
        // row, which is what keeps a reservation out of the resting state.
        let reserve = match self.kind {
            Kind::Actions { reserve, .. } if reserve > 0.0 => {
                let state = tree.state.downcast_mut::<State>();
                state.revealed = state.hovered || state.focused;
                state.actions_layout = Some(Box::new(ActionsLayout {
                    limits: *limits,
                    base_node: None,
                }));
                if state.revealed { reserve } else { 0.0 }
            }
            _ => 0.0,
        };
        let base = self.children[0].as_widget_mut().layout(
            &mut tree.children[0],
            renderer,
            &limits.shrink(Size::new(reserve, 0.0)),
        );
        // The row itself never changes width: only what the title may use
        // does, so the strip lands on the same trailing edge either way.
        let size = Size::new(base.size().width + reserve, base.size().height);
        if matches!(self.kind, Kind::Group { .. }) {
            let members = self.children[1]
                .as_widget_mut()
                .layout(
                    &mut tree.children[1],
                    renderer,
                    &layout::Limits::new(Size::ZERO, Size::new(size.width, limits.max().height)),
                )
                .move_to(Point::new(0.0, size.height));
            let group_size = Size::new(
                size.width.max(members.size().width),
                size.height + members.size().height,
            );
            tree.state.downcast_mut::<State>().header_node = Some(base);
            return layout::Node::with_children(group_size, vec![layout::Node::new(size), members]);
        }
        let mut nodes = vec![base];
        if self.children.len() == 2 {
            nodes.push(self.children[1].as_widget_mut().layout(
                &mut tree.children[1],
                renderer,
                &layout::Limits::new(Size::ZERO, size),
            ));
        }
        layout::Node::with_children(size, nodes)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.capture_viewport_origin(layout);
        if let Kind::Reorder {
            viewport, project, ..
        } = &self.kind
        {
            viewport.0.set(viewport.content_top(layout));
            // The list's top fade keeps clear of its groups' headers.
            if project.is_none() {
                operation.custom(None, layout.bounds(), &mut PinnedHeaders::List);
            }
        }
        if matches!(self.kind, Kind::Group { .. }) {
            operation.custom(None, layout.bounds(), &mut PinnedHeaders::Group);
        }
        if matches!(self.kind, Kind::Group { .. })
            && let Some(header) =
                child_layouts(&self.kind, tree.state.downcast_ref::<State>(), layout).next()
        {
            crate::reorder::block_channel_drop(
                operation,
                header.bounds() - header.virtual_offset(),
            );
        }
        if let Kind::Listed { mut mark, .. } = self.kind {
            operation.custom(None, layout.bounds(), &mut mark);
        }
        let tracks_focus = self.tracks_focus();
        let mut noted = FocusNoted::default();
        operation.container(None, layout.bounds());
        operation.traverse(&mut |operation| {
            let header_height = matches!(self.kind, Kind::Group { .. }).then(|| {
                tree.state
                    .downcast_ref::<State>()
                    .header_node
                    .as_ref()
                    .expect("group has been laid out")
                    .size()
                    .height
            });
            let group = layout.bounds();
            for (index, ((child, tree), layout)) in self
                .children
                .iter_mut()
                .zip(&mut tree.children)
                .zip(child_layouts(
                    &self.kind,
                    tree.state.downcast_ref::<State>(),
                    layout,
                ))
                .enumerate()
            {
                let mut inset = header_height.and_then(|height| {
                    RevealInset::around(index == 0, height, layout.bounds(), group)
                });
                if let Some(inset) = &mut inset {
                    operation.custom(None, layout.bounds(), inset);
                }
                let child = child.as_widget_mut();
                if tracks_focus {
                    let mut noting = NotingFocus {
                        operation: &mut *operation,
                        noted: &mut noted,
                    };
                    child.operate(tree, layout, renderer, &mut noting);
                } else {
                    child.operate(tree, layout, renderer, operation);
                }
                if inset.is_some() {
                    operation.custom(None, layout.bounds(), &mut RevealInset::Exit);
                }
            }
        });
        // Finding a row's focus walks its controls again, so only after a
        // layout, an operation that moved it, or one that met other focus
        // than the row last found: a control can gain or lose it unseen.
        let state = tree.state.downcast_ref::<State>();
        if noted.moved || noted.held != state.focus_within || !state.focus_known {
            self.focus(tree, layout, renderer);
        }
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, SidebarAction>,
        viewport: &Rectangle,
    ) {
        // Without this, every frame and every message walks each of a
        // long list's rows, however few are in view. A
        // row that last saw the pointer, or that a drag started in, still
        // hears the event that tells it the pointer has gone. A row with
        // focus anywhere in it keeps every frame: its focused control may
        // need redraws, such as an input placing its input method, and a
        // focus moved here by an operation reveals the row's actions on
        // the next one. Containers such as a group don't track focus, which
        // would walk their members on each event; a focused member of a
        // group out of view hears the redraw that brings it back into view
        // before it is drawn.
        // So does a row whose tooltip or menu is still on screen: a
        // tooltip fades out over the frames after the pointer leaves, and
        // would stay frozen there without them.
        let routine = routine(event);
        let state = tree.state.downcast_ref::<State>();
        let idle = !state.hovered
            && !state.focus_within
            && !state.overlaid.get()
            && state.origin.is_none();
        if idle && routine && !layout.bounds().intersects(viewport) {
            return;
        }
        // A key goes to every widget in the window, typing into a
        // composer included, and before this each of a long list's rows
        // walked its controls for focus twice and handed every key to
        // them. A row that tracks its focus and holds none of it, with
        // no pointer, menu or drag on it, has nothing a typed key could
        // reach, in view or not. Focus only arrives through an operation or an
        // event the row handles, and both find it again, so the last
        // focus found holds even after a rebuild lapsed `focus_known`.
        // Containers don't track focus and pass keys on to their
        // members, which decide for themselves. Modifier changes still
        // reach every row, which keep them for the clicks they modify.
        if idle && self.tracks_focus() && is_inert_key(event) {
            return;
        }
        // Finding focus walks the row's controls, so a frame that moves
        // no focus relies on what the last event or operation found.
        if !routine || !state.focus_known {
            self.focus(tree, layout, renderer);
        }
        if let Kind::Reorder {
            viewport: sticky, ..
        } = &self.kind
        {
            sticky.0.set(viewport.y);
        }
        // A focus operation moves focus without a shell to ask for the
        // relayout that reveals the actions, so lay out what the last
        // layout did not show on the next event.
        self.sync_actions_layout(tree, layout, renderer, shell);
        let state = tree.state.downcast_mut::<State>();
        match event {
            Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
                state.modifiers = *modifiers
            }
            Event::Window(window::Event::Unfocused) => {
                state.modifiers = keyboard::Modifiers::empty()
            }
            _ => {}
        }
        let hovered = cursor.is_over(layout.bounds()) && cursor.is_over(*viewport);
        // Handle the search's own Escape before the input captures it
        // merely to blur. Other focused controls and modal dialogs retain
        // their own dismissal because this requires enabled search focus.
        if matches!(self.kind, Kind::Search { enabled: true })
            && state.focused
            && let Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(key),
                modifiers,
                ..
            }) = event
            && modifiers.is_empty()
        {
            // Nothing is above the field, and the pane beside it must not
            // take the key for its own list.
            if *key == keyboard::key::Named::ArrowUp {
                shell.capture_event();
                return;
            }
            let action = match key {
                keyboard::key::Named::ArrowDown => Some(SidebarAction::FocusFirstSearchResult),
                keyboard::key::Named::Escape => Some(SidebarAction::ToggleControls),
                _ => None,
            };
            if let Some(action) = action {
                shell.publish(action);
                shell.capture_event();
                return;
            }
        }
        if let Kind::WorktreeDisclosure {
            project,
            enabled: true,
        } = self.kind
            && state.focused
            && let Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Character(space),
                modifiers,
                ..
            }) = event
            && space.as_str() == " "
            && modifiers.is_empty()
        {
            shell.publish(SidebarAction::ToggleWorktrees(project));
            shell.capture_event();
            return;
        }
        if let Kind::Listed {
            keys: Some(keys), ..
        } = &self.kind
            && state.focused
            && !shell.is_event_captured()
            && let Event::Keyboard(keyboard::Event::KeyPressed {
                key,
                physical_key,
                modifiers,
                repeat,
                ..
            }) = event
            && let Some(action) = keys.pressed(key, *physical_key, *modifiers, *repeat)
        {
            // Escape is the row's menu's while that is open.
            let menu = matches!(key, keyboard::Key::Named(keyboard::key::Named::Escape))
                && crate::interaction::any_raised(
                    &mut self.children[0],
                    &mut tree.children[0],
                    layout.child(0),
                    renderer,
                );
            if !menu {
                shell.publish(action);
                shell.capture_event();
                return;
            }
        }
        // Alt+Up and Alt+Down move the project whose grip has the keyboard,
        // past the projects listed beside it.
        if let Kind::Reorder {
            ids,
            project: None,
            beyond,
            enabled: true,
            ..
        } = &self.kind
            && let Event::Keyboard(keyboard::Event::KeyPressed {
                key:
                    keyboard::Key::Named(
                        named @ (keyboard::key::Named::ArrowUp | keyboard::key::Named::ArrowDown),
                    ),
                modifiers,
                ..
            }) = event
            && *modifiers == keyboard::Modifiers::ALT
            && !shell.is_event_captured()
            && let Some(project) = crate::section_reorder::focused_grip::<ProjectId, _>(
                &mut self.children[0],
                &mut tree.children[0],
                layout.child(0).with_virtual_offset(layout.virtual_offset()),
                renderer,
            )
        {
            let order: Vec<_> = ids.iter().copied().filter_map(listed_project).collect();
            let up = *named == keyboard::key::Named::ArrowUp;
            if let Some(before) = crate::section_reorder::step(&order, project, up) {
                shell.publish(SidebarAction::ReorderProject {
                    project,
                    before: before.or(*beyond),
                });
                shell.publish(SidebarAction::FocusProjectGrip(project));
            }
            // The keys are the grip's, even at the end of the list.
            shell.capture_event();
            return;
        }
        // A file's Space never presses its row, which would open the file:
        // while Git still has the file, there is nothing for it to do.
        if let Kind::Listed {
            keys: Some(keys), ..
        } = &self.kind
            && state.focused
            && keys.select.is_some()
            && !shell.is_event_captured()
            && let Event::Keyboard(keyboard::Event::KeyPressed {
                key,
                physical_key,
                modifiers,
                ..
            }) = event
            && modifiers.is_empty()
            && is_space(key, *physical_key)
        {
            shell.capture_event();
            return;
        }
        if let Kind::Listed {
            keys: Some(keys), ..
        } = &self.kind
            && let Some(select) = &keys.select
            && let Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) = event
            && hovered
        {
            let (gesture, instead) = select.pressed(state.modifiers);
            shell.publish(select.action(gesture));
            if instead {
                shell.capture_event();
                return;
            }
        }
        if let Kind::Selectable {
            row,
            selected,
            any_selected,
            enabled: true,
            new_slot,
        } = self.kind
        {
            let additive = state.modifiers.control() || state.modifiers.logo();
            match event {
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Middle))
                    if new_slot && hovered =>
                {
                    shell.publish(SidebarAction::OpenInNewSlot(row));
                    shell.capture_event();
                    return;
                }
                // Its keyboard equivalent, as Ctrl+Enter opens to the
                // side in an editor's file list.
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::Enter),
                    modifiers,
                    ..
                }) if new_slot && state.focused && *modifiers == keyboard::Modifiers::COMMAND => {
                    shell.publish(SidebarAction::OpenInNewSlot(row));
                    shell.capture_event();
                    return;
                }
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
                    if hovered
                        && state
                            .selection_bounds(layout)
                            .is_some_and(|bounds| cursor.is_over(bounds)) =>
                {
                    // A plain press is the button's, which opens the row then
                    // or as it is let go. Only a modified one starts a
                    // selection.
                    let intent = if row.selectable() && state.modifiers.shift() {
                        Some(super::SelectionIntent::Range { extend: additive })
                    } else if row.selectable() && additive {
                        Some(super::SelectionIntent::Toggle)
                    } else {
                        None
                    };
                    if let Some(intent) = intent {
                        shell.publish(SidebarAction::SelectRows { row, intent });
                        shell.capture_event();
                        return;
                    }
                }
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(key),
                    modifiers,
                    repeat,
                    ..
                }) if state.focused && modifiers.is_empty() => match key {
                    keyboard::key::Named::ArrowUp
                    | keyboard::key::Named::ArrowDown
                    | keyboard::key::Named::ArrowLeft
                    | keyboard::key::Named::ArrowRight
                    | keyboard::key::Named::PageUp
                    | keyboard::key::Named::PageDown
                    | keyboard::key::Named::Home
                    | keyboard::key::Named::End => {
                        shell.publish(SidebarAction::NavigateRow { row, key: *key });
                        shell.capture_event();
                        return;
                    }
                    // A pane row names a pane rather than owning it;
                    // closing panes belongs to the workspace, not here.
                    // One press deletes once: the deletion may not be asked
                    // about, and a held key must not run on to other rows.
                    keyboard::key::Named::Delete | keyboard::key::Named::Backspace
                        if row.selectable() =>
                    {
                        shell.capture_event();
                        if *repeat {
                            return;
                        }
                        // The focused row is the target unless it belongs
                        // to the explicit selection, as in VS Code: focus
                        // moved off a selection, or a Ctrl-click that
                        // deselected this row, must not aim at other rows.
                        shell.publish(if selected {
                            SidebarAction::DeleteSelectedRows
                        } else {
                            SidebarAction::DeleteRow(row)
                        });
                        return;
                    }
                    // Escape belongs to whatever else wants it unless there
                    // is a selection for it to end.
                    keyboard::key::Named::Escape if any_selected => {
                        shell.publish(SidebarAction::ClearRowSelection);
                        shell.capture_event();
                        return;
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        if hovered != state.hovered {
            state.hovered = hovered;
            shell.request_redraw();
            // The base row is measured against a narrower space while the
            // controls show; re-lay it out locally when the row keeps its size.
            self.sync_actions_layout(tree, layout, renderer, shell);
        }
        let state = tree.state.downcast_mut::<State>();
        if matches!(self.kind, Kind::Reorder { enabled: true, .. }) {
            match event {
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
                    if hovered && state.modifiers.is_empty() =>
                {
                    if let Some(point) = cursor.position() {
                        let row = if matches!(self.kind, Kind::Reorder { project: None, .. }) {
                            crate::section_reorder::grip_at(
                                &mut self.children[0],
                                &mut tree.children[0],
                                layout.child(0).with_virtual_offset(layout.virtual_offset()),
                                renderer,
                                point,
                            )
                            .map(super::SelectionRow::Project)
                        } else {
                            self.member_at(layout, point)
                        };
                        state.origin = row.map(|id| (id, point - layout.virtual_offset()));
                    }
                }
                Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                    if let (Some((_, origin)), Some(position)) = (state.origin, cursor.position()) {
                        let scrolled = layout.virtual_offset();
                        if !state.dragging && origin.distance(position - scrolled) >= 6.0 {
                            state.dragging = true;
                            state.edges_armed =
                                EdgesArmed::default().saw(origin + scrolled, viewport);
                            // Cancel the native button press before swallowing the drag.
                            // An unavailable cursor cannot activate the pressed button.
                            self.children[0].as_widget_mut().update(
                                &mut tree.children[0],
                                &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                                layout
                                    .children()
                                    .next()
                                    .unwrap()
                                    .with_virtual_offset(layout.virtual_offset()),
                                mouse::Cursor::Unavailable,
                                renderer,
                                clipboard,
                                shell,
                                viewport,
                            );
                        }
                        if state.dragging {
                            state.drop = hovered.then(|| self.drop_at(layout, position));
                            shell.request_redraw();
                            shell.capture_event();
                            return;
                        }
                    }
                }
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                    if let Some((project, _)) = state.origin.take()
                        && state.dragging
                    {
                        if let Some((before, _)) = state.drop.take().filter(|_| hovered) {
                            match (&self.kind, project) {
                                (
                                    Kind::Reorder {
                                        project: Some(owner),
                                        ..
                                    },
                                    source,
                                ) => shell.publish(SidebarAction::ReorderMember {
                                    project: *owner,
                                    source,
                                    before,
                                }),
                                (
                                    Kind::Reorder { beyond, .. },
                                    super::SelectionRow::Project(project),
                                ) => {
                                    shell.publish(SidebarAction::ReorderProject {
                                        project,
                                        before: listed_project(before).or(*beyond),
                                    });
                                    // So that the arrow keys take it on from
                                    // there.
                                    shell.publish(SidebarAction::FocusProjectGrip(project));
                                }
                                _ => unreachable!(),
                            }
                        }
                        state.dragging = false;
                        shell.request_redraw();
                        shell.capture_event();
                        return;
                    }
                }
                Event::Window(window::Event::Unfocused)
                | Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::Escape),
                    ..
                }) => {
                    if state.origin.is_some() {
                        self.children[0].as_widget_mut().update(
                            &mut tree.children[0],
                            &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                            layout
                                .children()
                                .next()
                                .unwrap()
                                .with_virtual_offset(layout.virtual_offset()),
                            mouse::Cursor::Unavailable,
                            renderer,
                            clipboard,
                            shell,
                            viewport,
                        );
                    }
                    state.origin = None;
                    state.dragging = false;
                    state.drop = None;
                    shell.request_redraw();
                }
                _ => {}
            }
            if state.dragging {
                if let Some(position) = cursor.position() {
                    state.drop = hovered.then(|| self.drop_at(layout, position));
                    // A row picked up inside an edge's zone doesn't scroll
                    // the list until the drag has left that zone and come
                    // back, and the list stops once this row's group has
                    // nothing more beyond that edge, so the rows can't run
                    // out from under the pointer.
                    state.edges_armed = state.edges_armed.saw(position, viewport);
                    let bounds = layout.bounds();
                    let bottom = viewport.y + viewport.height;
                    let direction = if position.y < viewport.y + DRAG_EDGE
                        && state.edges_armed.top
                        && bounds.y < viewport.y
                    {
                        -1.0
                    } else if position.y > bottom - DRAG_EDGE
                        && state.edges_armed.bottom
                        && bounds.y + bounds.height > bottom
                    {
                        1.0
                    } else {
                        0.0
                    };
                    if direction != 0.0 && hovered {
                        if matches!(event, Event::Window(window::Event::RedrawRequested(_))) {
                            shell.publish(SidebarAction::ScrollProjects(direction * 8.0));
                        }
                        shell.request_redraw();
                    }
                }
                if matches!(event, Event::Mouse(mouse::Event::WheelScrolled { .. })) {
                    return;
                }
                shell.capture_event();
                return;
            }
        }
        let show_actions = state.hovered || state.focused;
        let is_actions = matches!(self.kind, Kind::Actions { .. });
        let skip_hidden_actions = is_actions
            && !show_actions
            && state.actions_settled
            && !state.overlaid.get()
            && routine;
        if is_actions {
            if show_actions {
                state.actions_settled = false;
            } else if !skip_hidden_actions {
                // This pass delivers `Cursor::Unavailable` to the hidden
                // action strip; subsequent routine frames can skip it while
                // it stays hidden and has no open overlay.
                state.actions_settled = !state.overlaid.get();
            }
        }
        let group = matches!(self.kind, Kind::Group { .. });
        let header_bounds = child_layouts(&self.kind, state, layout)
            .next()
            .unwrap()
            .bounds();
        // Members cannot receive pointer/touch events under the pinned
        // header. A header in its own place covers no members, and its
        // bottom is not an edge of the list: a members drag scrolls the
        // list when it nears that edge, so clipping there would scroll
        // the list away from a drag just below an unpinned header.
        let pinned = header_bounds.y > layout.bounds().y + 0.5;
        let members_viewport = if group && pinned {
            let bottom = header_bounds.y + header_bounds.height;
            Rectangle {
                y: viewport.y.max(bottom),
                height: (viewport.y + viewport.height - viewport.y.max(bottom)).max(0.0),
                ..*viewport
            }
        } else {
            *viewport
        };
        let mut over_action = false;
        for (index, ((child, tree), layout)) in self
            .children
            .iter_mut()
            .zip(&mut tree.children)
            .zip(child_layouts(&self.kind, state, layout))
            .enumerate()
            .rev()
        {
            if index == 1
                && is_actions
                && !show_actions
                && (skip_hidden_actions || matches!(event, Event::Touch(_)))
            {
                continue;
            }
            let viewport = if group && index == 1 {
                &members_viewport
            } else {
                viewport
            };
            let cursor = if (index == 1 && !show_actions && !group) || !cursor.is_over(*viewport) {
                mouse::Cursor::Unavailable
            } else {
                cursor
            };
            // Over one of the actions, available or not, the pointer is off
            // the row beneath, or both would show a tooltip. Presses still reach the row, which
            // a control that is unavailable leaves them to.
            let cursor = if over_action && index == 0 {
                mouse::Cursor::Unavailable
            } else {
                cursor
            };
            child.as_widget_mut().update(
                tree, event, layout, cursor, renderer, clipboard, shell, viewport,
            );
            if shell.is_event_captured() {
                break;
            }
            over_action = index == 1
                && matches!(self.kind, Kind::Actions { .. })
                && cursor.is_over(layout.bounds())
                && matches!(
                    event,
                    Event::Mouse(mouse::Event::CursorMoved { .. })
                        | Event::Window(window::Event::RedrawRequested(_))
                )
                && (child
                    .as_widget()
                    .mouse_interaction(tree, layout, cursor, viewport, renderer)
                    != mouse::Interaction::None
                    || over_tooltip_control(child, tree, layout, cursor, renderer));
        }
        if !routine {
            self.focus(tree, layout, renderer);
            self.sync_actions_layout(tree, layout, renderer, shell);
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        let state = tree.state.downcast_ref::<State>();
        if let Kind::Reorder {
            viewport: sticky, ..
        } = &self.kind
        {
            sticky.0.set(viewport.y);
        }
        if state.dragging {
            return mouse::Interaction::Grabbing;
        }
        // The pointer can't be over a row out of view.
        if !layout.bounds().intersects(viewport) {
            return mouse::Interaction::None;
        }
        if cursor.is_over(*viewport)
            && cursor
                .position()
                .and_then(|point| self.member_at(layout, point))
                .is_some()
        {
            return mouse::Interaction::Grab;
        }
        self.children
            .iter()
            .zip(&tree.children)
            .zip(child_layouts(&self.kind, state, layout))
            .enumerate()
            .rev()
            .map(|(index, ((child, tree), child_layout))| {
                let hidden_actions = index == 1
                    && matches!(self.kind, Kind::Actions { .. })
                    && !(state.hovered || state.focused);
                let covered_members = index == 1
                    && matches!(self.kind, Kind::Group { .. })
                    && cursor.is_over(
                        child_layouts(&self.kind, state, layout)
                            .next()
                            .unwrap()
                            .bounds(),
                    );
                let cursor = if hidden_actions || covered_members || !cursor.is_over(*viewport) {
                    mouse::Cursor::Unavailable
                } else {
                    cursor
                };
                child
                    .as_widget()
                    .mouse_interaction(tree, child_layout, cursor, viewport, renderer)
            })
            .find(|interaction| *interaction != mouse::Interaction::None)
            .unwrap_or_default()
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_ref::<State>();
        if let Kind::Reorder {
            viewport: sticky, ..
        } = &self.kind
        {
            sticky.0.set(viewport.y);
        }
        if matches!(self.kind, Kind::Group { .. }) {
            if !layout.bounds().intersects(viewport)
                && crate::ui_controls::ring_clip(layout.bounds(), viewport).is_none()
            {
                return;
            }
            let mut layouts = child_layouts(&self.kind, state, layout);
            let header = layouts.next().unwrap();
            let members = layouts.next().unwrap();
            self.children[1].as_widget().draw(
                &tree.children[1],
                renderer,
                theme,
                style,
                members,
                cursor,
                viewport,
            );
            // How far the header has travelled from its place in the list:
            // rows are passing under it while it is pinned.
            let pinned = header.bounds().y - layout.bounds().y;
            if pinned > 0.0 {
                // What passes under the header recedes into it rather
                // than being cut at its edge. The fade grows over the
                // first stretch of travel, so it never pops in.
                let area = Rectangle {
                    y: header.bounds().y + header.bounds().height,
                    height: pinned.min(crate::interaction::OVERFLOW_FADE),
                    ..header.bounds()
                };
                if let Some(clip) = area
                    .intersection(&layout.bounds())
                    .and_then(|area| area.intersection(viewport))
                {
                    renderer.with_layer(clip, |renderer| {
                        crate::interaction::fade_below_header(
                            renderer,
                            area,
                            super::pinned_header_fill(theme),
                        );
                    });
                }
            }
            // Out as far as a focused control's ring reaches, which a
            // clip at the header's own bounds would cut top and bottom.
            if let Some(clip) = crate::ui_controls::ring_clip(header.bounds(), viewport) {
                renderer.with_layer(clip, |renderer| {
                    if pinned > 0.0 {
                        renderer.fill_quad(
                            renderer::Quad {
                                bounds: header.bounds(),
                                ..Default::default()
                            },
                            super::pinned_header_fill(theme),
                        );
                    }
                    // Witness the actual header draw under the scrollable's translation.
                    #[cfg(test)]
                    {
                        record_header(HeaderPass::Draw, header);
                        record_rectangle(HeaderPass::Clip, clip, header);
                    }
                    self.children[0].as_widget().draw(
                        &tree.children[0],
                        renderer,
                        theme,
                        style,
                        header,
                        cursor,
                        viewport,
                    );
                });
            }
            return;
        }
        // Leaf rows scrolled completely outside the viewport draw nothing
        // unless focus inside them may paint a ring onto the viewport edge.
        if !matches!(
            self.kind,
            Kind::Reorder { .. } | Kind::FilteredScroll { .. }
        ) && !state.focus_within
            && !layout.bounds().intersects(viewport)
        {
            return;
        }
        // Multi-selection shares the neutral row fill without a leading accent.
        if self.selected() {
            // The row's own button, not the indented slot around it, so
            // the mark lines up with the active row's highlight.
            let bounds = state.selection_bounds(layout).unwrap_or(layout.bounds());
            if let Some(clip) = bounds.intersection(viewport) {
                renderer.with_layer(clip, |renderer| {
                    renderer.fill_quad(
                        renderer::Quad {
                            bounds,
                            border: cosmic::iced::Border {
                                radius: theme.cosmic().corner_radii.radius_s.into(),
                                ..Default::default()
                            },
                            ..Default::default()
                        },
                        picked_fill(theme),
                    );
                });
            }
        }
        let row = layout.bounds();
        for (index, ((child, tree), layout)) in self
            .children
            .iter()
            .zip(&tree.children)
            .zip(child_layouts(&self.kind, state, layout))
            .enumerate()
        {
            if index == 1 && !(state.hovered || state.focused) {
                continue;
            }
            if index == 1 {
                if let Kind::Actions { look, .. } = &self.kind {
                    // From `cursor`, as the row's own button does: while a row
                    // is dragged, `hovered` stays as it was.
                    let pointed = cursor.is_over(row);
                    look.0.set((pointed, state.base_focused));
                }
                // A separate renderer layer paints the opaque action strip
                // after base-row text instead of batching its quad below it.
                renderer.with_layer(*viewport, |renderer| {
                    child
                        .as_widget()
                        .draw(tree, renderer, theme, style, layout, cursor, viewport);
                });
            } else {
                child
                    .as_widget()
                    .draw(tree, renderer, theme, style, layout, cursor, viewport);
            }
        }
        if let Some((_, y)) = state.drop
            && let Some(clip) = layout.bounds().intersection(viewport)
        {
            renderer.with_layer(clip, |renderer| {
                renderer.fill_quad(
                    renderer::Quad {
                        bounds: Rectangle {
                            x: layout.bounds().x,
                            y: y - 1.0,
                            width: layout.bounds().width,
                            height: 2.0,
                        },
                        ..Default::default()
                    },
                    cosmic::iced::Color::from(*theme.cosmic().accent_color()),
                );
            });
        }
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, SidebarAction, Theme, Renderer>> {
        if let Kind::Reorder {
            viewport: sticky, ..
        } = &self.kind
        {
            sticky.0.set(viewport.y - translation.y);
        }
        let state = tree.state.downcast_ref::<State>();
        // The window collects overlays twice a frame, so a long list
        // must not ask each row it has scrolled away. Such a row has
        // nothing to show unless something it had open, such as a menu,
        // is still open as it leaves.
        if !(layout.bounds() + translation).intersects(viewport)
            && !state.overlaid.get()
            && !state.hovered
            && !state.focus_within
        {
            return None;
        }
        let hide_actions =
            matches!(self.kind, Kind::Actions { .. }) && !(state.hovered || state.focused);
        let overlays = self
            .children
            .iter_mut()
            .zip(&mut tree.children)
            .zip(child_layouts(
                &self.kind,
                tree.state.downcast_ref::<State>(),
                layout,
            ))
            .enumerate()
            .filter(|(index, _)| !hide_actions || *index == 0)
            .filter_map(|(_, ((child, tree), layout))| {
                child
                    .as_widget_mut()
                    .overlay(tree, layout, renderer, viewport, translation)
            })
            .collect::<Vec<_>>();
        tree.state
            .downcast_ref::<State>()
            .overlaid
            .set(!overlays.is_empty());
        (!overlays.is_empty()).then(|| overlay::Group::with_children(overlays).overlay())
    }

    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.capture_viewport_origin(layout);
        if let Kind::Reorder { viewport, .. } = &self.kind {
            viewport.0.set(viewport.content_top(layout));
        }
        // The outer list translates every descendant together. Strip only
        // its ancestor offset here; nested scrollables add their own offsets.
        let child_layout = if matches!(self.kind, Kind::Reorder { project: None, .. }) {
            layout.with_virtual_offset(cosmic::iced::Vector::ZERO)
        } else {
            layout
        };
        let mut accessible = iced_accessibility::A11yTree::join(
            self.children
                .iter()
                .zip(&tree.children)
                .zip(child_layouts(
                    &self.kind,
                    tree.state.downcast_ref::<State>(),
                    child_layout,
                ))
                .map(|((child, tree), layout)| child.as_widget().a11y_nodes(layout, tree, cursor)),
        );
        let mut on_button = |set: &dyn Fn(&mut iced_accessibility::accesskit::Node)| {
            let mut applied = false;
            let mut apply = |node: &mut iced_accessibility::A11yNode| {
                if !applied && node.node().role() == iced_accessibility::accesskit::Role::Button {
                    set(node.node_mut());
                    applied = true;
                }
            };
            accessible.root_mut().iter_mut().for_each(&mut apply);
            accessible.children_mut().iter_mut().for_each(apply);
        };
        match &self.kind {
            // Membership adds to the button's own selected state, which marks
            // the active row, rather than replacing it.
            Kind::Selectable { selected: true, .. } => on_button(&|node| node.set_selected(true)),
            Kind::Listed {
                keys: Some(keys), ..
            } => on_button(&|node| {
                if self.selected() {
                    node.set_selected(true);
                }
                if let Some(described) = &keys.described {
                    node.set_description(&**described);
                }
            }),
            _ => {}
        }
        // Descendants received zero ancestor offset above, so their bounds
        // are still in list coordinates even when a button normally applies
        // its virtual offset. Translate once at this outer list boundary.
        if matches!(self.kind, Kind::Reorder { project: None, .. }) {
            let offset = layout.virtual_offset();
            let translate = |node: &mut iced_accessibility::A11yNode| {
                if let Some(bounds) = node.node().bounds() {
                    node.node_mut()
                        .set_bounds(iced_accessibility::accesskit::Rect::new(
                            bounds.x0 - f64::from(offset.x),
                            bounds.y0 - f64::from(offset.y),
                            bounds.x1 - f64::from(offset.x),
                            bounds.y1 - f64::from(offset.y),
                        ));
                }
            };
            accessible.root_mut().iter_mut().for_each(translate);
            accessible.children_mut().iter_mut().for_each(translate);
        }
        accessible
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        // Every message rebuilds the window's destinations. The project list
        // offers none: a pane dropped on a channel finds it through an
        // operation (see `crate::reorder`). So the walk ends here instead of
        // visiting each row.
        if matches!(self.kind, Kind::FilteredScroll { .. }) {
            return;
        }
        for ((child, tree), layout) in self.children.iter().zip(&tree.children).zip(child_layouts(
            &self.kind,
            tree.state.downcast_ref::<State>(),
            layout,
        )) {
            child
                .as_widget()
                .drag_destinations(tree, layout, renderer, destinations);
        }
    }
}

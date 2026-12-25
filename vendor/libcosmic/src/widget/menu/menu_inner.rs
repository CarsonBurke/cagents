// From iced_aw, license MIT

//! Menu tree overlay
use std::borrow::Cow;
use std::sync::Arc;

use super::menu_bar::{MenuBarState, MenuBarStateInner};
use super::menu_tree::MenuTree;
#[cfg(wayland_platform)]
use crate::app::cosmic::{WINDOWING_SYSTEM, WindowingSystem};
use crate::style::menu_bar::StyleSheet;

use iced::{Alignment, window};
use iced_core::{Border, Renderer as IcedRenderer, Shadow, Widget};
use iced_widget::core::layout::{Limits, Node};
use iced_widget::core::mouse::{self, Cursor};
use iced_widget::core::widget::Tree;
use iced_widget::core::{
    Clipboard, Layout, Length, Padding, Point, Rectangle, Shell, Size, Vector, event, overlay,
    renderer, touch,
};

/// The condition of when to close a menu
#[derive(Debug, Clone, Copy)]
pub struct CloseCondition {
    /// Close menus when the cursor moves outside the check bounds
    pub leave: bool,

    /// Close menus when the cursor clicks outside the check bounds
    pub click_outside: bool,

    /// Close menus when the cursor clicks inside the check bounds
    pub click_inside: bool,
}

/// The width of an item
#[derive(Debug, Clone, Copy)]
pub enum ItemWidth {
    /// Use uniform width
    Uniform(u16),
    /// Static tries to use the width value of each menu(menu tree with children),
    /// the widths of items(menu tree with empty children) will be the same as the menu they're in,
    /// if that value is None,
    /// the default value will be used instead,
    /// which is the value of the Static variant
    Static(u16),
}

/// The height of an item
#[derive(Debug, Clone, Copy)]
pub enum ItemHeight {
    /// Use uniform height.
    Uniform(u16),
    /// Static tries to use `MenuTree.height` as item height,
    /// when it's `None` it'll fallback to the value of the `Static` variant.
    Static(u16),
    /// Dynamic tries to automatically choose the proper item height for you,
    /// but it only works in certain cases:
    ///
    /// - Fixed height
    /// - Shrink height
    /// - Menu tree height
    ///
    /// If none of these is the case, it'll fallback to the value of the `Dynamic` variant.
    Dynamic(u16),
}

/// Methods for drawing path highlight
#[derive(Debug, Clone, Copy)]
pub enum PathHighlight {
    /// Draw the full path,
    Full,
    /// Omit the active item(the last item in the path)
    OmitActive,
    /// Omit the active item if it's not a menu
    MenuActive,
}

/// X+ goes right and Y+ goes down
#[derive(Debug, Clone, Copy)]
pub(crate) enum Direction {
    Positive,
    Negative,
}

/// Adaptive open direction
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)]
struct Aod {
    // whether or not to use aod
    horizontal: bool,
    vertical: bool,

    // whether or not to use overlap
    horizontal_overlap: bool,
    vertical_overlap: bool,

    // default direction
    horizontal_direction: Direction,
    vertical_direction: Direction,

    // Offset of the child in the default direction
    horizontal_offset: f32,
    vertical_offset: f32,
}
impl Aod {
    /// Returns child position and offset position
    #[allow(clippy::too_many_arguments)]
    fn adaptive(
        parent_pos: f32,
        parent_size: f32,
        child_size: f32,
        max_size: f32,
        offset: f32,
        on: bool,
        overlap: bool,
        direction: Direction,
    ) -> (f32, f32) {
        /*
        Imagine there're two sticks, parent and child
        parent: o-----o
        child:  o----------o

        Now we align the child to the parent in one dimension
        There are 4 possibilities:

        1. to the right
                    o-----oo----------o

        2. to the right but allow overlaping
                    o-----o
                    o----------o

        3. to the left
        o----------oo-----o

        4. to the left but allow overlaping
                    o-----o
               o----------o

        The child goes to the default direction by default,
        if the space on the default direction runs out it goes to the the other,
        whether to use overlap is the caller's decision

        This can be applied to any direction
        */

        match direction {
            Direction::Positive => {
                let space_negative = parent_pos;
                let space_positive = max_size - parent_pos - parent_size;

                if overlap {
                    let overshoot = child_size - parent_size;
                    if on && space_negative > space_positive && overshoot > space_positive {
                        (parent_pos - overshoot, parent_pos - overshoot)
                    } else {
                        (parent_pos, parent_pos)
                    }
                } else {
                    let overshoot = child_size + offset;
                    if on && space_negative > space_positive && overshoot > space_positive {
                        (parent_pos - overshoot, parent_pos - offset)
                    } else {
                        (parent_pos + parent_size + offset, parent_pos + parent_size)
                    }
                }
            }
            Direction::Negative => {
                let space_positive = parent_pos;
                let space_negative = max_size - parent_pos - parent_size;

                if overlap {
                    let overshoot = child_size - parent_size;
                    if on && space_negative > space_positive && overshoot > space_positive {
                        (parent_pos, parent_pos)
                    } else {
                        (parent_pos - overshoot, parent_pos - overshoot)
                    }
                } else {
                    let overshoot = child_size + offset;
                    if on && space_negative > space_positive && overshoot > space_positive {
                        (parent_pos + parent_size + offset, parent_pos + parent_size)
                    } else {
                        (parent_pos - overshoot, parent_pos - offset)
                    }
                }
            }
        }
    }

    /// Returns child position and offset position
    fn resolve(
        &self,
        parent_bounds: Rectangle,
        children_size: Size,
        viewport_size: Size,
    ) -> (Point, Point) {
        let (x, ox) = Self::adaptive(
            parent_bounds.x,
            parent_bounds.width,
            children_size.width,
            viewport_size.width,
            self.horizontal_offset,
            self.horizontal,
            self.horizontal_overlap,
            self.horizontal_direction,
        );
        let (y, oy) = Self::adaptive(
            parent_bounds.y,
            parent_bounds.height,
            children_size.height,
            viewport_size.height,
            self.vertical_offset,
            self.vertical,
            self.vertical_overlap,
            self.vertical_direction,
        );

        // Tall menus start at the window edge and scroll; ordinary menus
        // flip and clamp so every visible item stays inside the parent.
        let x = x.clamp(0.0, (viewport_size.width - children_size.width).max(0.0));
        let y = y.clamp(0.0, (viewport_size.height - children_size.height).max(0.0));
        ([x, y].into(), [ox, oy].into())
    }
}

/// A part of a menu where items are displayed.
///
/// When the bounds of a menu exceed the viewport,
/// only items inside the viewport will be displayed,
/// when scrolling happens, this should be updated
#[derive(Debug, Clone, Copy)]
pub(super) struct MenuSlice {
    pub(super) start_index: usize,
    pub(super) end_index: usize,
    pub(super) lower_bound_rel: f32,
    pub(super) upper_bound_rel: f32,
}

#[derive(Debug, Clone)]
/// Menu bounds in overlay space
pub struct MenuBounds {
    pub(crate) child_positions: Vec<f32>,
    child_sizes: Vec<Size>,
    children_bounds: Rectangle,
    pub parent_bounds: Rectangle,
    check_bounds: Rectangle,
    offset_bounds: Rectangle,
}
impl MenuBounds {
    #[allow(clippy::too_many_arguments)]
    fn new<Message>(
        menu_tree: &MenuTree<Message>,
        renderer: &crate::Renderer,
        item_width: ItemWidth,
        item_height: ItemHeight,
        viewport_size: Size,
        overlay_offset: Vector,
        aod: &Aod,
        bounds_expand: u16,
        parent_bounds: Rectangle,
        tree: &mut [Tree],
        is_overlay: bool,
    ) -> Self {
        let width = match item_width {
            ItemWidth::Uniform(width) => width,
            // cagents: a menu given no width is as wide as its widest item.
            ItemWidth::Static(fallback) => menu_tree.width.unwrap_or_else(|| {
                menu_tree
                    .children
                    .iter()
                    .filter_map(|item| item.width)
                    .fold(fallback, u16::max)
            }),
        }
        .min(viewport_size.width.max(1.0) as u16);
        let (children_size, child_positions, child_sizes) = get_children_layout(
            menu_tree,
            renderer,
            ItemWidth::Uniform(width),
            item_height,
            tree,
        );

        // viewport space parent bounds
        let view_parent_bounds = parent_bounds + overlay_offset;

        // overlay space children position
        let (children_position, offset_position) = {
            let (cp, op) = aod.resolve(view_parent_bounds, children_size, viewport_size);
            if is_overlay {
                (cp - overlay_offset, op - overlay_offset)
            } else {
                (Point::ORIGIN, op - overlay_offset)
            }
        };

        // calc offset bounds
        let delta = children_position - offset_position;
        let offset_size = if delta.x.abs() > delta.y.abs() {
            Size::new(delta.x, children_size.height)
        } else {
            Size::new(children_size.width, delta.y)
        };
        let offset_bounds = Rectangle::new(offset_position, offset_size);

        let children_bounds = Rectangle::new(children_position, children_size);
        let check_bounds = pad_rectangle(children_bounds, bounds_expand.into());

        Self {
            child_positions,
            child_sizes,
            children_bounds,
            parent_bounds,
            check_bounds,
            offset_bounds,
        }
    }
}

#[derive(Clone)]
pub(crate) struct MenuState {
    /// The index of the active menu item
    pub(crate) index: Option<usize>,
    /// Keyboard selection is painted even without a pointer over the item.
    keyboard: bool,
    scroll_offset: f32,
    pub menu_bounds: MenuBounds,
}
impl MenuState {
    /// The menu's bounds, and those of each of its items, in overlay space.
    pub(crate) fn item_bounds(&self) -> (Rectangle, impl Iterator<Item = Rectangle> + '_) {
        let menu = self.menu_bounds.children_bounds;
        let items = self
            .menu_bounds
            .child_positions
            .iter()
            .zip(&self.menu_bounds.child_sizes)
            .map(move |(position, size)| {
                Rectangle::new(
                    Point::new(menu.x, menu.y + position + self.scroll_offset),
                    *size,
                )
            });
        (menu, items)
    }

    pub(super) fn layout<Message>(
        &mut self,
        overlay_offset: Vector,
        slice: MenuSlice,
        renderer: &crate::Renderer,
        menu_tree: &[MenuTree<Message>],
        tree: &mut [Tree],
    ) -> Node {
        let MenuSlice {
            start_index,
            end_index,
            lower_bound_rel,
            upper_bound_rel,
        } = slice;

        debug_assert_eq!(menu_tree.len(), self.menu_bounds.child_positions.len());

        // viewport space children bounds
        let children_bounds = self.menu_bounds.children_bounds + overlay_offset;
        let child_nodes = self.menu_bounds.child_positions[start_index..=end_index]
            .iter_mut()
            .zip(self.menu_bounds.child_sizes[start_index..=end_index].iter_mut())
            .zip(menu_tree[start_index..=end_index].iter())
            .map(|((cp, size), mt)| {
                let mut position = *cp;
                let mut size = *size;

                if position < lower_bound_rel && (position + size.height) > lower_bound_rel {
                    size.height = position + size.height - lower_bound_rel;
                    position = lower_bound_rel;
                } else if position <= upper_bound_rel && (position + size.height) > upper_bound_rel
                {
                    size.height = upper_bound_rel - position;
                }

                let limits = Limits::new(size, size);

                mt.item
                    .element
                    .with_data_mut(|e| {
                        e.as_widget_mut()
                            .layout(&mut tree[mt.index], renderer, &limits)
                    })
                    .move_to(Point::new(0.0, position + self.scroll_offset))
            })
            .collect::<Vec<_>>();

        Node::with_children(children_bounds.size(), child_nodes).move_to(children_bounds.position())
    }

    fn layout_single<Message>(
        &self,
        overlay_offset: Vector,
        index: usize,
        renderer: &crate::Renderer,
        menu_tree: &mut MenuTree<Message>,
        tree: &mut Tree,
    ) -> Node {
        // viewport space children bounds
        let children_bounds = self.menu_bounds.children_bounds + overlay_offset;

        let position = self.menu_bounds.child_positions[index];
        let limits = Limits::new(Size::ZERO, self.menu_bounds.child_sizes[index]);
        let parent_offset = children_bounds.position() - Point::ORIGIN;
        let node = menu_tree.item.layout(tree, renderer, &limits);
        node.move_to(Point::new(
            parent_offset.x,
            parent_offset.y + position + self.scroll_offset,
        ))
    }

    /// returns a slice of the menu items that are inside the viewport
    pub(super) fn slice(
        &self,
        viewport_size: Size,
        overlay_offset: Vector,
        item_height: ItemHeight,
    ) -> MenuSlice {
        // viewport space children bounds
        let children_bounds = self.menu_bounds.children_bounds + overlay_offset;

        let max_index = self.menu_bounds.child_positions.len().saturating_sub(1);

        // viewport space absolute bounds
        let lower_bound = children_bounds.y.max(0.0);
        let upper_bound = (children_bounds.y + children_bounds.height).min(viewport_size.height);

        // menu space relative bounds
        let lower_bound_rel = lower_bound - (children_bounds.y + self.scroll_offset);
        let upper_bound_rel = upper_bound - (children_bounds.y + self.scroll_offset);

        // index range
        let (start_index, end_index) = match item_height {
            ItemHeight::Uniform(u) => {
                let start_index = (lower_bound_rel / f32::from(u)).floor() as usize;
                let end_index = ((upper_bound_rel / f32::from(u)).floor() as usize).min(max_index);
                (start_index, end_index)
            }
            ItemHeight::Static(_) | ItemHeight::Dynamic(_) => {
                let positions = &self.menu_bounds.child_positions;
                let sizes = &self.menu_bounds.child_sizes;

                let start_index = search_bound(0, 0, max_index, lower_bound_rel, positions, sizes);
                let end_index = search_bound(
                    max_index,
                    start_index,
                    max_index,
                    upper_bound_rel,
                    positions,
                    sizes,
                )
                .min(max_index);

                (start_index, end_index)
            }
        };

        MenuSlice {
            start_index,
            end_index,
            lower_bound_rel,
            upper_bound_rel,
        }
    }
}

#[derive(Clone)]
pub(crate) struct Menu<'b, Message: std::clone::Clone> {
    pub(crate) tree: MenuBarState,
    // Flattened menu tree
    pub(crate) menu_roots: Cow<'b, [MenuTree<Message>]>,
    pub(crate) bounds_expand: u16,
    /// Allows menu overlay items to overlap the parent
    pub(crate) menu_overlays_parent: bool,
    pub(crate) close_condition: CloseCondition,
    pub(crate) item_width: ItemWidth,
    pub(crate) item_height: ItemHeight,
    pub(crate) bar_bounds: Rectangle,
    pub(crate) main_offset: i32,
    pub(crate) cross_offset: i32,
    pub(crate) root_bounds_list: Vec<Rectangle>,
    pub(crate) path_highlight: Option<PathHighlight>,
    pub(crate) style: Cow<'b, <crate::Theme as StyleSheet>::Style>,
    pub(crate) position: Point,
    pub(crate) is_overlay: bool,
    /// window id for this popup
    pub(crate) window_id: window::Id,
    pub(crate) depth: usize,
    pub(crate) on_surface_action:
        Option<Arc<dyn Fn(crate::surface::Action) -> Message + Send + Sync + 'static>>,
}
impl<'b, Message: Clone + 'static> Menu<'b, Message> {
    pub(crate) fn overlay(self) -> overlay::Element<'b, Message, crate::Theme, crate::Renderer> {
        overlay::Element::new(Box::new(self))
    }

    pub(crate) fn layout(&self, renderer: &crate::Renderer, limits: Limits) -> Node {
        // layout children;
        let position = self.position;
        let mut intrinsic_size = Size::ZERO;

        let empty = Vec::new();
        self.tree.inner.with_data_mut(|data| {
            if data.active_root.len() < self.depth + 1 || data.menu_states.len() < self.depth + 1 {
                return Node::new(limits.min());
            }

            let overlay_offset = Point::ORIGIN - position;
            let tree_children: &mut Vec<Tree> = &mut data.tree.children;

            let children = (if self.is_overlay { 0 } else { self.depth }..=if self.is_overlay {
                data.active_root.len() - 1
            } else {
                self.depth
            })
                .map(|active_root| {
                    if self.menu_roots.is_empty() {
                        return (&empty, vec![]);
                    }
                    let (active_tree, roots) =
                        data.active_root[..=active_root].iter().skip(1).fold(
                            (
                                &mut tree_children[data.active_root[0]].children,
                                &self.menu_roots[data.active_root[0]].children,
                            ),
                            |(tree, mt), next_active_root| (tree, &mt[*next_active_root].children),
                        );

                    data.menu_states[if self.is_overlay { 0 } else { self.depth }
                        ..=if self.is_overlay {
                            data.active_root.len() - 1
                        } else {
                            self.depth
                        }]
                        .iter_mut()
                        .enumerate()
                        .filter(|ms| self.is_overlay || ms.0 < 1)
                        .fold(
                            (roots, Vec::new()),
                            |(menu_root, mut nodes), (_i, ms)| {
                                let slice =
                                    ms.slice(limits.max(), overlay_offset, self.item_height);
                                let _start_index = slice.start_index;
                                let _end_index = slice.end_index;
                                let children_node = ms.layout(
                                    overlay_offset,
                                    slice,
                                    renderer,
                                    menu_root,
                                    active_tree,
                                );
                                let node_size = children_node.size();
                                intrinsic_size.height += node_size.height;

                                intrinsic_size.width = intrinsic_size.width.max(node_size.width);

                                nodes.push(children_node);
                                // if popup just use len 1?
                                // only the last menu can have a None active index
                                (
                                    ms.index
                                        .map_or(menu_root, |active| &menu_root[active].children),
                                    nodes,
                                )
                            },
                        )
                })
                .map(|(_, l)| l)
                .next()
                .unwrap_or_default();

            // overlay space viewport rectangle
            Node::with_children(
                limits.resolve(Length::Shrink, Length::Shrink, intrinsic_size),
                children,
            )
            .translate(Point::ORIGIN - position)
        })
    }

    #[allow(clippy::too_many_lines)]
    fn update(
        &mut self,
        event: &event::Event,
        layout: Layout<'_>,
        view_cursor: Cursor,
        renderer: &crate::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
    ) -> Option<(usize, MenuState)> {
        use event::Event::{Mouse, Touch};
        use event::Status::{Captured, Ignored};
        use mouse::Button::Left;
        use mouse::Event::{ButtonPressed, ButtonReleased, CursorMoved, WheelScrolled};
        use touch::Event::{FingerLifted, FingerMoved, FingerPressed};

        if !self
            .tree
            .inner
            .with_data(|data| data.open || data.active_root.len() <= self.depth)
        {
            return None;
        }

        let viewport = layout.bounds();

        let viewport_size = viewport.size();
        let overlay_offset = Point::ORIGIN - viewport.position();
        let overlay_cursor = view_cursor.position().unwrap_or_default() - overlay_offset;
        if matches!(event, event::Event::Keyboard(_)) {
            init_root_menu(
                self,
                renderer,
                shell,
                overlay_cursor,
                viewport_size,
                overlay_offset,
                self.bar_bounds,
                self.main_offset as f32,
            );
            if let Some(submenu) =
                process_keyboard_events(self, event, renderer, shell, viewport_size, overlay_offset)
            {
                return submenu;
            }
        }
        let menu_roots = match &mut self.menu_roots {
            Cow::Borrowed(_) => panic!(),
            Cow::Owned(o) => o.as_mut_slice(),
        };
        process_menu_events(
            self,
            event,
            view_cursor,
            renderer,
            clipboard,
            shell,
            overlay_offset,
        );

        init_root_menu(
            self,
            renderer,
            shell,
            overlay_cursor,
            viewport_size,
            overlay_offset,
            self.bar_bounds,
            self.main_offset as f32,
        );

        match event {
            Mouse(WheelScrolled { delta }) => {
                process_scroll_events(
                    self,
                    shell,
                    *delta,
                    overlay_cursor,
                    viewport_size,
                    overlay_offset,
                );
                // Scrolling moves a different row beneath a stationary pointer.
                // Reuse motion's hit test after every scroll path has settled,
                // including parent scrolling that moves an open submenu.
                if view_cursor.position().is_some()
                    && (self.is_overlay || view_cursor.is_over(viewport))
                {
                    return process_overlay_events(
                        self,
                        renderer,
                        viewport_size,
                        overlay_offset,
                        view_cursor,
                        overlay_cursor,
                        self.cross_offset as f32,
                        shell,
                    );
                }
            }

            Mouse(ButtonPressed(Left)) | Touch(FingerPressed { .. }) => {
                self.tree.inner.with_data_mut(|data| {
                    data.pressed = true;
                    data.view_cursor = view_cursor;
                });
            }

            Mouse(CursorMoved { position }) | Touch(FingerMoved { position, .. }) => {
                let view_cursor = Cursor::Available(*position);
                let overlay_cursor = view_cursor.position().unwrap_or_default() - overlay_offset;
                if !self.is_overlay && !view_cursor.is_over(viewport) {
                    return None;
                }
                let new_root = process_overlay_events(
                    self,
                    renderer,
                    viewport_size,
                    overlay_offset,
                    view_cursor,
                    overlay_cursor,
                    self.cross_offset as f32,
                    shell,
                );

                if view_cursor.is_over(viewport) {
                    shell.request_redraw();
                }

                if self.is_overlay && view_cursor.is_over(viewport) {
                    shell.capture_event();
                }

                return new_root;
            }

            Mouse(ButtonReleased(_)) | Touch(FingerLifted { .. }) => {
                self.tree.inner.with_data_mut(|state| {
                    state.pressed = false;

                    // process close condition
                    if state.open
                        && state
                            .view_cursor
                            .position()
                            .unwrap_or_default()
                            .distance(view_cursor.position().unwrap_or_default())
                            < 2.0
                    {
                        let shown = &state.menu_states[..=if self.is_overlay {
                            state.active_root.len().saturating_sub(1)
                        } else {
                            self.depth
                        }];
                        let is_inside = shown
                            .iter()
                            .any(|ms| ms.menu_bounds.check_bounds.contains(overlay_cursor));
                        // cagents: a click on the row whose submenu is open
                        // chooses nothing, so it leaves both menus open. In a
                        // narrow window the submenu can cover that row, and
                        // answers for what it covers.
                        let pressed_menu = if self.is_overlay {
                            shown.iter().rposition(|ms| {
                                ms.menu_bounds.children_bounds.contains(overlay_cursor)
                            })
                        } else {
                            Some(self.depth)
                        };
                        let on_open_folder = pressed_menu
                            .and_then(|depth| state.menu_states.get(depth + 1))
                            .is_some_and(|submenu| {
                                submenu.menu_bounds.parent_bounds.contains(overlay_cursor)
                            });
                        let mut needs_reset = false;
                        needs_reset |= self.close_condition.click_inside
                            && is_inside
                            && !on_open_folder
                            && matches!(
                                event,
                                Mouse(ButtonReleased(Left)) | Touch(FingerLifted { .. })
                            );

                        needs_reset |= self.close_condition.click_outside && !is_inside;

                        if needs_reset {
                            #[cfg(wayland_platform)]
                            if matches!(WINDOWING_SYSTEM.get(), Some(WindowingSystem::Wayland))
                                && let Some(handler) = self.on_surface_action.as_ref()
                            {
                                let mut root = self.window_id;
                                let mut depth = self.depth;
                                while let Some(parent) =
                                    state.popup_id.iter().find(|(_, v)| **v == root)
                                {
                                    // parent of root popup is the window, so we stop.
                                    if depth == 0 {
                                        break;
                                    }
                                    root = *parent.0;
                                    depth = depth.saturating_sub(1);
                                }
                                shell
                                    .publish((handler)(crate::surface::Action::DestroyPopup(root)));
                            }

                            state.reset();
                        }
                    }

                    // close all menus when clicking inside the menu bar
                    if self.bar_bounds.contains(overlay_cursor) {
                        state.reset();
                    }
                });
            }

            _ => {}
        }
        None
    }

    fn operate(
        &mut self,
        layout: Layout<'_>,
        renderer: &crate::Renderer,
        operation: &mut dyn iced_core::widget::Operation,
    ) {
        self.tree.inner.with_data_mut(|state| {
            if !state.open || state.active_root.len() <= self.depth {
                return;
            }
            let root = state.active_root[0];
            let depth = if self.is_overlay { 0 } else { self.depth };
            let mut roots = state.active_root[1..=depth]
                .iter()
                .fold(&self.menu_roots[root].children, |roots, next| {
                    &roots[*next].children
                });
            let item_trees = &mut state.tree.children[root].children;
            let viewport = layout.bounds();
            let overlay_offset = Point::ORIGIN - viewport.position();
            let end = if self.is_overlay {
                state.menu_states.len()
            } else {
                depth + 1
            };
            // Traverse precisely the item trees and clipped layouts drawn in
            // this frame, including the current scroll slice. The default
            // Overlay implementation otherwise hides every menu descendant
            // from widget operations.
            for (menu, children_layout) in
                state.menu_states[depth..end].iter().zip(layout.children())
            {
                let slice = menu.slice(viewport.size(), overlay_offset, self.item_height);
                operation.container(None, children_layout.bounds());
                operation.traverse(&mut |operation| {
                    for (item, item_layout) in roots[slice.start_index..=slice.end_index]
                        .iter()
                        .zip(children_layout.children())
                    {
                        item.item.element.with_data_mut(|element| {
                            element.as_widget_mut().operate(
                                &mut item_trees[item.index],
                                item_layout,
                                renderer,
                                operation,
                            );
                        });
                    }
                });
                let Some(active) = menu.index else {
                    break;
                };
                roots = &roots[active].children;
            }
        });
    }

    /// What the pointer over the menu can do: press the enabled row beneath
    /// it, or open that row's submenu. A disabled row, a divider or the
    /// menu's own edge keeps the arrow. A submenu that overlaps its parent
    /// answers for what it covers.
    fn mouse_interaction(
        &self,
        layout: Layout<'_>,
        cursor: Cursor,
        renderer: &crate::Renderer,
    ) -> mouse::Interaction {
        if !cursor.is_over(layout.bounds()) {
            return mouse::Interaction::None;
        }
        self.tree.inner.with_data(|state| {
            let mut interaction = mouse::Interaction::Idle;
            if !state.open || state.active_root.len() <= self.depth {
                return interaction;
            }
            let root = state.active_root[0];
            let depth = if self.is_overlay { 0 } else { self.depth };
            let mut roots = state.active_root[1..=depth]
                .iter()
                .fold(&self.menu_roots[root].children, |roots, next| {
                    &roots[*next].children
                });
            let item_trees = &state.tree.children[root].children;
            let viewport = layout.bounds();
            let overlay_offset = Point::ORIGIN - viewport.position();
            let end = if self.is_overlay {
                state.menu_states.len()
            } else {
                depth + 1
            };
            // The rows `operate` visits, as drawn in this frame.
            let menus = state.menu_states.get(depth..end).unwrap_or_default();
            for (menu, children_layout) in menus.iter().zip(layout.children()) {
                if cursor.is_over(children_layout.bounds()) {
                    let slice = menu.slice(viewport.size(), overlay_offset, self.item_height);
                    interaction = roots
                        .get(slice.start_index..=slice.end_index)
                        .unwrap_or_default()
                        .iter()
                        .zip(children_layout.children())
                        .find(|(_, item_layout)| cursor.is_over(item_layout.bounds()))
                        .map_or(mouse::Interaction::Idle, |(item, item_layout)| {
                            // A folder's row has no press of its own: the
                            // menu opens it.
                            if !item.children.is_empty() {
                                return mouse::Interaction::Pointer;
                            }
                            item.item
                                .mouse_interaction(
                                    &item_trees[item.index],
                                    item_layout,
                                    cursor,
                                    &viewport,
                                    renderer,
                                )
                                .max(mouse::Interaction::Idle)
                        });
                }
                let Some(active) = menu.index else {
                    break;
                };
                roots = &roots[active].children;
            }
            interaction
        })
    }

    #[allow(unused_results, clippy::too_many_lines)]
    fn draw(
        &self,
        renderer: &mut crate::Renderer,
        theme: &crate::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        view_cursor: Cursor,
    ) {
        self.tree.inner.with_data(|state| {
            if !state.open || state.active_root.len() <= self.depth {
                return;
            }
            let active_root = &state.active_root[..=if self.is_overlay { 0 } else { self.depth }];
            let viewport = layout.bounds();
            let viewport_size = viewport.size();
            let overlay_offset = Point::ORIGIN - viewport.position();

            let render_bounds = if self.is_overlay {
                Rectangle::new(Point::ORIGIN, viewport.size())
            } else {
                Rectangle::new(Point::ORIGIN, Size::INFINITE)
            };

            let styling = theme.appearance(&self.style, self.is_overlay);
            let roots = active_root.iter().skip(1).fold(
                &self.menu_roots[active_root[0]].children,
                |mt, next_active_root| &mt[*next_active_root].children,
            );
            let indices = state.get_trimmed_indices(self.depth).collect::<Vec<_>>();
            state.menu_states[if self.is_overlay { 0 } else { self.depth }..=if self.is_overlay {
                state.menu_states.len() - 1
            } else {
                self.depth
            }]
                .iter()
                .zip(layout.children())
                .enumerate()
                .filter(|ms: &(usize, (&MenuState, Layout<'_>))| self.is_overlay || ms.0 < 1)
                .fold(
                    roots,
                    |menu_roots: &Vec<MenuTree<Message>>, (i, (ms, children_layout))| {
                        let draw_path = self.path_highlight.as_ref().is_some_and(|ph| match ph {
                            PathHighlight::Full => true,
                            PathHighlight::OmitActive => {
                                !indices.is_empty() && i < indices.len() - 1
                            }
                            PathHighlight::MenuActive => {
                                !indices.is_empty()
                                    && i < indices.len()
                                    && menu_roots.len() > indices[i]
                                    && (i < indices.len() - 1
                                        || !menu_roots[indices[i]].children.is_empty())
                            }
                        });

                        // react only to the last menu
                        let view_cursor = if self.depth == state.active_root.len() - 1
                            || i == state.menu_states.len() - 1
                        {
                            view_cursor
                        } else {
                            Cursor::Available([-1.0; 2].into())
                        };

                        let draw_menu = |r: &mut crate::Renderer| {
                            // calc slice
                            let slice = ms.slice(viewport_size, overlay_offset, self.item_height);
                            let start_index = slice.start_index;
                            let end_index = slice.end_index;

                            let children_bounds = children_layout.bounds();

                            // draw menu background
                            // let bounds = pad_rectangle(children_bounds, styling.background_expand.into());
                            // println!("cursor: {:?}", view_cursor);
                            // println!("bg_bounds: {:?}", bounds);
                            // println!("color: {:?}\n", styling.background);
                            let menu_quad = renderer::Quad {
                                bounds: pad_rectangle(
                                    children_bounds.intersection(&viewport).unwrap_or_default(),
                                    styling.background_expand.into(),
                                ),
                                border: Border {
                                    radius: styling.menu_border_radius.into(),
                                    width: styling.border_width,
                                    color: styling.border_color,
                                },
                                shadow: Shadow::default(),
                                snap: true,
                            };
                            let menu_color = styling.background;
                            r.fill_quad(menu_quad, menu_color);
                            // draw path hightlight
                            if let (true, Some(active)) = (draw_path || ms.keyboard, ms.index)
                                && let Some(active_layout) = children_layout
                                    .children()
                                    .nth(active.saturating_sub(start_index))
                            {
                                let i = active.saturating_sub(start_index);
                                let mut rad = styling.menu_border_radius;
                                let rad_0 = theme.cosmic().radius_0();
                                if start_index != end_index {
                                    if 0 == i {
                                        rad[2] = rad_0[0];
                                        rad[3] = rad_0[1];
                                    } else if i == end_index - start_index {
                                        rad[0] = rad_0[2];
                                        rad[1] = rad_0[3];
                                    } else {
                                        rad = rad_0;
                                    }
                                }
                                let path_quad = renderer::Quad {
                                    bounds: active_layout
                                        .bounds()
                                        .intersection(&viewport)
                                        .unwrap_or_default(),
                                    border: Border {
                                        radius: rad.into(),
                                        ..Default::default()
                                    },
                                    shadow: Shadow::default(),
                                    snap: true,
                                };

                                r.fill_quad(path_quad, styling.path);
                            }
                            if start_index < menu_roots.len() {
                                // draw item
                                menu_roots[start_index..=end_index]
                                    .iter()
                                    .enumerate()
                                    .zip(children_layout.children())
                                    .for_each(|((i, mt), clo)| {
                                        let t = theme.with_list_item_position(
                                            if start_index == end_index {
                                                Some((Alignment::Center, i))
                                            } else if 0 == i {
                                                Some((Alignment::Start, i))
                                            } else if i == end_index - start_index {
                                                Some((Alignment::End, i))
                                            } else {
                                                None
                                            },
                                        );

                                        // Item buttons paint an opaque base over
                                        // the path quad, so a keyboard selection
                                        // draws its row in the same hovered state
                                        // a pointer would give it.
                                        let item_cursor = if ms.keyboard {
                                            keyboard_item_cursor(
                                                ms.index,
                                                start_index + i,
                                                clo.bounds(),
                                            )
                                        } else {
                                            view_cursor
                                        };
                                        mt.item.draw(
                                            &state.tree.children[active_root[0]].children[mt.index],
                                            r,
                                            &t,
                                            style,
                                            clo,
                                            item_cursor,
                                            &children_layout
                                                .bounds()
                                                .intersection(&viewport)
                                                .unwrap_or_default(),
                                        );
                                    });
                            }
                        };

                        renderer.with_layer(render_bounds, draw_menu);

                        // only the last menu can have a None active index
                        ms.index
                            .map_or(menu_roots, |active| &menu_roots[active].children)
                    },
                );
        });
    }
}
impl<Message: Clone + 'static> overlay::Overlay<Message, crate::Theme, crate::Renderer>
    for Menu<'_, Message>
{
    fn layout(&mut self, renderer: &crate::Renderer, bounds: Size) -> iced_core::layout::Node {
        Menu::layout(
            self,
            renderer,
            Limits::NONE
                .min_width(bounds.width)
                .max_width(bounds.width)
                .min_height(bounds.height)
                .max_height(bounds.height),
        )
    }

    fn update(
        &mut self,
        event: &iced::Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &crate::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
    ) {
        self.update(event, layout, cursor, renderer, clipboard, shell);
    }

    fn operate(
        &mut self,
        layout: Layout<'_>,
        renderer: &crate::Renderer,
        operation: &mut dyn iced_core::widget::Operation,
    ) {
        Menu::operate(self, layout, renderer, operation);
    }

    fn draw(
        &self,
        renderer: &mut crate::Renderer,
        theme: &crate::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
    ) {
        self.draw(renderer, theme, style, layout, cursor);
    }

    fn mouse_interaction(
        &self,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &crate::Renderer,
    ) -> mouse::Interaction {
        Menu::mouse_interaction(self, layout, cursor, renderer)
    }
}

impl<Message: std::clone::Clone + 'static> Widget<Message, crate::Theme, crate::Renderer>
    for Menu<'_, Message>
{
    fn size(&self) -> Size<Length> {
        Size {
            width: Length::Shrink,
            height: Length::Shrink,
        }
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        renderer: &crate::Renderer,
        limits: &iced_core::layout::Limits,
    ) -> iced_core::layout::Node {
        Menu::layout(self, renderer, *limits)
    }

    fn draw(
        &self,
        _tree: &Tree,
        renderer: &mut crate::Renderer,
        theme: &crate::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        Menu::draw(self, renderer, theme, style, layout, cursor);
    }

    fn operate(
        &mut self,
        _tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &crate::Renderer,
        operation: &mut dyn iced_core::widget::Operation,
    ) {
        Menu::operate(self, layout, renderer, operation);
    }

    #[allow(clippy::too_many_lines)]
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &iced::Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &crate::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let new_root = self.update(event, layout, cursor, renderer, clipboard, shell);

        #[cfg(wayland_platform)]
        if matches!(WINDOWING_SYSTEM.get(), Some(WindowingSystem::Wayland))
            && let Some((new_root, new_ms)) = new_root
        {
            use iced_runtime::platform_specific::wayland::CornerRadius;
            use iced_runtime::platform_specific::wayland::popup::{
                SctkPopupSettings, SctkPositioner,
            };

            use crate::surface::action::LiveSettings;
            use crate::theme::THEME;
            let overlay_offset = Point::ORIGIN - viewport.position();

            let overlay_cursor = cursor.position().unwrap_or_default() - overlay_offset;

            let Some((mut menu, popup_id)) = self.tree.inner.with_data_mut(|state| {
                let popup_id = *state
                    .popup_id
                    .entry(self.window_id)
                    .or_insert_with(window::Id::unique);
                let active_roots = state
                    .active_root
                    .get(self.depth)
                    .cloned()
                    .unwrap_or_default();

                let root_bounds_list = layout
                    .children()
                    .next()
                    .unwrap()
                    .children()
                    .map(|lo| lo.bounds())
                    .collect();

                let mut popup_menu = Menu {
                    tree: self.tree.clone(),
                    menu_roots: Cow::Owned(Cow::into_owned(self.menu_roots.clone())),
                    bounds_expand: self.bounds_expand,
                    menu_overlays_parent: false,
                    close_condition: self.close_condition,
                    item_width: self.item_width,
                    item_height: self.item_height,
                    bar_bounds: layout.bounds(),
                    main_offset: self.main_offset,
                    cross_offset: self.cross_offset,
                    root_bounds_list,
                    path_highlight: self.path_highlight,
                    style: Cow::Owned(Cow::into_owned(self.style.clone())),
                    position: Point::new(0., 0.),
                    is_overlay: false,
                    window_id: popup_id,
                    depth: self.depth + 1,
                    on_surface_action: self.on_surface_action.clone(),
                };

                state.active_root.push(new_root);

                Some((popup_menu, popup_id))
            }) else {
                return;
            };
            // XXX we push a new active root manually instead
            init_root_popup_menu(
                &mut menu,
                renderer,
                shell,
                cursor.position().unwrap_or_default(),
                layout.bounds().size(),
                Vector::new(0., 0.),
                layout.bounds(),
                self.main_offset as f32,
            );
            let (anchor_rect, gravity) = self.tree.inner.with_data_mut(|state| {
                (state
                    .menu_states
                    .get(self.depth + 1)
                    .map(|s| s.menu_bounds.parent_bounds)
                    .map_or_else(
                        || {
                            let bounds = layout.bounds();
                            Rectangle {
                                x: bounds.x as i32,
                                y: bounds.y as i32,
                                width: bounds.width as i32,
                                height: bounds.height as i32,
                            }
                        },
                        |r| Rectangle {
                            x: r.x as i32,
                            y: r.y as i32,
                            width: r.width as i32,
                            height: r.height as i32,
                        },
                    ), match (state.horizontal_direction, state.vertical_direction) {
                        (Direction::Positive, Direction::Positive) => cctk::wayland_protocols::xdg::shell::client::xdg_positioner::Gravity::BottomRight,
                        (Direction::Positive, Direction::Negative) => cctk::wayland_protocols::xdg::shell::client::xdg_positioner::Gravity::TopRight,
                        (Direction::Negative, Direction::Positive) => cctk::wayland_protocols::xdg::shell::client::xdg_positioner::Gravity::BottomLeft,
                        (Direction::Negative, Direction::Negative) => cctk::wayland_protocols::xdg::shell::client::xdg_positioner::Gravity::TopLeft,
                    })
            });

            let menu_node = Widget::layout(
                &mut menu,
                &mut Tree::empty(),
                renderer,
                &Limits::NONE.min_width(1.).min_height(1.),
            );

            let popup_size = menu_node.size();
            let mut positioner = SctkPositioner {
                size: Some((
                    popup_size.width.ceil() as u32 + 2,
                    popup_size.height.ceil() as u32 + 2,
                )),
                anchor_rect,
                anchor:
                    cctk::wayland_protocols::xdg::shell::client::xdg_positioner::Anchor::TopRight,
                gravity,
                reactive: true,
                ..Default::default()
            };
            // disable slide_x if it is set in the default
            positioner.constraint_adjustment &= !(1 << 0);
            let parent = self.window_id;

            let t = THEME.lock().unwrap();
            let styling = t.appearance(&crate::theme::menu_bar::MenuBarStyle::Default, false);
            drop(t);
            let rad = styling.menu_border_radius;

            shell.publish((self.on_surface_action.as_ref().unwrap())(
                crate::surface::action::simple_popup(
                    move || LiveSettings {
                        corners: Some(CornerRadius {
                            top_left: rad[0] as u32,
                            top_right: rad[1] as u32,
                            bottom_left: rad[2] as u32,
                            bottom_right: rad[3] as u32,
                        }),
                        ..Default::default()
                    },
                    move || SctkPopupSettings {
                        parent,
                        id: popup_id,
                        positioner: positioner.clone(),
                        parent_size: None,
                        grab: true,
                        takes_keyboard: false,
                        close_with_children: false,
                        input_zone: None,
                    },
                    Some(move || {
                        crate::Element::from(
                            crate::widget::container(menu.clone()).center(Length::Fill),
                        )
                        .map(crate::action::app)
                    }),
                ),
            ));
        }
    }

    fn mouse_interaction(
        &self,
        _tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        renderer: &crate::Renderer,
    ) -> mouse::Interaction {
        Menu::mouse_interaction(self, layout, cursor, renderer)
    }
}

impl<'a, Message> From<Menu<'a, Message>>
    for iced::Element<'a, Message, crate::Theme, crate::Renderer>
where
    Message: std::clone::Clone + 'static,
{
    fn from(value: Menu<'a, Message>) -> Self {
        Self::new(value)
    }
}

fn pad_rectangle(rect: Rectangle, padding: Padding) -> Rectangle {
    Rectangle {
        x: rect.x - padding.left,
        y: rect.y - padding.top,
        width: rect.width + padding.x(),
        height: rect.height + padding.y(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn init_root_menu<Message: Clone>(
    menu: &mut Menu<'_, Message>,
    renderer: &crate::Renderer,
    shell: &mut Shell<'_, Message>,
    overlay_cursor: Point,
    viewport_size: Size,
    overlay_offset: Vector,
    bar_bounds: Rectangle,
    main_offset: f32,
) {
    menu.tree.inner.with_data_mut(|state| {
        if !(state.menu_states.get(menu.depth).is_none()
            && (!menu.is_overlay || bar_bounds.contains(overlay_cursor)))
            || menu.depth > 0
            || !state.open
        {
            return;
        }

        for (i, (&root_bounds, mt)) in menu
            .root_bounds_list
            .iter()
            .zip(menu.menu_roots.iter())
            .enumerate()
        {
            if mt.children.is_empty() {
                continue;
            }

            if root_bounds.contains(overlay_cursor) {
                let view_center = viewport_size.width * 0.5;
                let rb_center = root_bounds.center_x();

                state.horizontal_direction = if menu.is_overlay && rb_center > view_center {
                    Direction::Negative
                } else {
                    Direction::Positive
                };

                let aod = Aod {
                    horizontal: true,
                    vertical: true,
                    horizontal_overlap: true,
                    vertical_overlap: false,
                    horizontal_direction: state.horizontal_direction,
                    vertical_direction: state.vertical_direction,
                    horizontal_offset: 0.0,
                    vertical_offset: main_offset,
                };
                let menu_bounds = MenuBounds::new(
                    mt,
                    renderer,
                    menu.item_width,
                    menu.item_height,
                    viewport_size,
                    overlay_offset,
                    &aod,
                    menu.bounds_expand,
                    root_bounds,
                    &mut state.tree.children[0].children,
                    menu.is_overlay,
                );
                state.active_root.push(i);
                let ms = MenuState {
                    index: None,
                    keyboard: false,
                    scroll_offset: 0.0,
                    menu_bounds,
                };
                state.menu_states.push(ms);
                // Hack to ensure menu opens properly
                shell.invalidate_layout();

                break;
            }
        }
    });
}

#[cfg(wayland_platform)]
pub(super) fn init_root_popup_menu<Message>(
    menu: &mut Menu<'_, Message>,
    renderer: &crate::Renderer,
    shell: &mut Shell<'_, Message>,
    overlay_cursor: Point,
    viewport_size: Size,
    overlay_offset: Vector,
    bar_bounds: Rectangle,
    main_offset: f32,
) where
    Message: std::clone::Clone,
{
    menu.tree.inner.with_data_mut(|state| {
        if !(state.menu_states.get(menu.depth).is_none()
            && (!menu.is_overlay || bar_bounds.contains(overlay_cursor)))
        {
            return;
        }

        let active_roots = &state.active_root[..=menu.depth];

        let mt = active_roots
            .iter()
            .skip(1)
            .fold(&menu.menu_roots[active_roots[0]], |mt, next_active_root| {
                &mt.children[*next_active_root]
            });
        let i = active_roots.last().unwrap();
        let root_bounds = menu.root_bounds_list[*i];

        assert!(!mt.children.is_empty(), "skipping menu with no children");
        let aod = Aod {
            horizontal: true,
            vertical: true,
            horizontal_overlap: true,
            vertical_overlap: false,
            horizontal_direction: state.horizontal_direction,
            vertical_direction: state.vertical_direction,
            horizontal_offset: 0.0,
            vertical_offset: main_offset,
        };
        let menu_bounds = MenuBounds::new(
            mt,
            renderer,
            menu.item_width,
            menu.item_height,
            viewport_size,
            overlay_offset,
            &aod,
            menu.bounds_expand,
            root_bounds,
            // TODO how to select the tree for the popup
            &mut state.tree.children[0].children,
            menu.is_overlay,
        );

        let view_center = viewport_size.width * 0.5;
        let rb_center = root_bounds.center_x();

        state.horizontal_direction = if rb_center > view_center {
            Direction::Negative
        } else {
            Direction::Positive
        };

        let ms = MenuState {
            index: None,
            keyboard: false,
            scroll_offset: 0.0,
            menu_bounds,
        };
        state.menu_states.push(ms);

        // Hack to ensure menu opens properly
        shell.invalidate_layout();
    });
}

/// Keep a keyboard-selected row in the same clipped slice used by draw/hit tests.
fn reveal_keyboard_item(state: &mut MenuState, index: usize, viewport: Size, offset: Vector) {
    let bounds = state.menu_bounds.children_bounds + offset;
    let top = bounds.y.max(0.0);
    let bottom = (bounds.y + bounds.height).min(viewport.height);
    let item_top = bounds.y + state.menu_bounds.child_positions[index] + state.scroll_offset;
    let item_bottom = item_top + state.menu_bounds.child_sizes[index].height;
    if item_top < top {
        state.scroll_offset += top - item_top;
    } else if item_bottom > bottom {
        state.scroll_offset -= item_bottom - bottom;
    }
    state.scroll_offset = state.scroll_offset.clamp(
        (viewport.height - bounds.y - bounds.height).min(0.0),
        (-bounds.y).max(0.0),
    );
}

/// The cursor an item draws with while a menu is under keyboard control: the
/// selected row sees a pointer at its center, and the rest see none, so a
/// resting mouse cannot show a second highlighted row.
pub(crate) fn keyboard_item_cursor(
    selected: Option<usize>,
    index: usize,
    bounds: Rectangle,
) -> Cursor {
    if selected == Some(index) {
        Cursor::Available(bounds.center())
    } else {
        Cursor::Unavailable
    }
}

/// `Some` owns the key; its value reuses the pointer path's submenu result.
fn process_keyboard_events<Message: Clone + 'static>(
    menu: &mut Menu<'_, Message>,
    event: &event::Event,
    renderer: &crate::Renderer,
    shell: &mut Shell<'_, Message>,
    viewport: Size,
    offset: Vector,
) -> Option<Option<(usize, MenuState)>> {
    use iced_core::keyboard::{Event, Key, key::Named};
    let (key, pressed) = match event {
        event::Event::Keyboard(Event::KeyPressed { key, modifiers, .. })
            if modifiers.is_empty() =>
        {
            (key, true)
        }
        event::Event::Keyboard(Event::KeyReleased { key, modifiers, .. })
            if modifiers.is_empty() =>
        {
            (key, false)
        }
        _ => return None,
    };
    let key = match key {
        Key::Named(key) => key,
        // Pinned iced reports Space as Character, including release. It uses
        // the same selected-item activation path as Enter.
        Key::Character(text) if text.as_str() == " " => &Named::Enter,
        _ => return None,
    };
    // An in-window menu leaves Escape to the widget that opened it. A popup
    // menu owns the keyboard while it is open, so it closes itself.
    let dismisses = *key == Named::Escape && !menu.is_overlay;
    if !dismisses
        && !matches!(
            key,
            Named::ArrowDown
                | Named::ArrowUp
                | Named::Home
                | Named::End
                | Named::ArrowRight
                | Named::ArrowLeft
                | Named::Enter
        )
    {
        return None;
    }
    let mut open_at = None;
    let mut child_first = None;
    let handled = menu.tree.inner.with_data_mut(|state| {
        if !state.open || state.menu_states.is_empty() || state.active_root.is_empty() {
            return false;
        }
        if !pressed {
            return true;
        }
        let depth = if menu.is_overlay {
            state.menu_states.len() - 1
        } else {
            menu.depth
        };
        if depth >= state.menu_states.len() || depth >= state.active_root.len() {
            return true;
        }
        if dismisses {
            destroy_popup_chain(menu, state, shell);
            state.reset();
            return true;
        }
        if *key == Named::ArrowLeft {
            if depth > 0 {
                #[cfg(wayland_platform)]
                if !menu.is_overlay
                    && matches!(WINDOWING_SYSTEM.get(), Some(WindowingSystem::Wayland))
                    && let Some(handler) = &menu.on_surface_action
                {
                    state.popup_id.retain(|_, id| *id != menu.window_id);
                    shell.publish(handler(crate::surface::Action::DestroyPopup(
                        menu.window_id,
                    )));
                }
                state.menu_states.truncate(depth);
                state.active_root.truncate(depth);
                state.menu_states[depth - 1].keyboard = true;
            }
            return true;
        }
        let roots = state.active_root[1..=depth].iter().fold(
            &menu.menu_roots[state.active_root[0]].children,
            |roots, index| &roots[*index].children,
        );
        let current = &mut state.menu_states[depth];
        state.pressed = false;
        if matches!(
            key,
            Named::ArrowDown | Named::ArrowUp | Named::Home | Named::End
        ) {
            let len = roots.len();
            if len == 0 {
                return true;
            }
            let reverse = matches!(key, Named::ArrowUp | Named::End);
            let start = match key {
                Named::Home => 0,
                Named::End => len - 1,
                _ if reverse => current.index.map_or(len - 1, |i| (i + len - 1) % len),
                _ => current.index.map_or(0, |i| (i + 1) % len),
            };
            current.index = (0..len)
                .map(|step| {
                    if reverse {
                        (start + len - step) % len
                    } else {
                        (start + step) % len
                    }
                })
                .find(|index| roots[*index].keyboard_selectable());
            current.keyboard = true;
            if let Some(index) = current.index {
                reveal_keyboard_item(current, index, viewport, offset);
            }
        } else if let Some(index) = current.index {
            let item = &roots[index];
            if !item.children.is_empty() {
                reveal_keyboard_item(current, index, viewport, offset);
                let bounds = current.menu_bounds.children_bounds;
                open_at = Some(Point::new(
                    bounds.center_x(),
                    bounds.y
                        + current.menu_bounds.child_positions[index]
                        + current.scroll_offset
                        + current.menu_bounds.child_sizes[index].height / 2.0,
                ));
                child_first = item.children.iter().position(MenuTree::keyboard_selectable);
                // Reuse the existing submenu opener, which opens on a change.
                current.index = None;
            } else if *key != Named::ArrowRight
                && let Some(message) = &item.keyboard_action
            {
                shell.publish(message.with_data(Clone::clone));
                destroy_popup_chain(menu, state, shell);
                state.reset();
            }
        }
        true
    });
    if !handled {
        return None;
    }
    shell.capture_event();
    shell.invalidate_layout();
    shell.request_redraw();
    let cross_offset = menu.cross_offset as f32;
    let mut submenu = open_at.and_then(|point| {
        process_overlay_events(
            menu,
            renderer,
            viewport,
            offset,
            Cursor::Available(point + offset),
            point,
            cross_offset,
            shell,
        )
    });
    if let Some((_, next)) = &mut submenu {
        next.keyboard = true;
        next.index = child_first;
        if let Some(index) = child_first {
            reveal_keyboard_item(next, index, viewport, offset);
        }
        menu.tree.inner.with_data_mut(|state| {
            if let Some(last) = state.menu_states.last_mut() {
                *last = next.clone();
            }
        });
    }
    Some(submenu)
}

/// Asks the application to destroy this popup menu together with the popups
/// of the menus it was opened from, down to the root popup.
fn destroy_popup_chain<Message: Clone>(
    menu: &Menu<'_, Message>,
    state: &MenuBarStateInner,
    shell: &mut Shell<'_, Message>,
) {
    #[cfg(wayland_platform)]
    if matches!(WINDOWING_SYSTEM.get(), Some(WindowingSystem::Wayland))
        && let Some(handler) = &menu.on_surface_action
    {
        let mut root = menu.window_id;
        let mut depth = menu.depth;
        while let Some(parent) = state.popup_id.iter().find(|(_, id)| **id == root) {
            if depth == 0 {
                break;
            }
            root = *parent.0;
            depth -= 1;
        }
        shell.publish(handler(crate::surface::Action::DestroyPopup(root)));
    }
    #[cfg(not(wayland_platform))]
    let _ = (menu, state, shell);
}

#[allow(clippy::too_many_arguments)]
fn process_menu_events<Message: std::clone::Clone>(
    menu: &mut Menu<Message>,
    event: &event::Event,
    view_cursor: Cursor,
    renderer: &crate::Renderer,
    clipboard: &mut dyn Clipboard,
    shell: &mut Shell<'_, Message>,
    overlay_offset: Vector,
) {
    let my_state = &mut menu.tree;
    let menu_roots = match &mut menu.menu_roots {
        Cow::Borrowed(_) => panic!(),
        Cow::Owned(o) => o.as_mut_slice(),
    };
    my_state.inner.with_data_mut(|state| {
        if state.active_root.len() <= menu.depth {
            return;
        }

        let Some(hover) = state.menu_states.last_mut() else {
            return;
        };

        let Some(hover_index) = hover.index else {
            return;
        };

        let mt = state.active_root.iter().skip(1).fold(
            // then use menu states for each open menu
            &mut menu_roots[state.active_root[0]],
            |mt, next_active_root| &mut mt.children[*next_active_root],
        );

        let mt = &mut mt.children[hover_index];
        let tree = &mut state.tree.children[state.active_root[0]].children[mt.index];

        // get layout
        let child_node = hover.layout_single(
            overlay_offset,
            hover.index.expect("missing index within menu state."),
            renderer,
            mt,
            tree,
        );
        let child_layout = Layout::new(&child_node);

        // process only the last widget
        mt.item.update(
            tree,
            event,
            child_layout,
            view_cursor,
            renderer,
            clipboard,
            shell,
            &Rectangle::default(),
        );
    });
}

#[allow(unused_results, clippy::too_many_lines, clippy::too_many_arguments)]
fn process_overlay_events<Message>(
    menu: &mut Menu<Message>,
    renderer: &crate::Renderer,
    viewport_size: Size,
    overlay_offset: Vector,
    view_cursor: Cursor,
    overlay_cursor: Point,
    cross_offset: f32,
    shell: &mut Shell<'_, Message>,
) -> Option<(usize, MenuState)>
where
    Message: std::clone::Clone,
{
    /*
    if no active root || pressed:
        return
    else:
        remove invalid menus // overlay space
        update active item
        if active item is a menu:
            add menu // viewport space
    */
    let mut new_menu_root = None;

    menu.tree.inner.with_data_mut(|state| {

        /* When overlay is running, cursor_position in any widget method will go negative
        but I still want Widget::draw() to react to cursor movement */
        state.view_cursor = view_cursor;

        // * remove invalid menus
        if state.open {
            let mut prev_bounds = std::iter::once(menu.bar_bounds)
                .chain(
                    if menu.is_overlay {
                        state.menu_states[..state.menu_states.len().saturating_sub(1)].iter()
                    } else {
                        state.menu_states[..menu.depth].iter()
                    }
                    .map(|s| s.menu_bounds.children_bounds),
                )
                .collect::<Vec<_>>();

            if menu.is_overlay && menu.close_condition.leave {
                for i in (0..state.menu_states.len()).rev() {
                    let mb = &state.menu_states[i].menu_bounds;

                    if mb.parent_bounds.contains(overlay_cursor)
                        || menu.is_overlay && mb.children_bounds.contains(overlay_cursor)
                        || mb.offset_bounds.contains(overlay_cursor)
                        || (mb.check_bounds.contains(overlay_cursor)
                            && prev_bounds.iter().all(|pvb| !pvb.contains(overlay_cursor)))
                    {
                        break;
                    }
                    prev_bounds.pop();
                    state.active_root.pop();
                    state.menu_states.pop();
                }
            } else if menu.is_overlay {
                for i in (0..state.menu_states.len()).rev() {
                    let mb = &state.menu_states[i].menu_bounds;

                    if mb.parent_bounds.contains(overlay_cursor)
                        || mb.children_bounds.contains(overlay_cursor)
                        || prev_bounds.iter().all(|pvb| !pvb.contains(overlay_cursor))
                    {
                        break;
                    }
                    prev_bounds.pop();
                    state.active_root.pop();
                    state.menu_states.pop();
                }
            }
        }

        // * update active item
        let menu_states_len = state.menu_states.len();

        let Some(last_menu_state) = state.menu_states.get_mut(if menu.is_overlay {
            menu_states_len.saturating_sub(1)
        } else {
            menu.depth
        }) else {
            if menu.is_overlay {
                // no menus left
                // TODO do we want to avoid this for popups?
                // state.active_root.remove(menu.depth);

                // keep state.open when the cursor is still inside the menu bar
                // this allows the overlay to keep drawing when the cursor is
                // moving aroung the menu bar
                if !menu.bar_bounds.contains(overlay_cursor) {
                    state.open = false;
                }
            }
            shell.capture_event();
            return new_menu_root;
        };

        let last_menu_bounds = &last_menu_state.menu_bounds;
        let last_parent_bounds = last_menu_bounds.parent_bounds;
        let last_children_bounds = last_menu_bounds.children_bounds;

        if (menu.is_overlay && !menu.menu_overlays_parent && last_parent_bounds.contains(overlay_cursor))
        // cursor is in the parent part
        || menu.is_overlay && !last_children_bounds.contains(overlay_cursor)
        // cursor is outside
        {

            if last_menu_state.index.take().is_some() {
                shell.request_redraw();
            }
            shell.capture_event();
            return new_menu_root;
        }

        // calc new index
        let height_diff = (overlay_cursor.y
            - (last_children_bounds.y + last_menu_state.scroll_offset))
            .clamp(0.0, last_children_bounds.height - 0.001);

        let active_root = if menu.is_overlay {
            &state.active_root
        } else {
            &state.active_root[..=menu.depth]
        };

        if state.pressed {
            return new_menu_root;
        }
        let roots = active_root.iter().skip(1).fold(
            &menu.menu_roots[active_root[0]].children,
            |mt, next_active_root| &mt[*next_active_root].children,
        );
        let tree = &mut state.tree.children[active_root[0]].children;

        let active_menu: &Vec<MenuTree<Message>> = roots;
        let new_index = match menu.item_height {
            ItemHeight::Uniform(u) => (height_diff / f32::from(u)).floor() as usize,
            ItemHeight::Static(_) | ItemHeight::Dynamic(_) => {
                let max_index = active_menu.len() - 1;
                search_bound(
                    0,
                    0,
                    max_index,
                    height_diff,
                    &last_menu_bounds.child_positions,
                    &last_menu_bounds.child_sizes,
                )
            }
        };

        let remove = last_menu_state
            .index
            .as_ref()
            .is_some_and(|i| *i != new_index && !active_menu[*i].children.is_empty());

        #[cfg(wayland_platform)]
        if matches!(WINDOWING_SYSTEM.get(), Some(WindowingSystem::Wayland)) && remove {
            if let Some(id) = state.popup_id.remove(&menu.window_id) {
                state.active_root.truncate(menu.depth + 1);
                shell.publish((menu.on_surface_action.as_ref().unwrap())({
                    crate::surface::action::destroy_popup(id)
                }));
            }
        }
        let item = &active_menu[new_index];
        // set new index
        last_menu_state.keyboard = false;
        let old_index = last_menu_state.index.replace(new_index);

        if old_index != Some(new_index) {
            shell.request_redraw();
        }

        // get new active item
        // * add new menu if the new item is a menu
        // cagents: the last menu of an overlay has no submenu open, though the
        // arrow keys can have left its folder the active row.
        if !item.children.is_empty() && (menu.is_overlay || old_index != Some(new_index)) {
            let item_position = Point::new(
                0.0,
                last_menu_bounds.child_positions[new_index] + last_menu_state.scroll_offset,
            );
            let item_size = last_menu_bounds.child_sizes[new_index];

            // overlay space item bounds
            let item_bounds = Rectangle::new(item_position, item_size)
                + (last_menu_bounds.children_bounds.position() - Point::ORIGIN);

            let aod = Aod {
                horizontal: true,
                vertical: true,
                horizontal_overlap: false,
                vertical_overlap: true,
                horizontal_direction: state.horizontal_direction,
                vertical_direction: state.vertical_direction,
                horizontal_offset: cross_offset,
                vertical_offset: 0.0,
            };
            let ms = MenuState {
                index: None,
                keyboard: false,
                scroll_offset: 0.0,
                menu_bounds: MenuBounds::new(
                    item,
                    renderer,
                    menu.item_width,
                    menu.item_height,
                    viewport_size,
                    overlay_offset,
                    &aod,
                    menu.bounds_expand,
                    item_bounds,
                    tree,
                    menu.is_overlay,
                ),
            };

            new_menu_root = Some((new_index, ms.clone()));
            if menu.is_overlay {
                state.active_root.push(new_index);
            } else {
                state.menu_states.truncate(menu.depth + 1);
            }
            state.menu_states.push(ms);
        } else if !menu.is_overlay && remove {
            state.menu_states.truncate(menu.depth + 1);
        }

        shell.capture_event();
        new_menu_root
    })
}

fn process_scroll_events<Message>(
    menu: &mut Menu<'_, Message>,
    shell: &mut Shell<'_, Message>,
    delta: mouse::ScrollDelta,
    overlay_cursor: Point,
    viewport_size: Size,
    overlay_offset: Vector,
) where
    Message: Clone,
{
    use event::Status::{Captured, Ignored};
    use mouse::ScrollDelta;

    menu.tree.inner.with_data_mut(|state| {
        let delta_y = match delta {
            ScrollDelta::Lines { y, .. } => y * 60.0,
            ScrollDelta::Pixels { y, .. } => y,
        };

        let calc_offset_bounds = |menu_state: &MenuState, viewport_size: Size| -> (f32, f32) {
            // viewport space children bounds
            let children_bounds = menu_state.menu_bounds.children_bounds + overlay_offset;

            let max_offset = (0.0 - children_bounds.y).max(0.0);
            let min_offset =
                (viewport_size.height - (children_bounds.y + children_bounds.height)).min(0.0);
            (max_offset, min_offset)
        };

        // update
        if state.menu_states.is_empty() {
            return;
        } else if state.menu_states.len() == 1 {
            let last_ms = &mut state.menu_states[0];

            if last_ms.index.is_none() {
                return;
            }

            let (max_offset, min_offset) = calc_offset_bounds(last_ms, viewport_size);
            last_ms.scroll_offset = (last_ms.scroll_offset + delta_y).clamp(min_offset, max_offset);
        } else {
            // >= 2
            let max_index = state.menu_states.len() - 1;
            let last_two = &mut state.menu_states[max_index - 1..=max_index];

            if last_two[1].index.is_some() {
                // scroll the last one
                let (max_offset, min_offset) = calc_offset_bounds(&last_two[1], viewport_size);
                last_two[1].scroll_offset =
                    (last_two[1].scroll_offset + delta_y).clamp(min_offset, max_offset);
            } else {
                if !last_two[0]
                    .menu_bounds
                    .children_bounds
                    .contains(overlay_cursor)
                {
                    shell.capture_event();
                    return;
                }

                // scroll the second last one
                let (max_offset, min_offset) = calc_offset_bounds(&last_two[0], viewport_size);
                let scroll_offset =
                    (last_two[0].scroll_offset + delta_y).clamp(min_offset, max_offset);
                let clamped_delta_y = scroll_offset - last_two[0].scroll_offset;
                last_two[0].scroll_offset = scroll_offset;

                // update the bounds of the last one
                last_two[1].menu_bounds.parent_bounds.y += clamped_delta_y;
                last_two[1].menu_bounds.children_bounds.y += clamped_delta_y;
                last_two[1].menu_bounds.check_bounds.y += clamped_delta_y;
            }
        }
        shell.capture_event();
        shell.invalidate_layout();
        shell.request_redraw();
    });
}

#[allow(clippy::pedantic)]
/// Returns (children_size, child_positions, child_sizes)
fn get_children_layout<Message>(
    menu_tree: &MenuTree<Message>,
    renderer: &crate::Renderer,
    item_width: ItemWidth,
    item_height: ItemHeight,
    tree: &mut [Tree],
) -> (Size, Vec<f32>, Vec<Size>) {
    let width = match item_width {
        ItemWidth::Uniform(u) => f32::from(u),
        ItemWidth::Static(s) => f32::from(menu_tree.width.unwrap_or(s)),
    };

    let child_sizes: Vec<Size> = match item_height {
        ItemHeight::Uniform(u) => {
            let count = menu_tree.children.len();
            vec![Size::new(width, f32::from(u)); count]
        }
        ItemHeight::Static(s) => menu_tree
            .children
            .iter()
            .map(|mt| Size::new(width, f32::from(mt.height.unwrap_or(s))))
            .collect(),
        ItemHeight::Dynamic(d) => menu_tree
            .children
            .iter()
            .map(|mt| {
                mt.item
                    .element
                    .with_data_mut(|w| match w.as_widget_mut().size().height {
                        Length::Fixed(f) => Size::new(width, f),
                        Length::Shrink => {
                            let l_height = w
                                .as_widget_mut()
                                .layout(
                                    &mut tree[mt.index],
                                    renderer,
                                    &Limits::new(Size::ZERO, Size::new(width, f32::MAX)),
                                )
                                .size()
                                .height;

                            let height = if (f32::MAX - l_height) < 0.001 {
                                f32::from(d)
                            } else {
                                l_height
                            };

                            Size::new(width, height)
                        }
                        _ => mt.height.map_or_else(
                            || Size::new(width, f32::from(d)),
                            |h| Size::new(width, f32::from(h)),
                        ),
                    })
            })
            .collect(),
    };

    let max_index = menu_tree.children.len().saturating_sub(1);
    let child_positions: Vec<f32> = std::iter::once(0.0)
        .chain(child_sizes[0..max_index].iter().scan(0.0, |acc, x| {
            *acc += x.height;
            Some(*acc)
        }))
        .collect();

    let height = child_sizes.iter().fold(0.0, |acc, x| acc + x.height);

    (Size::new(width, height), child_positions, child_sizes)
}

fn search_bound(
    default: usize,
    default_left: usize,
    default_right: usize,
    bound: f32,
    positions: &[f32],
    sizes: &[Size],
) -> usize {
    // binary search
    let mut left = default_left;
    let mut right = default_right;

    let mut index = default;
    while left != right {
        let m = ((left + right) / 2) + 1;
        if positions[m] > bound {
            right = m - 1;
        } else {
            left = m;
        }
    }
    // let height = f32::from(menu_tree.children[left].height.unwrap_or(default_height));
    let height = sizes[left].height;
    if positions[left] + height > bound {
        index = left;
    }
    index
}

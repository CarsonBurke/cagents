//! Transparent native menu surface with a faithful widget-state tree.
//!
//! In pinned libcosmic caec74c, `ContextMenu::children` includes an unused
//! legacy menu subtree, but `ContextMenu::diff` retains only the content child.
//! Menus actually reconcile their items in `LocalState.menu_bar_state.inner`.
//! Declare the real stateless Space child here from the first frame, and leave
//! event handling, menu reconciliation and overlays to the native widget.
//!
//! The native widget's whole state therefore lives one level down, under a node
//! of ours that remembers how many items the menu had. See [`MenuSurface::diff`]
//! for why that indirection is load-bearing.

use super::*;
use crate::ui_controls::{accessible_bounds::place, listbox::option_id};
use iced_accessibility::{
    A11yId, A11yNode, A11yTree, IdEq,
    accesskit::{Action, HasPopup, Node, Rect, Role},
};
use std::hash::{DefaultHasher, Hash, Hasher};

pub(super) fn surface<'a, Message: Clone + 'static>(
    subject: impl Hash,
    menu: Vec<widget::menu::Tree<Message>>,
) -> Element<'a, Message> {
    let shape = MenuShape::of(&menu);
    Element::new(MenuSurface {
        native: widget::context_menu(
            cosmic::iced::widget::Space::new()
                .width(Length::Fill)
                .height(Length::Fill),
            Some(menu),
        ),
        shape,
        subject: subject_key(subject),
        builder: None,
        footprint: layout::Node::new(Size::ZERO),
    })
}

pub(super) fn lazy_surface<'a, Message: Clone + 'static>(
    subject: impl Hash,
    builder: impl Fn() -> Vec<widget::menu::Tree<Message>> + 'a,
) -> Element<'a, Message> {
    Element::new(built_on_opening(subject, builder))
}

pub(super) fn built_on_opening<'a, Message: Clone + 'static>(
    subject: impl Hash,
    builder: impl Fn() -> Vec<widget::menu::Tree<Message>> + 'a,
) -> MenuSurface<'a, Message> {
    MenuSurface {
        native: widget::context_menu(
            cosmic::iced::widget::Space::new()
                .width(Length::Fill)
                .height(Length::Fill),
            Some(Vec::new()),
        ),
        shape: MenuShape::of::<Message>(&[]),
        subject: subject_key(subject),
        builder: Some(Box::new(builder)),
        footprint: layout::Node::new(Size::ZERO),
    }
}

fn subject_key(subject: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    subject.hash(&mut hasher);
    hasher.finish()
}

/// What the geometry of a menu depends on.
///
/// Native `MenuState` stores positions and sizes for each open list. A changed
/// item count, in the menu or in one inside it, or a changed preferred label
/// width invalidates that retained geometry.
#[derive(Clone, PartialEq)]
struct MenuShape {
    items: usize,
    width: u16,
    /// How many items each item's own menu holds, depth first.
    submenus: Vec<usize>,
}

impl MenuShape {
    fn of<Message: Clone + 'static>(menu: &[widget::menu::Tree<Message>]) -> Self {
        let mut submenus = Vec::new();
        for item in menu {
            item.child_counts(&mut submenus);
        }
        Self {
            items: menu.len(),
            width: menu
                .iter()
                .map(widget::menu::Tree::preferred_width)
                .max()
                .unwrap_or(240),
            submenus,
        }
    }
}

/// The shape used when the native widget last measured this menu.
///
/// Keep the click in window space as well, to size the popup's anchor.
struct MenuItems {
    shape: MenuShape,
    /// What the menu is about, as [`super::context_menu`] was told.
    subject: u64,
    anchor: Point,
    open: bool,
    /// What the runtime last moved this surface's overlay by: minus every
    /// scroll offset above it.
    translation: Vector,
    /// Whether Escape closed the menu from its overlay, which sees the key
    /// before anything in the window but can't reach the native state.
    escaped: bool,
}

pub(super) struct MenuSurface<'a, Message> {
    native: widget::ContextMenu<'a, Message>,
    shape: MenuShape,
    subject: u64,
    builder: Option<Box<dyn Fn() -> Vec<widget::menu::Tree<Message>> + 'a>>,
    footprint: layout::Node,
}

impl<Message: Clone + 'static> MenuSurface<'_, Message> {
    fn build_menu(&mut self) {
        if let Some(builder) = &self.builder {
            let menu = builder();
            self.shape = MenuShape::of(&menu);
            self.native = widget::context_menu(
                cosmic::iced::widget::Space::new()
                    .width(Length::Fill)
                    .height(Length::Fill),
                Some(menu),
            );
        }
    }
    /// Whether the menu would have anything in it now.
    pub(super) fn offers(&self) -> bool {
        self.builder
            .as_ref()
            .is_none_or(|builder| !builder().is_empty())
    }
    /// Whether the native menu is open, from the native state itself.
    ///
    /// `LocalState` is private to libcosmic, but its `overlay` returns a menu
    /// exactly when that state is open, and building one has no side effects.
    pub(super) fn menu_open(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        viewport: &Rectangle,
    ) -> bool {
        if self.builder.is_some() && self.shape.items == 0 {
            return false;
        }
        let footprint = layout::Node::new(Size::ZERO);
        self.native
            .overlay(
                &mut tree.children[0],
                Layout::new(&footprint),
                renderer,
                viewport,
                Vector::ZERO,
            )
            .is_some()
    }
    /// Closes the menu if Escape did so in its overlay.
    fn close_escaped(&self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<MenuItems>();
        if std::mem::take(&mut state.escaped) {
            state.open = false;
            tree.children = vec![self.native_tree()];
        }
    }
    /// The native widget's own tree, as `ContextMenu::diff` leaves it.
    ///
    /// `ContextMenu::children` also declares the legacy menu subtree, which the
    /// very first `diff` truncates away after cloning every menu item into it,
    /// so build the surviving shape directly instead.
    fn native_tree(&self) -> Tree {
        Tree {
            id: None,
            tag: self.native.tag(),
            state: self.native.state(),
            // The only content is Space, whose native tree is stateless and empty.
            children: vec![Tree::empty()],
            isolated_named: false,
        }
    }
}

impl<Message: Clone + 'static> Widget<Message, Theme, Renderer> for MenuSurface<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<MenuItems>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(MenuItems {
            shape: self.shape.clone(),
            subject: self.subject,
            anchor: Point::ORIGIN,
            open: false,
            translation: Vector::ZERO,
            escaped: false,
        })
    }

    fn children(&self) -> Vec<Tree> {
        vec![self.native_tree()]
    }

    fn diff(&mut self, tree: &mut Tree) {
        // A list matched by position can hand this state to another row. A menu
        // open on the first would then act on the second, so it closes.
        let measured = tree.state.downcast_mut::<MenuItems>();
        let moved = measured.subject != self.subject;
        measured.subject = self.subject;
        // A closed menu is built as it opens, so it costs a rebuild nothing.
        if measured.open && !moved {
            self.build_menu();
        }
        // An open menu measures its items once, at the click that opens it, and
        // then keeps that geometry in the state its overlay reads every frame.
        // The roots the overlay walks are this frame's, though: `ContextMenu::
        // diff` reconciles the item widget trees against them and the overlay
        // clones them. A row whose menu gains or loses an item while it is open
        // therefore hands the overlay a list of a different length than the
        // geometry describing it, and the overlay indexes one by the other.
        //
        // Holding the native state in a child makes that unrepresentable rather
        // than merely unlikely: the item count the geometry was measured for is
        // recorded beside that child, and a count that no longer matches
        // discards the geometry and the roots together, leaving a closed menu
        // and nothing stale to read. Reconciling the retained geometry in place
        // is not ours to do, since the native `LocalState` is opaque to us, and
        // an open menu that silently restructures under the pointer is a
        // mis-click waiting to happen either way.
        let measured = tree.state.downcast_mut::<MenuItems>();
        let remeasured = measured.shape != self.shape;
        if remeasured {
            measured.shape = self.shape.clone();
        }
        if remeasured || moved || tree.children.is_empty() {
            measured.open = false;
            tree.children = vec![self.native_tree()];
        }
        let native: &mut dyn Widget<Message, Theme, Renderer> = &mut self.native;
        tree.children[0].diff(native);
    }

    fn size(&self) -> Size<Length> {
        self.native.size()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.native.layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        _renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        // Asked before the next event reaches it, a menu Escape closed is no
        // longer in anyone's way.
        self.close_escaped(tree);
        // A surface that took the keyboard over the open menu, such as the
        // command palette, closes it, as the press it would take outside it
        // would; the menu has no message of its own to close with.
        if !tree.state.downcast_ref::<MenuItems>().open {
            return;
        }
        let mut raised = Raised::default();
        raised.offer(layout.bounds(), None, operation);
        if raised.take() {
            tree.state.downcast_mut::<MenuItems>().open = false;
            tree.children = vec![self.native_tree()];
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
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        self.close_escaped(tree);
        // Native MenuBounds remembers its opening window. After a resize its
        // cached position can be outside the new window even though this
        // frame's viewport is smaller. Dismiss that geometry; a fresh opening
        // measures and clamps against the new window instead of moving an
        // already open action under the pointer.
        if matches!(event, Event::Window(window::Event::Resized(_)))
            && tree.state.downcast_ref::<MenuItems>().open
        {
            tree.state.downcast_mut::<MenuItems>().open = false;
            tree.children = vec![self.native_tree()];
            shell.invalidate_layout();
            shell.request_redraw();
        }
        // An action or a press outside closes the native menu without a word.
        if tree.state.downcast_ref::<MenuItems>().open && !self.menu_open(tree, renderer, viewport)
        {
            tree.state.downcast_mut::<MenuItems>().open = false;
        }
        // An assistive technology chose an item, which has no place in the
        // widget tree of its own to be told. A folder is the overlay's to open.
        if let Event::A11y(id, request) = event
            && request.action == Action::Click
            && tree.state.downcast_ref::<MenuItems>().open
        {
            let chosen = self
                .native
                .open_menus(&tree.children[0])
                .iter()
                .enumerate()
                .find_map(|(depth, menu)| {
                    menu.items
                        .iter()
                        .find(|item| {
                            item.enabled
                                && !item.folder
                                && IdEq::eq(id, &item_id(depth, item.index))
                        })
                        .map(|item| (depth, item.index))
                });
            if let Some((depth, index)) = chosen
                && let Some(message) = self.native.activation(&tree.children[0], depth, index)
            {
                tree.state.downcast_mut::<MenuItems>().open = false;
                tree.children = vec![self.native_tree()];
                shell.publish(message);
                shell.capture_event();
                shell.invalidate_layout();
                shell.request_redraw();
                return;
            }
        }
        // A freshly mounted row may be right-clicked before a view diff. The
        // native widget initializes its *real* menu item tree only in diff(),
        // not in state()/children(); opening first otherwise leaves an empty
        // tree for the overlay. Reconcile at the opening boundary as well.
        let opening = matches!(
            event,
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right))
                | Event::Touch(cosmic::iced::touch::Event::FingerLifted { .. })
        ) && layout
            .bounds()
            .intersection(viewport)
            .is_some_and(|bounds| cursor.is_over(bounds));
        if opening {
            // Built for what the press before this may have selected.
            if self.builder.is_some() {
                self.build_menu();
                tree.state.downcast_mut::<MenuItems>().shape = self.shape.clone();
                tree.children = vec![self.native_tree()];
            }
            self.native.diff(&mut tree.children[0]);
        }
        // The native widget closes an open menu on Escape but leaves the key
        // uncaptured, so the dialog or pane beneath would also take it as its
        // own Escape. The menu is what Escape dismisses; claim it for the menu.
        //
        // Ask the native widget whether its menu is open *now*, rather than
        // remembering what the last `overlay` call saw. A menu also closes
        // without any later `overlay` call, for instance when its item opens
        // a modal dialog, which then hides every other overlay; a remembered
        // flag would stay set and swallow the dialog's first Escape.
        let dismissing = matches!(
            event,
            Event::Keyboard(cosmic::iced::keyboard::Event::KeyPressed {
                key: cosmic::iced::keyboard::Key::Named(cosmic::iced::keyboard::key::Named::Escape),
                ..
            })
        ) && self.menu_open(tree, renderer, viewport);
        // The native widget records the anchor it opens at from this cursor,
        // and the runtime drives the overlay it returns in window space. A
        // scrollable, though, hands its content an untranslated layout and a
        // cursor moved into content space, and the two spaces disagree by the
        // scroll offset. Hand the native widget the window-space view of the
        // same row, so that its anchor means to the overlay what the overlay
        // takes it to mean: its menu initializes, paints and hits in one
        // space, and keeps measuring its side, its slice and its own
        // scrolling against the window the pointer is in. Its content here is
        // a `Space`, so a childless node standing in for the row is all the
        // native widget needs.
        //
        // The offset has to come from the layout metadata: the only other
        // place the runtime states it is `overlay`'s translation, and by then
        // the anchor is already recorded. That rests on the invariant
        // `virtual_offset == -translation`, which the scrollable maintains,
        // and on every widget between it and this one *re-applying* the
        // offset to the layout it hands down. Reading it is not enough, and
        // `Layout::children` resets it to zero, so a wrapper that translates
        // an overlay without re-applying the offset would silently anchor
        // that one menu in content space again.
        let scroll = layout.virtual_offset();
        if opening {
            tree.state.downcast_mut::<MenuItems>().anchor =
                cursor.position().unwrap_or_default() - scroll;
        }
        let row = layout.bounds();
        let anchor = layout::Node::new(row.size()).move_to(row.position() - scroll);
        self.native.update(
            &mut tree.children[0],
            event,
            Layout::new(&anchor),
            cursor - scroll,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        if opening {
            tree.state.downcast_mut::<MenuItems>().open = true;
            shell.invalidate_layout();
            shell.request_redraw();
        }
        if dismissing {
            // Now, not at the next event: a second Escape is asked about
            // before it reaches this widget.
            tree.state.downcast_mut::<MenuItems>().open = false;
            shell.capture_event();
            shell.request_redraw();
        }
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
        self.native.draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    /// The open menu as assistive technologies read it. The window reads only
    /// what its widgets say, never an overlay, so the widget that opens the
    /// menu says it. The menu holds the reader's focus and names the
    /// highlighted item, as a [`held_menu`](crate::ui_controls::listbox::held_menu)
    /// does, while widget focus stays where it was to be returned to.
    fn a11y_nodes(&self, layout: Layout<'_>, tree: &Tree, _cursor: mouse::Cursor) -> A11yTree {
        let state = tree.state.downcast_ref::<MenuItems>();
        if !state.open || state.escaped {
            return A11yTree::default();
        }
        let mut menu = menu_nodes(self.native.open_menus(&tree.children[0]));
        // The menu is laid out in the window, but some ancestors, such as the
        // sidebar's list and the pane strip, move what is in them by their own
        // scroll offset, having taken it off the one this layout carries. Add
        // that part back for them to remove, as COSMIC's popover does.
        place(&mut menu, state.translation + layout.virtual_offset(), None);
        menu
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        _layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, Renderer>> {
        self.close_escaped(tree);
        tree.state.downcast_mut::<MenuItems>().translation = translation;
        if self.builder.is_some() && self.shape.items == 0 {
            return None;
        }
        // The anchor is already a window-space point, which is the space the
        // runtime drives overlays in, so the native menu needs no translation:
        // it derives one offset for its layout and the opposite one for its
        // hit tests, and the two only agree at none at all.
        // COSMIC uses the content bounds as the popup's parent footprint,
        // moved to the click. A full-width file row therefore adds its width
        // to a leftward popup, placing its right edge beyond the window.
        // Supply the preferred popup footprint instead. Its capped menu width
        // lets overlapping placement align either the left or right edges.
        // Shortening this footprint near the right edge makes both choices
        // keep the popup inside the window, including clicks near its center
        // where neither side of a point anchor has enough room.
        let anchor = tree.state.downcast_ref::<MenuItems>().anchor;
        let menu_width = f32::from(self.shape.width).min(viewport.width);
        // A scrollable may supply only its clipped viewport. Its right edge
        // is in window space just like the anchor; its width alone is not.
        let right = viewport.x + viewport.width;
        let left = anchor.x.clamp(0.0, (right - menu_width).max(0.0));
        // Keep the anchor nonempty for native containment checks, but below
        // one pixel high so its integer vertical offset rounds to zero. That
        // lets an upward menu end before the click, even at the bottom edge.
        self.footprint = layout::Node::new(Size::new(
            (left + menu_width - anchor.x).max(f32::EPSILON),
            0.5,
        ));
        let menus = self.native.open_menus(&tree.children[0]);
        let submenu = menus.len() > 1;
        let folders = menus
            .iter()
            .enumerate()
            .flat_map(|(depth, menu)| {
                menu.items
                    .iter()
                    .filter(|item| item.folder && item.enabled)
                    .map(move |item| (item_id(depth, item.index), item.bounds.center()))
            })
            .collect();
        let native = self.native.overlay(
            &mut tree.children[0],
            Layout::new(&self.footprint),
            renderer,
            viewport,
            Vector::ZERO,
        );
        if native.is_none() {
            let measured = tree.state.downcast_mut::<MenuItems>();
            measured.open = false;
            if self.builder.is_some() {
                measured.shape.items = 0;
                self.shape.items = 0;
            }
        }
        let escaped = &mut tree.state.downcast_mut::<MenuItems>().escaped;
        native.map(|inner| {
            overlay::Element::new(Box::new(PointerAwareMenu {
                inner,
                anchor,
                folders,
                submenu,
                escaped,
            }))
        })
    }
}

/// One such menu is open at a time, so a row's place names it.
fn item_id(depth: usize, index: usize) -> Id {
    option_id(format!("context-menu.{depth}.{index}"))
}

/// `menus`, each a submenu of the highlighted item in the one before it.
fn menu_nodes(menus: Vec<widget::context_menu::OpenMenu>) -> A11yTree {
    let bounds = |bounds: Rectangle| {
        Rect::new(
            f64::from(bounds.x),
            f64::from(bounds.y),
            f64::from(bounds.x + bounds.width),
            f64::from(bounds.y + bounds.height),
        )
    };
    let active = menus.iter().enumerate().rev().find_map(|(depth, menu)| {
        let item = menu.items.iter().find(|item| item.highlighted)?;
        Some(item_id(depth, item.index))
    });
    let mut submenu = None;
    for (depth, menu) in menus.into_iter().enumerate().rev() {
        let items = A11yTree::join(menu.items.into_iter().map(|item| {
            let mut node = Node::new(match item.checked {
                Some(_) => Role::MenuItemCheckBox,
                None => Role::MenuItem,
            });
            node.set_label(item.name.as_ref());
            if let Some(checked) = item.checked {
                node.set_toggled(checked.into());
            }
            if item.enabled {
                node.add_action(Action::Click);
            } else {
                node.set_disabled();
            }
            node.set_bounds(bounds(item.bounds));
            let opened = item.highlighted.then(|| submenu.take()).flatten();
            if item.folder {
                node.set_has_popup(HasPopup::Menu);
                node.set_expanded(opened.is_some());
            }
            let node = A11yNode::new(node, item_id(depth, item.index));
            A11yTree::node_with_child_tree(node, opened.unwrap_or_default())
        }));
        let mut node = Node::new(Role::Menu);
        node.set_bounds(bounds(menu.bounds));
        if depth == 0 {
            node.set_label("Context menu");
            node.set_modal();
            if let Some(active) = &active {
                node.set_active_descendant(A11yId::from(active.clone()).into());
            }
        }
        let node = A11yNode::new(node, option_id(format!("context-menu.{depth}")));
        submenu = Some(A11yTree::node_with_child_tree(node, items));
    }
    submenu.unwrap_or_default()
}

/// COSMIC dispatches presses only to its last hovered item. Wayland can update
/// the cursor on surface entry without a CursorMoved event, so derive that
/// item from the actual press position instead of requiring prior motion.
struct PointerAwareMenu<'a, Message> {
    inner: overlay::Element<'a, Message, Theme, Renderer>,
    anchor: Point,
    /// The folders shown, and where each is.
    folders: Vec<(Id, Point)>,
    /// Whether a submenu is open, which Escape closes first.
    submenu: bool,
    escaped: &'a mut bool,
}
impl<Message> overlay::Overlay<Message, Theme, Renderer> for PointerAwareMenu<'_, Message> {
    fn layout(&mut self, renderer: &Renderer, bounds: Size) -> layout::Node {
        self.inner.as_overlay_mut().layout(renderer, bounds)
    }
    fn update(
        &mut self,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
    ) {
        use cosmic::iced::keyboard;
        // What comes with the Escape that closed the menu is no longer its.
        if *self.escaped {
            return;
        }
        // Escape closes the innermost menu, before anything behind it, such as
        // a message box beside the menu's row, can take the key for its own.
        let restated;
        let mut event = event;
        if let Event::Keyboard(pressed) = event
            && crate::ui_controls::is_escape(pressed)
            && let keyboard::Event::KeyPressed {
                physical_key,
                location,
                repeat,
                ..
            } = pressed
        {
            if *repeat || !self.submenu {
                // Held down, it closes no more than the menu it was pressed on.
                *self.escaped = !*repeat;
                super::note_menu_key(event);
                shell.capture_event();
                shell.request_redraw();
                return;
            }
            // As Left does, which the native menu answers by itself.
            let left = keyboard::Key::Named(keyboard::key::Named::ArrowLeft);
            restated = Event::Keyboard(keyboard::Event::KeyPressed {
                key: left.clone(),
                modified_key: left,
                physical_key: *physical_key,
                location: *location,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            });
            event = &restated;
        }
        // The menu takes its presses before the window can note them.
        if matches!(
            event,
            Event::Mouse(mouse::Event::ButtonPressed(_))
                | Event::Touch(cosmic::iced::touch::Event::FingerPressed { .. })
        ) {
            super::note_pointer_press();
        }
        // Touch coordinates belong to the finger, independently of the last
        // mouse position. Native menu buttons use this cursor for hit tests.
        let cursor = match event {
            Event::Touch(
                cosmic::iced::touch::Event::FingerPressed { position, .. }
                | cosmic::iced::touch::Event::FingerMoved { position, .. }
                | cosmic::iced::touch::Event::FingerLifted { position, .. }
                | cosmic::iced::touch::Event::FingerLost { position, .. },
            ) => mouse::Cursor::Available(*position),
            _ => cursor,
        };
        let press = match event {
            Event::Mouse(
                mouse::Event::ButtonPressed(mouse::Button::Left)
                | mouse::Event::WheelScrolled { .. },
            ) => cursor.position(),
            Event::Touch(cosmic::iced::touch::Event::FingerPressed { position, .. }) => {
                Some(*position)
            }
            // A folder an assistive technology chose opens as under a pointer.
            Event::A11y(id, request) if request.action == Action::Click => self
                .folders
                .iter()
                .find(|(folder, _)| IdEq::eq(folder, id))
                .map(|(_, at)| *at),
            _ => None,
        };
        let mut messages = Vec::new();
        let mut motion = Shell::new(&mut messages);
        // Native menus measure only on their first update, while the cursor
        // is still inside the parent anchor. Motion can arrive before the
        // opening redraw, so initialize at the retained click before passing
        // that motion on. Once measured, the overlay has a menu child and
        // subsequent updates preserve its normal hover and scrolling state.
        if layout.children().next().is_none() {
            self.inner.as_overlay_mut().update(
                &Event::Mouse(mouse::Event::CursorMoved {
                    position: self.anchor,
                }),
                layout,
                mouse::Cursor::Available(self.anchor),
                renderer,
                clipboard,
                &mut motion,
            );
        }
        if let Some(position) = press {
            self.inner.as_overlay_mut().update(
                &Event::Mouse(mouse::Event::CursorMoved { position }),
                layout,
                mouse::Cursor::Available(position),
                renderer,
                clipboard,
                &mut motion,
            );
        }
        // Merge afterwards: motion's capture must not make the item's button
        // skip the real press. Preserve any submenu layout/redraw requests.
        self.inner
            .as_overlay_mut()
            .update(event, layout, cursor, renderer, clipboard, shell);
        if matches!(event, Event::Keyboard(_)) {
            // A key came before the menu's first frame. Measuring it for that
            // frame captures its own motion, which says nothing of the key.
            if motion.is_layout_invalid() {
                shell.invalidate_layout();
            }
            shell.request_redraw_at(motion.redraw_request());
        } else {
            shell.merge(motion, std::convert::identity);
        }
        // A key no item answers stops here rather than typing into what the
        // menu is open over.
        if super::types(event) {
            shell.capture_event();
        }
        if shell.is_event_captured() {
            super::note_menu_key(event);
        }
    }
    fn draw(
        &self,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
    ) {
        self.inner
            .as_overlay()
            .draw(renderer, theme, style, layout, cursor);
    }
    fn operate(&mut self, layout: Layout<'_>, renderer: &Renderer, operation: &mut dyn Operation) {
        self.inner
            .as_overlay_mut()
            .operate(layout, renderer, operation);
    }
    fn mouse_interaction(
        &self,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.inner
            .as_overlay()
            .mouse_interaction(layout, cursor, renderer)
    }
    fn overlay<'a>(
        &'a mut self,
        layout: Layout<'a>,
        renderer: &Renderer,
    ) -> Option<overlay::Element<'a, Message, Theme, Renderer>> {
        self.inner.as_overlay_mut().overlay(layout, renderer)
    }
    fn index(&self) -> f32 {
        self.inner.as_overlay().index()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::advanced::{clipboard, renderer::Headless};

    fn surface<'a, Message: Clone + 'static>(
        menu: Vec<widget::menu::Tree<Message>>,
    ) -> Element<'a, Message> {
        super::surface((), menu)
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Action;

    impl widget::menu::Action for Action {
        type Message = ();

        fn message(&self) {}
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct RowAction(usize);
    impl widget::menu::Action for RowAction {
        type Message = usize;
        fn message(&self) -> usize {
            self.0
        }
    }

    #[test]
    fn pointer_opens_and_activates_folders_before_between_and_after_actions() {
        use widget::menu::Item;

        #[derive(Default)]
        struct TextBounds(Vec<(String, Rectangle)>);
        impl Operation for TextBounds {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn text(&mut self, _: Option<&Id>, bounds: Rectangle, text: &str) {
                self.0.push((text.to_owned(), bounds));
            }
        }

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let window = Size::new(1400.0, 900.0);
        let viewport = Rectangle::with_size(window);
        let anchor = Point::new(70.0, 108.0);
        for folder_index in [0, 2, 5] {
            for over_arrow in [false, true] {
                let case = format!("folder index {folder_index}, arrow {over_arrow}");
                let mut entries = vec![
                    Item::Button("New terminal".to_owned(), None, RowAction(1)),
                    Item::Button("New worktree".to_owned(), None, RowAction(2)),
                    Item::Divider,
                    Item::Button("Copy path".to_owned(), None, RowAction(3)),
                    Item::Button("Remove project".to_owned(), None, RowAction(4)),
                ];
                entries.insert(
                    folder_index,
                    Item::Folder(
                        "Worktrees in the sidebar".to_owned(),
                        ["Use default (Grouped)", "Grouped", "Expanded", "Hidden"]
                            .into_iter()
                            .enumerate()
                            .map(|(index, label)| {
                                Item::CheckBox(
                                    label.to_owned(),
                                    None,
                                    index == 0,
                                    RowAction(10 + index),
                                )
                            })
                            .collect(),
                    ),
                );
                let mut element = surface(widget::menu::items(
                    &std::collections::HashMap::new(),
                    entries,
                ));
                let widget = element.as_widget_mut();
                let mut tree = Tree::new(&*widget);
                widget.diff(&mut tree);
                let row = widget.layout(&mut tree, &renderer, &layout::Limits::new(window, window));
                let mut messages = Vec::new();
                widget.update(
                    &mut tree,
                    &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
                    Layout::new(&row),
                    mouse::Cursor::Available(anchor),
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &viewport,
                );
                let mut popup = widget
                    .overlay(
                        &mut tree,
                        Layout::new(&row),
                        &renderer,
                        &viewport,
                        Vector::ZERO,
                    )
                    .expect("right click opens the native menu");
                let initial = popup.as_overlay_mut().layout(&renderer, window);
                popup.as_overlay_mut().update(
                    &Event::Window(window::Event::RedrawRequested(Instant::now())),
                    Layout::new(&initial),
                    mouse::Cursor::Available(anchor),
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                );
                let measured = popup.as_overlay_mut().layout(&renderer, window);
                let mut texts = TextBounds::default();
                popup
                    .as_overlay_mut()
                    .operate(Layout::new(&measured), &renderer, &mut texts);
                let label = texts
                    .0
                    .iter()
                    .find(|(text, _)| text == "Worktrees in the sidebar")
                    .expect("folder label is visible")
                    .1;
                let folder = Layout::new(&measured)
                    .children()
                    .next()
                    .expect("root menu")
                    .children()
                    .nth(folder_index)
                    .expect("folder row")
                    .bounds();
                let pointer = if over_arrow {
                    Point::new(folder.x + folder.width - 24.0, folder.center_y())
                } else {
                    label.center()
                };
                assert!(
                    folder.contains(pointer),
                    "{case}: {pointer:?} outside {folder:?}"
                );
                // Match an absolute native pointer move, without clicking the folder.
                popup.as_overlay_mut().update(
                    &Event::Mouse(mouse::Event::CursorMoved { position: pointer }),
                    Layout::new(&measured),
                    mouse::Cursor::Available(pointer),
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                );
                let measured = popup.as_overlay_mut().layout(&renderer, window);
                let mut texts = TextBounds::default();
                popup
                    .as_overlay_mut()
                    .operate(Layout::new(&measured), &renderer, &mut texts);
                let hidden = texts
                    .0
                    .iter()
                    .find(|(text, _)| text == "Hidden")
                    .unwrap_or_else(|| panic!("{case}: hover did not open submenu: {:?}", texts.0))
                    .1
                    .center();
                assert!(
                    messages.is_empty(),
                    "{case}: hover must not activate an action"
                );
                let id = cosmic::iced::touch::Finger(1);
                for event in [
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                    Event::Touch(cosmic::iced::touch::Event::FingerPressed {
                        id,
                        position: pointer,
                    }),
                    Event::Touch(cosmic::iced::touch::Event::FingerLifted {
                        id,
                        position: pointer,
                    }),
                ] {
                    popup.as_overlay_mut().update(
                        &event,
                        Layout::new(&measured),
                        mouse::Cursor::Available(pointer),
                        &renderer,
                        &mut clipboard::Null,
                        &mut Shell::new(&mut messages),
                    );
                    assert_eq!(
                        popup
                            .as_overlay_mut()
                            .layout(&renderer, window)
                            .children()
                            .len(),
                        2,
                        "{case}: {event:?} on the folder leaves its submenu open"
                    );
                }
                for event in [
                    mouse::Event::CursorMoved { position: hidden },
                    mouse::Event::ButtonPressed(mouse::Button::Left),
                    mouse::Event::ButtonReleased(mouse::Button::Left),
                ] {
                    popup.as_overlay_mut().update(
                        &Event::Mouse(event),
                        Layout::new(&measured),
                        mouse::Cursor::Available(hidden),
                        &renderer,
                        &mut clipboard::Null,
                        &mut Shell::new(&mut messages),
                    );
                }
                drop(popup);
                assert_eq!(messages, [13], "{case}: click dispatches the child action");
                assert!(
                    widget
                        .overlay(
                            &mut tree,
                            Layout::new(&row),
                            &renderer,
                            &viewport,
                            Vector::ZERO,
                        )
                        .is_none(),
                    "{case}: activating the child closes the menu"
                );
            }
        }
    }

    /// The menu its folder is in keeps its own width.
    #[test]
    fn a_submenu_is_as_wide_as_its_longest_label() {
        use widget::menu::Item;

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let window = Size::new(900.0, 600.0);
        let viewport = Rectangle::with_size(window);
        let anchor = mouse::Cursor::Available(Point::new(70.0, 60.0));
        let label = "Use default (Hidden in every project)";
        let mut element: Element<'_, usize> = surface(widget::menu::items(
            &std::collections::HashMap::new(),
            vec![Item::Folder(
                "Worktrees in the sidebar".to_owned(),
                vec![
                    Item::CheckBox(label.to_owned(), None, true, RowAction(1)),
                    Item::CheckBox("Grouped".to_owned(), None, false, RowAction(2)),
                ],
            )],
        ));
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(window, window),
        );
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
            Layout::new(&node),
            anchor,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut Vec::new()),
            &viewport,
        );
        let mut popup = element
            .as_widget_mut()
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                Vector::ZERO,
            )
            .expect("right click opens the native menu");
        let initial = popup.as_overlay_mut().layout(&renderer, window);
        popup.as_overlay_mut().update(
            &Event::Window(window::Event::RedrawRequested(Instant::now())),
            Layout::new(&initial),
            anchor,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut Vec::new()),
        );
        let measured = popup.as_overlay_mut().layout(&renderer, window);
        let position = Layout::new(&measured)
            .children()
            .next()
            .and_then(|menu| menu.children().next())
            .expect("the folder's row")
            .bounds()
            .center();
        popup.as_overlay_mut().update(
            &Event::Mouse(mouse::Event::CursorMoved { position }),
            Layout::new(&measured),
            mouse::Cursor::Available(position),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut Vec::new()),
        );
        let measured = popup.as_overlay_mut().layout(&renderer, window);
        let [menu, submenu] = measured.children() else {
            panic!("hover opens the submenu");
        };
        // The width a button with this label has.
        let button = widget::menu::items(
            &std::collections::HashMap::new(),
            vec![Item::Button(label.to_owned(), None, RowAction(1))],
        )[0]
        .preferred_width();
        assert!(button > 240);
        assert_eq!(submenu.size().width, f32::from(button));
        assert_eq!(menu.size().width, 240.0);
    }

    /// ArrowLeft closes a submenu and stays on its row, where the pointer may
    /// be resting too.
    #[test]
    fn a_click_opens_the_submenu_the_arrow_keys_closed() {
        use cosmic::iced::keyboard::{self, key::Named};
        use widget::menu::Item;

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let window = Size::new(900.0, 600.0);
        let viewport = Rectangle::with_size(window);
        let anchor = Point::new(70.0, 60.0);
        let mut element: Element<'_, usize> = surface(widget::menu::items(
            &std::collections::HashMap::new(),
            vec![Item::Folder(
                "Open in".to_owned(),
                vec![Item::Button("Editor".to_owned(), None, RowAction(4))],
            )],
        ));
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(window, window),
        );
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
            Layout::new(&node),
            mouse::Cursor::Available(anchor),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        let mut popup = element
            .as_widget_mut()
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                Vector::ZERO,
            )
            .expect("right click opens the native menu");
        // Sends one event and says how many menus are open after it.
        let mut send = |event: Event, cursor: mouse::Cursor| {
            let measured = popup.as_overlay_mut().layout(&renderer, window);
            popup.as_overlay_mut().update(
                &event,
                Layout::new(&measured),
                cursor,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
            );
            let measured = popup.as_overlay_mut().layout(&renderer, window);
            let folder = Layout::new(&measured)
                .children()
                .next()
                .and_then(|menu| menu.children().next())
                .map(|row| row.bounds().center());
            (measured.children().len(), folder)
        };
        let key = |named: Named| {
            let key = keyboard::Key::Named(named);
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: key.clone(),
                modified_key: key,
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            })
        };
        let away = mouse::Cursor::Unavailable;
        let (_, folder) = send(
            Event::Window(window::Event::RedrawRequested(Instant::now())),
            mouse::Cursor::Available(anchor),
        );
        send(key(Named::ArrowDown), away);
        assert_eq!(send(key(Named::ArrowRight), away).0, 2);
        assert_eq!(send(key(Named::ArrowLeft), away).0, 1);
        let pointer = mouse::Cursor::Available(folder.expect("the folder's row is shown"));
        for event in [
            mouse::Event::ButtonPressed(mouse::Button::Left),
            mouse::Event::ButtonReleased(mouse::Button::Left),
        ] {
            assert_eq!(send(Event::Mouse(event), pointer).0, 2);
        }
        assert!(messages.is_empty());
    }

    /// The pointer marks what a press or a rest on the row would do; a row
    /// that does nothing keeps the arrow, as the menu's own edge does.
    #[test]
    fn only_rows_that_do_something_show_the_pointer() {
        use widget::menu::Item;

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let window = Size::new(900.0, 600.0);
        let viewport = Rectangle::with_size(window);
        let anchor = Point::new(70.0, 60.0);
        let rows = [
            (
                "action",
                Item::Button("Copy path".to_owned(), None, RowAction(1)),
                true,
            ),
            (
                "disabled action",
                Item::ButtonDisabled("Copy branch".to_owned(), None, RowAction(2)),
                false,
            ),
            ("divider", Item::Divider, false),
            (
                "checkbox",
                Item::CheckBox("Show hidden".to_owned(), None, true, RowAction(3)),
                true,
            ),
            (
                "folder",
                Item::Folder(
                    "Open in".to_owned(),
                    vec![Item::Button("Editor".to_owned(), None, RowAction(4))],
                ),
                true,
            ),
            (
                "empty folder",
                Item::Folder("Open with".to_owned(), Vec::new()),
                false,
            ),
        ];
        let expected: Vec<_> = rows.iter().map(|(name, _, acts)| (*name, *acts)).collect();
        let mut element = surface(widget::menu::items(
            &std::collections::HashMap::new(),
            rows.into_iter().map(|(_, item, _)| item).collect(),
        ));
        let widget = element.as_widget_mut();
        let mut tree = Tree::new(&*widget);
        widget.diff(&mut tree);
        let row = widget.layout(&mut tree, &renderer, &layout::Limits::new(window, window));
        let mut messages = Vec::new();
        widget.update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
            Layout::new(&row),
            mouse::Cursor::Available(anchor),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        let mut popup = widget
            .overlay(
                &mut tree,
                Layout::new(&row),
                &renderer,
                &viewport,
                Vector::ZERO,
            )
            .expect("right click opens the native menu");
        let initial = popup.as_overlay_mut().layout(&renderer, window);
        popup.as_overlay_mut().update(
            &Event::Window(window::Event::RedrawRequested(Instant::now())),
            Layout::new(&initial),
            mouse::Cursor::Available(anchor),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
        );
        let measured = popup.as_overlay_mut().layout(&renderer, window);
        let menu = Layout::new(&measured).children().next().expect("root menu");
        assert_eq!(menu.children().count(), expected.len());
        for ((name, acts), item) in expected.into_iter().zip(menu.children()) {
            let shown = popup.as_overlay().mouse_interaction(
                Layout::new(&measured),
                mouse::Cursor::Available(item.bounds().center()),
                &renderer,
            );
            assert_eq!(
                shown,
                if acts {
                    mouse::Interaction::Pointer
                } else {
                    mouse::Interaction::Idle
                },
                "{name}"
            );
        }
        let edge = menu.bounds();
        assert_ne!(
            popup.as_overlay().mouse_interaction(
                Layout::new(&measured),
                mouse::Cursor::Available(Point::new(edge.x + edge.width + 40.0, edge.y)),
                &renderer,
            ),
            mouse::Interaction::Pointer,
            "nothing beside the menu is pressed through it"
        );
    }

    #[test]
    fn keyboard_menu_selects_enabled_actions_without_pointer_motion() {
        use cosmic::iced::keyboard::{self, key::Named};
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let window = Size::new(900.0, 300.0);
        let viewport = Rectangle::with_size(window);
        let anchor = mouse::Cursor::Available(Point::new(850.0, 250.0));
        let ordinary = || {
            let mut rows = widget::menu::items(
                &std::collections::HashMap::new(),
                vec![
                    widget::menu::Item::ButtonDisabled("Disabled".to_owned(), None, RowAction(90)),
                    widget::menu::Item::Divider,
                    widget::menu::Item::Folder("Empty".to_owned(), Vec::new()),
                    widget::menu::Item::Button("First".to_owned(), None, RowAction(1)),
                    widget::menu::Item::ButtonDisabled(
                        "Disabled again".to_owned(),
                        None,
                        RowAction(91),
                    ),
                    widget::menu::Item::Button("Second".to_owned(), None, RowAction(2)),
                ],
            );
            rows.insert(
                0,
                widget::menu::Tree::from(Element::from(widget::text("Explanation"))),
            );
            rows
        };
        let submenu = widget::menu::items(
            &std::collections::HashMap::new(),
            vec![widget::menu::Item::Folder(
                "Folder".to_owned(),
                vec![
                    widget::menu::Item::ButtonDisabled("Disabled".to_owned(), None, RowAction(90)),
                    widget::menu::Item::Divider,
                    widget::menu::Item::Button("Child first".to_owned(), None, RowAction(3)),
                    widget::menu::Item::Button("Child second".to_owned(), None, RowAction(4)),
                ],
            )],
        );
        let tall = widget::menu::items(
            &std::collections::HashMap::new(),
            (0..40)
                .map(|i| widget::menu::Item::Button(format!("Action {i}"), None, RowAction(i)))
                .collect(),
        );
        let checkbox = widget::menu::items(
            &std::collections::HashMap::new(),
            vec![widget::menu::Item::CheckBox(
                "Check".to_owned(),
                None,
                false,
                RowAction(5),
            )],
        );
        let inert = widget::menu::items(
            &std::collections::HashMap::new(),
            vec![
                widget::menu::Item::ButtonDisabled("Disabled".to_owned(), None, RowAction(90)),
                widget::menu::Item::Divider,
                widget::menu::Item::Folder("Empty".to_owned(), Vec::new()),
            ],
        );
        let named = |keys: Vec<Named>| {
            keys.into_iter()
                .map(keyboard::Key::Named)
                .collect::<Vec<keyboard::Key>>()
        };
        for (rows, keys, expected, visible) in [
            (
                ordinary(),
                named(vec![Named::ArrowDown, Named::Enter]),
                vec![1],
                Some("First"),
            ),
            (
                ordinary(),
                named(vec![Named::ArrowDown, Named::ArrowDown, Named::Enter]),
                vec![2],
                Some("Second"),
            ),
            (
                ordinary(),
                named(vec![Named::ArrowUp, Named::Enter]),
                vec![2],
                Some("Second"),
            ),
            // Typing picks no item, and stays with the menu.
            (
                ordinary(),
                vec![
                    keyboard::Key::Character("n".into()),
                    keyboard::Key::Named(Named::Backspace),
                    keyboard::Key::Named(Named::ArrowDown),
                    keyboard::Key::Named(Named::Enter),
                ],
                vec![1],
                Some("First"),
            ),
            (
                checkbox.clone(),
                vec![
                    keyboard::Key::Named(Named::ArrowDown),
                    keyboard::Key::Character(" ".into()),
                ],
                vec![5],
                Some("Check"),
            ),
            (
                checkbox,
                named(vec![Named::ArrowDown, Named::Enter]),
                vec![5],
                Some("Check"),
            ),
            (
                submenu,
                named(vec![
                    Named::ArrowDown,
                    Named::ArrowRight,
                    Named::ArrowDown,
                    Named::ArrowLeft,
                    Named::ArrowRight,
                    Named::Enter,
                ]),
                vec![3],
                Some("Child first"),
            ),
            (
                tall,
                named(vec![Named::End, Named::Enter]),
                vec![39],
                Some("Action 39"),
            ),
            (
                ordinary(),
                named(vec![Named::End, Named::ArrowDown, Named::Enter]),
                vec![1],
                Some("First"),
            ),
            (
                ordinary(),
                named(vec![Named::End, Named::Home, Named::Enter]),
                vec![1],
                Some("First"),
            ),
            (
                inert,
                named(vec![Named::ArrowDown, Named::ArrowUp, Named::Enter]),
                Vec::new(),
                None,
            ),
        ] {
            let mut element = surface(rows);
            let mut tree = Tree::new(&element);
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(window, window),
            );
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                &mut tree,
                &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
                Layout::new(&node),
                anchor,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            let mut popup = element
                .as_widget_mut()
                .overlay(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &viewport,
                    Vector::ZERO,
                )
                .expect("right click opens the real menu");
            let mut measured = popup.as_overlay_mut().layout(&renderer, window);
            popup.as_overlay_mut().update(
                &Event::Window(window::Event::RedrawRequested(Instant::now())),
                Layout::new(&measured),
                anchor,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
            );
            measured = popup.as_overlay_mut().layout(&renderer, window);
            for key in keys {
                if let Some(visible) = visible.filter(|_| {
                    matches!(key, keyboard::Key::Named(Named::Enter))
                        || matches!(&key, keyboard::Key::Character(text) if text.as_str() == " ")
                }) {
                    #[derive(Default)]
                    struct Texts(Vec<String>);
                    impl Operation for Texts {
                        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                            visit(self);
                        }
                        fn text(&mut self, _: Option<&Id>, _: Rectangle, value: &str) {
                            self.0.push(value.to_owned());
                        }
                    }
                    let mut texts = Texts::default();
                    popup
                        .as_overlay_mut()
                        .operate(Layout::new(&measured), &renderer, &mut texts);
                    assert!(
                        texts.0.iter().any(|text| text == visible),
                        "selected action must be in the visible slice: {:?}",
                        texts.0
                    );
                }
                if matches!(&key, keyboard::Key::Character(text) if text.as_str() == " ") {
                    // A release while the popup is open belongs to it too;
                    // this must not activate or reach the underlying pane.
                    let release = Event::Keyboard(keyboard::Event::KeyReleased {
                        key: key.clone(),
                        modified_key: key.clone(),
                        physical_key: keyboard::key::Physical::Unidentified(
                            keyboard::key::NativeCode::Unidentified,
                        ),
                        location: keyboard::Location::Standard,
                        modifiers: keyboard::Modifiers::empty(),
                    });
                    let mut shell = Shell::new(&mut messages);
                    popup.as_overlay_mut().update(
                        &release,
                        Layout::new(&measured),
                        mouse::Cursor::Unavailable,
                        &renderer,
                        &mut clipboard::Null,
                        &mut shell,
                    );
                    assert!(
                        shell.is_event_captured(),
                        "native Space release stays in the menu"
                    );
                    assert!(
                        messages.is_empty(),
                        "release never activates the selected action"
                    );
                }
                let event = Event::Keyboard(keyboard::Event::KeyPressed {
                    text: match &key {
                        keyboard::Key::Character(text) => Some(text.clone()),
                        _ => None,
                    },
                    key: key.clone(),
                    modified_key: key,
                    physical_key: keyboard::key::Physical::Unidentified(
                        keyboard::key::NativeCode::Unidentified,
                    ),
                    location: keyboard::Location::Standard,
                    modifiers: keyboard::Modifiers::empty(),
                    repeat: false,
                });
                let mut shell = Shell::new(&mut messages);
                popup.as_overlay_mut().update(
                    &event,
                    Layout::new(&measured),
                    mouse::Cursor::Unavailable,
                    &renderer,
                    &mut clipboard::Null,
                    &mut shell,
                );
                assert!(
                    shell.is_event_captured(),
                    "menu navigation must not reach the workspace"
                );
                measured = popup.as_overlay_mut().layout(&renderer, window);
            }
            drop(popup);
            assert_eq!(messages, expected);
            // An inert menu cannot activate anything, but Escape still closes
            // it through the unchanged native ContextMenu event path.
            if expected.is_empty() {
                element.as_widget_mut().update(
                    &mut tree,
                    &Event::Keyboard(keyboard::Event::KeyPressed {
                        key: keyboard::Key::Named(Named::Escape),
                        modified_key: keyboard::Key::Named(Named::Escape),
                        physical_key: keyboard::key::Physical::Unidentified(
                            keyboard::key::NativeCode::Unidentified,
                        ),
                        location: keyboard::Location::Standard,
                        modifiers: keyboard::Modifiers::empty(),
                        text: None,
                        repeat: false,
                    }),
                    Layout::new(&node),
                    mouse::Cursor::Unavailable,
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &viewport,
                );
                assert!(messages.is_empty());
            }
            assert!(
                element
                    .as_widget_mut()
                    .overlay(
                        &mut tree,
                        Layout::new(&node),
                        &renderer,
                        &viewport,
                        Vector::ZERO,
                    )
                    .is_none(),
                "keyboard activation closes the menu"
            );
        }
    }

    /// A screen reader is given the open menu's items and told which one the
    /// arrow keys are on, submenus included, and nothing once it closes.
    #[test]
    fn an_open_menu_reads_as_a_menu_of_its_items() {
        use cosmic::iced::keyboard::{self, key::Named};
        use iced_accessibility::accesskit::{NodeId, Toggled};
        use widget::menu::Item;

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let window = Size::new(900.0, 600.0);
        let viewport = Rectangle::with_size(window);
        let anchor = mouse::Cursor::Available(Point::new(20.0, 20.0));
        let mut element = surface(widget::menu::items(
            &std::collections::HashMap::new(),
            vec![
                Item::Button("Rename…", None, RowAction(0)),
                Item::ButtonDisabled("Copy path", None, RowAction(1)),
                Item::Divider,
                Item::Folder(
                    "Worktrees",
                    vec![
                        Item::CheckBox("Grouped", None, true, RowAction(2)),
                        Item::CheckBox("Hidden", None, false, RowAction(3)),
                    ],
                ),
            ],
        ));
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(window, window),
        );
        let read = |element: &Element<'_, usize>, tree: &Tree| {
            let nodes: Vec<(NodeId, Node)> = element
                .as_widget()
                .a11y_nodes(Layout::new(&node), tree, mouse::Cursor::Unavailable)
                .into();
            nodes
        };
        // What the menu names as its highlighted item, by that item's name.
        let active = |nodes: &[(NodeId, Node)]| {
            let id = nodes
                .iter()
                .find(|(_, node)| node.is_modal())
                .expect("the menu holds the reader's focus")
                .1
                .active_descendant()?;
            let (_, item) = nodes.iter().find(|(node, _)| *node == id)?;
            item.label().map(str::to_owned)
        };
        let named = |nodes: &[(NodeId, Node)], name: &str| {
            nodes
                .iter()
                .find(|(_, node)| node.label() == Some(name))
                .unwrap_or_else(|| panic!("{name} is in the tree"))
                .1
                .clone()
        };
        assert!(read(&element, &tree).is_empty());

        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
            Layout::new(&node),
            anchor,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut Vec::new()),
            &viewport,
        );
        let send = |element: &mut Element<'_, usize>, tree: &mut Tree, event: Event| {
            let mut popup = element
                .as_widget_mut()
                .overlay(tree, Layout::new(&node), &renderer, &viewport, Vector::ZERO)
                .expect("the menu is open");
            let measured = popup.as_overlay_mut().layout(&renderer, window);
            popup.as_overlay_mut().update(
                &event,
                Layout::new(&measured),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut Vec::new()),
            );
        };
        let press = |named: Named| {
            let key = keyboard::Key::Named(named);
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: key.clone(),
                modified_key: key,
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            })
        };
        send(
            &mut element,
            &mut tree,
            Event::Window(window::Event::RedrawRequested(Instant::now())),
        );
        send(&mut element, &mut tree, press(Named::Home));
        let nodes = read(&element, &tree);
        assert_eq!(active(&nodes).as_deref(), Some("Rename…"));
        assert_eq!(named(&nodes, "Context menu").children().len(), 3);
        assert_eq!(named(&nodes, "Rename…").role(), Role::MenuItem);
        assert!(!named(&nodes, "Rename…").is_disabled());
        assert!(named(&nodes, "Copy path").is_disabled());
        assert_eq!(named(&nodes, "Worktrees").is_expanded(), Some(false));

        send(&mut element, &mut tree, press(Named::ArrowDown));
        assert_eq!(
            active(&read(&element, &tree)).as_deref(),
            Some("Worktrees"),
            "the arrow keys pass an item that can't be chosen"
        );

        send(&mut element, &mut tree, press(Named::ArrowRight));
        let nodes = read(&element, &tree);
        assert_eq!(active(&nodes).as_deref(), Some("Grouped"));
        assert_eq!(named(&nodes, "Worktrees").is_expanded(), Some(true));
        assert_eq!(named(&nodes, "Grouped").role(), Role::MenuItemCheckBox);
        assert_eq!(named(&nodes, "Grouped").toggled(), Some(Toggled::True));
        assert_eq!(named(&nodes, "Hidden").toggled(), Some(Toggled::False));

        // An ancestor scrolled by 40 that moves its content itself takes 40
        // off again, so the menu it has must read 40 further down.
        let painted = named(&nodes, "Grouped").bounds().expect("it has bounds");
        assert!(painted.y1 > painted.y0);
        drop(element.as_widget_mut().overlay(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &viewport,
            Vector::new(0.0, -40.0),
        ));
        let framed = named(&read(&element, &tree), "Grouped").bounds().unwrap();
        assert_eq!(framed.y0, painted.y0 + 40.0);

        send(&mut element, &mut tree, press(Named::ArrowLeft));
        assert_eq!(active(&read(&element, &tree)).as_deref(), Some("Worktrees"));

        element.as_widget_mut().update(
            &mut tree,
            &press(Named::Escape),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut Vec::new()),
            &viewport,
        );
        assert!(read(&element, &tree).is_empty());
    }

    #[test]
    fn keyboard_selection_paints_only_its_row_over_a_resting_pointer() {
        use cosmic::iced::keyboard::{self, key::Named};
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let window = Size::new(400.0, 300.0);
        let viewport = Rectangle::with_size(window);
        let anchor = mouse::Cursor::Available(Point::new(20.0, 20.0));
        let mut element = surface(widget::menu::items(
            &std::collections::HashMap::new(),
            (0..3)
                .map(|i| widget::menu::Item::Button(format!("Action {i}"), None, RowAction(i)))
                .collect(),
        ));
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(window, window),
        );
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
            Layout::new(&node),
            anchor,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        let mut popup = element
            .as_widget_mut()
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                Vector::ZERO,
            )
            .expect("right click opens the real menu");
        let mut measured = popup.as_overlay_mut().layout(&renderer, window);
        popup.as_overlay_mut().update(
            &Event::Window(window::Event::RedrawRequested(Instant::now())),
            Layout::new(&measured),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
        );
        measured = popup.as_overlay_mut().layout(&renderer, window);
        for _ in 0..2 {
            let key = keyboard::Key::Named(Named::ArrowDown);
            popup.as_overlay_mut().update(
                &Event::Keyboard(keyboard::Event::KeyPressed {
                    key: key.clone(),
                    modified_key: key,
                    physical_key: keyboard::key::Physical::Unidentified(
                        keyboard::key::NativeCode::Unidentified,
                    ),
                    location: keyboard::Location::Standard,
                    modifiers: keyboard::Modifiers::empty(),
                    text: None,
                    repeat: false,
                }),
                Layout::new(&measured),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
            );
            measured = popup.as_overlay_mut().layout(&renderer, window);
        }
        let rows: Vec<Rectangle> = Layout::new(&measured)
            .children()
            .next()
            .expect("the open menu")
            .children()
            .map(|row| row.bounds())
            .collect();
        assert_eq!(rows.len(), 3);
        // The pointer rests on the last row, as it does after opening a menu
        // and then switching to the keyboard.
        let resting = mouse::Cursor::Available(rows[2].center());
        let theme = Theme::default();
        popup.as_overlay().draw(
            &mut renderer,
            &theme,
            &renderer::Style::default(),
            Layout::new(&measured),
            resting,
        );
        let size = Size::new(window.width as u32, window.height as u32);
        let pixels = renderer.screenshot(size, 1.0, Color::from_rgb(1.0, 0.0, 1.0));
        // Sample each row's own background, left of its icon and label.
        let fill = |row: &Rectangle| {
            let (x, y) = ((row.x + 3.0) as u32, row.center_y() as u32);
            let index = ((y * size.width + x) * 4) as usize;
            [pixels[index], pixels[index + 1], pixels[index + 2]]
        };
        let fills: Vec<_> = rows.iter().map(fill).collect();
        assert_ne!(
            fills[1], fills[0],
            "the keyboard-selected row must be visibly highlighted: {fills:?}"
        );
        assert_eq!(
            fills[2], fills[0],
            "a resting pointer must not highlight a second row: {fills:?}"
        );
        drop(popup);
        assert!(messages.is_empty(), "navigation alone activates nothing");
    }

    #[test]
    fn generated_menu_actions_retain_their_captured_local_message_for_keyboard() {
        use cosmic::iced::keyboard::{self, key::Named};
        use std::rc::Rc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Native popup builders require these auto traits even when the
        // generated widget/message belongs to its original UI thread.
        fn popup_compatible<T: Send + Sync>() {}
        popup_compatible::<widget::menu::Tree<Rc<usize>>>();

        static CALLS: AtomicUsize = AtomicUsize::new(0);
        #[derive(Clone, Copy, PartialEq, Eq)]
        struct CountedAction;
        impl widget::menu::Action for CountedAction {
            type Message = Rc<usize>;

            fn message(&self) -> Self::Message {
                Rc::new(CALLS.fetch_add(1, Ordering::Relaxed))
            }
        }

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let window = Size::new(900.0, 300.0);
        let viewport = Rectangle::with_size(window);
        let anchor = mouse::Cursor::Available(Point::new(850.0, 250.0));
        for checkbox in [false, true] {
            for activation in [
                keyboard::Key::Named(Named::Enter),
                keyboard::Key::Character(" ".into()),
            ] {
                let captured = CALLS.load(Ordering::Relaxed);
                let item = if checkbox {
                    widget::menu::Item::CheckBox("Local action", None, false, CountedAction)
                } else {
                    widget::menu::Item::Button("Local action", None, CountedAction)
                };
                let mut element = surface(widget::menu::items(
                    &std::collections::HashMap::new(),
                    vec![item],
                ));
                assert_eq!(CALLS.load(Ordering::Relaxed), captured + 1);
                let widget = element.as_widget_mut();
                let mut tree = Tree::new(&*widget);
                widget.diff(&mut tree);
                let row = widget.layout(&mut tree, &renderer, &layout::Limits::new(window, window));
                let mut messages = Vec::new();
                widget.update(
                    &mut tree,
                    &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
                    Layout::new(&row),
                    anchor,
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &viewport,
                );
                let mut popup = widget
                    .overlay(
                        &mut tree,
                        Layout::new(&row),
                        &renderer,
                        &viewport,
                        Vector::ZERO,
                    )
                    .expect("opened local-message menu");
                let mut node = popup.as_overlay_mut().layout(&renderer, window);
                popup.as_overlay_mut().update(
                    &Event::Window(window::Event::RedrawRequested(Instant::now())),
                    Layout::new(&node),
                    anchor,
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                );
                node = popup.as_overlay_mut().layout(&renderer, window);
                for key in [keyboard::Key::Named(Named::ArrowDown), activation] {
                    let event = Event::Keyboard(keyboard::Event::KeyPressed {
                        key: key.clone(),
                        modified_key: key,
                        physical_key: keyboard::key::Physical::Unidentified(
                            keyboard::key::NativeCode::Unidentified,
                        ),
                        location: keyboard::Location::Standard,
                        modifiers: keyboard::Modifiers::empty(),
                        text: None,
                        repeat: false,
                    });
                    let mut shell = Shell::new(&mut messages);
                    popup.as_overlay_mut().update(
                        &event,
                        Layout::new(&node),
                        mouse::Cursor::Unavailable,
                        &renderer,
                        &mut clipboard::Null,
                        &mut shell,
                    );
                    assert!(shell.is_event_captured());
                    node = popup.as_overlay_mut().layout(&renderer, window);
                }
                assert_eq!(
                    messages.iter().map(|message| **message).collect::<Vec<_>>(),
                    [captured],
                    "keyboard activation must publish the originally generated message"
                );
                assert_eq!(
                    CALLS.load(Ordering::Relaxed),
                    captured + 1,
                    "keyboard activation must not regenerate the menu action"
                );
            }
        }
    }

    #[test]
    fn resized_window_dismisses_old_geometry_and_reopens_a_reachable_action() {
        let renderer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(Renderer::new(
                cosmic::iced::Font::default(),
                cosmic::iced::Pixels(14.0),
                Some("tiny-skia"),
            ))
            .unwrap();
        let mut element = surface(widget::menu::items(
            &std::collections::HashMap::new(),
            vec![widget::menu::Item::Button(
                "New worktree from this branch…".to_owned(),
                None,
                RowAction(7),
            )],
        ));
        let mut tree = Tree::new(&element);
        let mut messages = Vec::new();
        let old_size = Size::new(1200.0, 900.0);
        let new_size = Size::new(800.0, 650.0);
        // Keep the actual widget/Tree through native resize and reopening.
        for (index, size) in [old_size, new_size].into_iter().enumerate() {
            let viewport = Rectangle::with_size(size);
            let row = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(size, size),
            );
            let anchor =
                mouse::Cursor::Available(Point::new(size.width - 20.0, size.height - 20.0));
            if index == 1 {
                element.as_widget_mut().update(
                    &mut tree,
                    &Event::Window(window::Event::Resized(size)),
                    Layout::new(&row),
                    anchor,
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &viewport,
                );
                assert!(
                    element
                        .as_widget_mut()
                        .overlay(
                            &mut tree,
                            Layout::new(&row),
                            &renderer,
                            &viewport,
                            Vector::ZERO,
                        )
                        .is_none(),
                    "an old right-edge popup cannot keep geometry outside the resized window",
                );
                assert!(
                    messages.is_empty(),
                    "resize must not activate an old action"
                );
            }
            element.as_widget_mut().update(
                &mut tree,
                &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
                Layout::new(&row),
                anchor,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            let mut popup = element
                .as_widget_mut()
                .overlay(
                    &mut tree,
                    Layout::new(&row),
                    &renderer,
                    &viewport,
                    Vector::ZERO,
                )
                .expect("native menu can open after resize");
            let first = popup.as_overlay_mut().layout(&renderer, size);
            popup.as_overlay_mut().update(
                &Event::Window(window::Event::RedrawRequested(Instant::now())),
                Layout::new(&first),
                anchor,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
            );
            let measured = popup.as_overlay_mut().layout(&renderer, size);
            let bounds = measured.children().first().expect("visible popup").bounds();
            assert!(bounds.is_within(&viewport));
            if index == 1 {
                for event in [
                    mouse::Event::ButtonPressed(mouse::Button::Left),
                    mouse::Event::ButtonReleased(mouse::Button::Left),
                ] {
                    popup.as_overlay_mut().update(
                        &Event::Mouse(event),
                        Layout::new(&measured),
                        mouse::Cursor::Available(bounds.center()),
                        &renderer,
                        &mut clipboard::Null,
                        &mut Shell::new(&mut messages),
                    );
                }
            }
        }
        assert_eq!(messages, [7], "the new visible action remains clickable");
    }

    #[test]
    fn tall_menu_scroll_reaches_its_last_action_at_the_bottom_edge() {
        use cosmic::iced::keyboard::{self, key::Named};

        let renderer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(Renderer::new(
                cosmic::iced::Font::default(),
                cosmic::iced::Pixels(14.0),
                Some("tiny-skia"),
            ))
            .unwrap();
        let window = Size::new(900.0, 900.0);
        let viewport = Rectangle::with_size(window);
        let anchor = Point::new(850.0, 850.0);
        let chords = vec!["Ctrl+Alt+F5".to_owned()];
        let bindings = menu_shortcuts([(chords.as_slice(), RowAction(39))]);
        let hint = bindings.keys().next().unwrap().to_string();
        for delta in [
            mouse::ScrollDelta::Lines { x: 0.0, y: -100.0 },
            mouse::ScrollDelta::Pixels { x: 0.0, y: -6000.0 },
        ] {
            for activation in [
                None,
                Some(keyboard::Key::Named(Named::Enter)),
                Some(keyboard::Key::Character(" ".into())),
            ] {
                let mut element = surface(widget::menu::items(
                    &bindings,
                    (0..40)
                        .map(|index| {
                            widget::menu::Item::Button(
                                if index == 0 {
                                    "New worktree from this branch…".into()
                                } else {
                                    format!("Action {index}")
                                },
                                None,
                                RowAction(index),
                            )
                        })
                        .collect(),
                ));
                let widget = element.as_widget_mut();
                let mut tree = Tree::new(&*widget);
                widget.diff(&mut tree);
                let row = widget.layout(&mut tree, &renderer, &layout::Limits::new(window, window));
                let mut messages = Vec::new();
                widget.update(
                    &mut tree,
                    &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
                    Layout::new(&row),
                    mouse::Cursor::Available(anchor),
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &viewport,
                );
                let mut popup = widget
                    .overlay(
                        &mut tree,
                        Layout::new(&row),
                        &renderer,
                        &viewport,
                        Vector::ZERO,
                    )
                    .unwrap();
                let node = popup.as_overlay_mut().layout(&renderer, window);
                popup.as_overlay_mut().update(
                    &Event::Window(window::Event::RedrawRequested(Instant::now())),
                    Layout::new(&node),
                    mouse::Cursor::Available(anchor),
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                );
                let node = popup.as_overlay_mut().layout(&renderer, window);
                let menu = node.children().first().unwrap().bounds();
                assert!(menu.x >= 0.0 && menu.x + menu.width <= window.width);
                assert!(
                    menu.width > 240.0,
                    "long labels grow the shared menu beyond its old fixed width"
                );
                let pointer =
                    mouse::Cursor::Available(Point::new(menu.x + 30.0, window.height - 18.0));
                // No pointer motion is required before the first wheel event.
                popup.as_overlay_mut().update(
                    &Event::Mouse(mouse::Event::WheelScrolled { delta }),
                    Layout::new(&node),
                    pointer,
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                );
                let node = popup.as_overlay_mut().layout(&renderer, window);
                #[derive(Default)]
                struct Texts(Vec<String>);
                impl Operation for Texts {
                    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                        visit(self);
                    }
                    fn text(&mut self, _: Option<&Id>, _: Rectangle, text: &str) {
                        self.0.push(text.to_owned());
                    }
                }
                let mut texts = Texts::default();
                popup
                    .as_overlay_mut()
                    .operate(Layout::new(&node), &renderer, &mut texts);
                assert!(
                    texts.0.iter().any(|text| text == &hint),
                    "the rendered trailing action must expose its configured chord: {:?}",
                    texts.0
                );
                assert!(texts.0.iter().any(|text| text == "Action 39"));
                assert!(
                    !texts
                        .0
                        .iter()
                        .any(|text| text == "New worktree from this branch…"),
                    "operations must follow the visible scroll slice, not the hidden first row"
                );
                assert!(messages.is_empty(), "scrolling must not activate a row");
                if let Some(key) = activation {
                    // No motion or click may repair the pre-scroll pointer selection
                    // before Enter or the Linux Character-space event activates it.
                    let event = Event::Keyboard(keyboard::Event::KeyPressed {
                        key: key.clone(),
                        modified_key: key.clone(),
                        physical_key: keyboard::key::Physical::Unidentified(
                            keyboard::key::NativeCode::Unidentified,
                        ),
                        location: keyboard::Location::Standard,
                        modifiers: keyboard::Modifiers::empty(),
                        text: None,
                        repeat: false,
                    });
                    let mut shell = Shell::new(&mut messages);
                    popup.as_overlay_mut().update(
                        &event,
                        Layout::new(&node),
                        pointer,
                        &renderer,
                        &mut clipboard::Null,
                        &mut shell,
                    );
                    assert!(shell.is_event_captured());
                    assert_eq!(
                        messages,
                        [39],
                        "{key:?} after {delta:?} must activate the row now beneath the stationary pointer"
                    );
                } else {
                    for event in [
                        mouse::Event::ButtonPressed(mouse::Button::Left),
                        mouse::Event::ButtonReleased(mouse::Button::Left),
                    ] {
                        popup.as_overlay_mut().update(
                            &Event::Mouse(event),
                            Layout::new(&node),
                            pointer,
                            &renderer,
                            &mut clipboard::Null,
                            &mut Shell::new(&mut messages),
                        );
                    }
                    assert_eq!(
                        messages,
                        [39],
                        "the destructive trailing item must remain reachable"
                    );
                }
            }
        }
    }

    #[test]
    fn touch_tap_uses_its_own_position_without_prior_menu_motion() {
        use cosmic::iced::{
            keyboard::{self, key::Named},
            touch,
        };

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let window = Size::new(400.0, 300.0);
        let viewport = Rectangle::with_size(window);
        let anchor = Point::new(390.0, 250.0);
        for keyboard_first in [false, true] {
            for stale_mouse in [false, true] {
                for release_outside in [false, true] {
                    let mut element = surface(widget::menu::items(
                        &std::collections::HashMap::new(),
                        (0..3)
                            .map(|index| {
                                widget::menu::Item::Button(
                                    format!("Action {index}"),
                                    None,
                                    RowAction(index),
                                )
                            })
                            .collect(),
                    ));
                    let widget = element.as_widget_mut();
                    let mut tree = Tree::new(&*widget);
                    widget.diff(&mut tree);
                    let row =
                        widget.layout(&mut tree, &renderer, &layout::Limits::new(window, window));
                    let mut messages = Vec::new();
                    widget.update(
                        &mut tree,
                        &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
                        Layout::new(&row),
                        mouse::Cursor::Available(anchor),
                        &renderer,
                        &mut clipboard::Null,
                        &mut Shell::new(&mut messages),
                        &viewport,
                    );
                    let mut popup = widget
                        .overlay(
                            &mut tree,
                            Layout::new(&row),
                            &renderer,
                            &viewport,
                            Vector::ZERO,
                        )
                        .expect("opened context menu");
                    let node = popup.as_overlay_mut().layout(&renderer, window);
                    popup.as_overlay_mut().update(
                        &Event::Window(window::Event::RedrawRequested(Instant::now())),
                        Layout::new(&node),
                        mouse::Cursor::Available(anchor),
                        &renderer,
                        &mut clipboard::Null,
                        &mut Shell::new(&mut messages),
                    );
                    let mut node = popup.as_overlay_mut().layout(&renderer, window);
                    if keyboard_first {
                        popup.as_overlay_mut().update(
                            &Event::Keyboard(keyboard::Event::KeyPressed {
                                key: keyboard::Key::Named(Named::ArrowDown),
                                modified_key: keyboard::Key::Named(Named::ArrowDown),
                                physical_key: keyboard::key::Physical::Unidentified(
                                    keyboard::key::NativeCode::Unidentified,
                                ),
                                location: keyboard::Location::Standard,
                                modifiers: keyboard::Modifiers::empty(),
                                text: None,
                                repeat: false,
                            }),
                            Layout::new(&node),
                            mouse::Cursor::Unavailable,
                            &renderer,
                            &mut clipboard::Null,
                            &mut Shell::new(&mut messages),
                        );
                        node = popup.as_overlay_mut().layout(&renderer, window);
                    }
                    let menu = Layout::new(&node).children().next().expect("measured menu");
                    let target = menu
                        .children()
                        .nth(2)
                        .expect("third action")
                        .bounds()
                        .center();
                    let mouse = if stale_mouse {
                        mouse::Cursor::Available(menu.children().next().unwrap().bounds().center())
                    } else {
                        mouse::Cursor::Unavailable
                    };
                    let release = if release_outside {
                        Point::new(1.0, 1.0)
                    } else {
                        target
                    };
                    // No FingerMoved or mouse motion precedes this tap. The
                    // keyboard selection and mouse position may name another row.
                    for event in [
                        touch::Event::FingerPressed {
                            id: touch::Finger(7),
                            position: target,
                        },
                        touch::Event::FingerLifted {
                            id: touch::Finger(7),
                            position: release,
                        },
                    ] {
                        popup.as_overlay_mut().update(
                            &Event::Touch(event),
                            Layout::new(&node),
                            mouse,
                            &renderer,
                            &mut clipboard::Null,
                            &mut Shell::new(&mut messages),
                        );
                    }
                    drop(popup);
                    assert_eq!(
                        messages,
                        if release_outside { vec![] } else { vec![2] },
                        "touch must dispatch only its own released row; keyboard={keyboard_first}, stale_mouse={stale_mouse}, outside={release_outside}"
                    );
                    assert_eq!(
                        widget
                            .overlay(
                                &mut tree,
                                Layout::new(&row),
                                &renderer,
                                &viewport,
                                Vector::ZERO,
                            )
                            .is_none(),
                        !release_outside,
                        "activation dismisses; a release dragged outside keeps the menu"
                    );
                }
            }
        }
    }

    /// Escape closes a submenu, then its menu, before anything else in the
    /// window reads it, and only then reaches what the menu was open over: a
    /// surface that reads every key, or a popover the menu was opened in. Held
    /// down, or let go of, it goes no further than the menu it closed, as Enter
    /// goes no further than the menu it picked from.
    #[test]
    fn escape_closes_only_the_innermost_menu() {
        use cosmic::iced::event::Status;
        use cosmic::iced::keyboard::{self, key};
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};

        #[derive(Clone, Debug, PartialEq)]
        enum Told {
            Behind,
            Closed,
            Chosen,
        }
        #[derive(Clone, Copy, PartialEq, Eq)]
        struct Chosen;
        impl widget::menu::Action for Chosen {
            type Message = Told;
            fn message(&self) -> Told {
                Told::Chosen
            }
        }
        let press = |named: key::Named, code: key::Code, repeat| {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(named),
                modified_key: keyboard::Key::Named(named),
                physical_key: key::Physical::Code(code),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat,
            })
        };
        let escape = |repeat| press(key::Named::Escape, key::Code::Escape, repeat);
        let let_go = Event::Keyboard(keyboard::Event::KeyReleased {
            key: keyboard::Key::Named(key::Named::Escape),
            modified_key: keyboard::Key::Named(key::Named::Escape),
            physical_key: key::Physical::Code(key::Code::Escape),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
        });
        let window = Size::new(400.0, 400.0);
        let at = Point::new(60.0, 60.0);
        for in_popover in [false, true] {
            let view = || -> Element<'_, Told> {
                let menu = context_menu(
                    (),
                    cosmic::iced::widget::Space::new().width(100).height(100),
                    widget::menu::items(
                        &std::collections::HashMap::new(),
                        vec![
                            widget::menu::Item::Folder(
                                "Folder",
                                vec![widget::menu::Item::Button("Inside", None, Chosen)],
                            ),
                            widget::menu::Item::Button("Beside", None, Chosen),
                        ],
                    ),
                );
                // Before the menu's row in the window, as a message box is
                // that has the keyboard while a row below it has a menu.
                let reads_all = |height: f32| {
                    unclaimed_key(
                        cosmic::iced::widget::Space::new().width(20).height(height),
                        |_| Some(Told::Behind),
                    )
                };
                notes_input(if in_popover {
                    crate::ui_controls::popover(
                        reads_all(20.0),
                        Some(menu),
                        widget::popover::Position::Point(Point::new(40.0, 40.0)),
                        crate::ui_controls::Close::new(
                            Told::Closed,
                            widget::Id::new("opener"),
                            |_| Told::Closed,
                        ),
                    )
                } else {
                    widget::column::with_children(vec![reads_all(20.0), menu]).into()
                })
            };
            let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
            let mut cache = Some(Cache::new());
            let mut send = |events: &[Event]| {
                let mut ui = UserInterface::build(
                    view(),
                    window,
                    cache.take().expect("the last pass kept its cache"),
                    &mut renderer,
                );
                let mut messages = Vec::new();
                let (_, statuses) = ui.update(
                    events,
                    mouse::Cursor::Available(at),
                    &mut renderer,
                    &mut clipboard::Null,
                    &mut messages,
                );
                cache = Some(ui.into_cache());
                (statuses, messages)
            };
            let opening = || {
                [
                    Event::Mouse(mouse::Event::CursorMoved { position: at }),
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)),
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
                    Event::Window(window::Event::RedrawRequested(Instant::now())),
                ]
            };
            for event in opening() {
                send(&[event]);
            }
            let taken = (vec![Status::Captured], vec![]);
            for (named, code) in [
                (key::Named::Home, key::Code::Home),
                (key::Named::ArrowRight, key::Code::ArrowRight),
            ] {
                assert_eq!(send(&[press(named, code, false)]), taken, "{named:?}");
            }
            for (event, what) in [
                (escape(false), "closes the submenu"),
                (escape(true), "held down, closes nothing more"),
                (let_go.clone(), "let go of"),
                (escape(false), "closes the menu"),
                (escape(true), "held down, stays with the closed menu"),
                (let_go.clone(), "let go of with the menu closed"),
            ] {
                assert_eq!(send(&[event]), taken, "{what}, in a popover: {in_popover}");
            }
            let (_, told) = send(&[escape(false)]);
            assert_eq!(
                told,
                [if in_popover {
                    Told::Closed
                } else {
                    Told::Behind
                }]
            );

            for event in opening() {
                send(&[event]);
            }
            let last = press(key::Named::End, key::Code::End, false);
            assert_eq!(send(&[last]), taken);
            let enter = |repeat| press(key::Named::Enter, key::Code::Enter, repeat);
            assert_eq!(
                send(&[enter(false)]),
                (vec![Status::Captured], vec![Told::Chosen])
            );
            assert_eq!(
                send(&[enter(true)]),
                taken,
                "held down, in a popover: {in_popover}"
            );
        }
    }

    #[test]
    fn escape_that_dismisses_the_menu_is_not_left_for_the_surface_beneath() {
        let renderer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("executor")
            .block_on(Renderer::new(
                cosmic::iced::Font::default(),
                cosmic::iced::Pixels(14.0),
                Some("tiny-skia"),
            ))
            .expect("headless renderer");
        let window = Size::new(400.0, 400.0);
        let viewport = Rectangle::new(Point::ORIGIN, window);
        let mut element: Element<'_, ()> = surface(widget::menu::items(
            &std::collections::HashMap::new(),
            vec![widget::menu::Item::Button("Action", None, Action)],
        ));
        let widget = element.as_widget_mut();
        let mut tree = Tree::new(&*widget);
        widget.diff(&mut tree);
        let row = widget.layout(&mut tree, &renderer, &layout::Limits::new(window, window));
        let cursor = mouse::Cursor::Available(Point::new(40.0, 40.0));
        let escape = Event::Keyboard(cosmic::iced::keyboard::Event::KeyPressed {
            key: cosmic::iced::keyboard::Key::Named(cosmic::iced::keyboard::key::Named::Escape),
            modified_key: cosmic::iced::keyboard::Key::Named(
                cosmic::iced::keyboard::key::Named::Escape,
            ),
            physical_key: cosmic::iced::keyboard::key::Physical::Code(
                cosmic::iced::keyboard::key::Code::Escape,
            ),
            location: cosmic::iced::keyboard::Location::Standard,
            modifiers: cosmic::iced::keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        });
        let send =
            |widget: &mut dyn Widget<(), Theme, Renderer>, tree: &mut Tree, event: &Event| {
                let mut messages = Vec::new();
                let mut shell = Shell::new(&mut messages);
                widget.update(
                    tree,
                    event,
                    Layout::new(&row),
                    cursor,
                    &renderer,
                    &mut clipboard::Null,
                    &mut shell,
                    &viewport,
                );
                shell.is_event_captured()
            };
        // A closed menu leaves Escape to whatever owns it.
        assert!(!send(widget, &mut tree, &escape));
        send(
            widget,
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
        );
        assert!(
            widget
                .overlay(
                    &mut tree,
                    Layout::new(&row),
                    &renderer,
                    &viewport,
                    Vector::ZERO
                )
                .is_some(),
            "opened menu"
        );
        assert!(send(widget, &mut tree, &escape), "Escape closed the menu");
        assert!(
            widget
                .overlay(
                    &mut tree,
                    Layout::new(&row),
                    &renderer,
                    &viewport,
                    Vector::ZERO
                )
                .is_none(),
            "the menu is closed"
        );
        assert!(!send(widget, &mut tree, &escape));

        // A menu that closes without another `overlay` query, as when its item
        // opens a modal dialog that hides every other overlay, leaves the
        // dialog its first Escape.
        send(
            widget,
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
        );
        assert!(
            widget
                .overlay(
                    &mut tree,
                    Layout::new(&row),
                    &renderer,
                    &viewport,
                    Vector::ZERO
                )
                .is_some(),
            "reopened menu"
        );
        send(
            widget,
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        );
        assert!(
            !send(widget, &mut tree, &escape),
            "Escape after the menu closed unseen belongs to what is beneath"
        );
    }

    #[test]
    fn full_width_rows_keep_popups_inside_the_window() {
        let renderer = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("executor")
            .block_on(Renderer::new(
                cosmic::iced::Font::default(),
                cosmic::iced::Pixels(14.0),
                Some("tiny-skia"),
            ))
            .expect("headless renderer");
        for (window, viewport, positions) in [
            (
                Size::new(400.0, 400.0),
                Rectangle::new(Point::ORIGIN, Size::new(400.0, 400.0)),
                vec![
                    Point::new(20.0, 16.0),
                    Point::new(180.0, 16.0),
                    Point::new(220.0, 16.0),
                    Point::new(390.0, 16.0),
                    Point::new(390.0, 380.0),
                    Point::new(399.75, 399.75),
                ],
            ),
            (
                Size::new(1902.0, 2100.0),
                Rectangle::new(Point::new(1519.0, 0.0), Size::new(383.0, 2100.0)),
                vec![Point::new(1586.0, 299.0), Point::new(1901.75, 299.0)],
            ),
        ] {
            for position in positions {
                let mut element: Element<'_, ()> = surface(widget::menu::items(
                    &std::collections::HashMap::new(),
                    vec![widget::menu::Item::Button("Action", None, Action)],
                ));
                let widget = element.as_widget_mut();
                let mut tree = Tree::new(&*widget);
                widget.diff(&mut tree);
                let row = widget.layout(&mut tree, &renderer, &layout::Limits::new(window, window));
                let mut messages = Vec::new();
                widget.update(
                    &mut tree,
                    &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
                    Layout::new(&row),
                    mouse::Cursor::Available(position),
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &viewport,
                );
                let mut popup = widget
                    .overlay(
                        &mut tree,
                        Layout::new(&row),
                        &renderer,
                        &viewport,
                        Vector::ZERO,
                    )
                    .expect("opened menu");
                let popup_layout = popup.as_overlay_mut().layout(&renderer, window);
                popup.as_overlay_mut().update(
                    &Event::Window(window::Event::RedrawRequested(Instant::now())),
                    Layout::new(&popup_layout),
                    mouse::Cursor::Available(position),
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                );
                let popup_layout = popup.as_overlay_mut().layout(&renderer, window);
                let menu = popup_layout.children().first().expect("measured menu");
                assert!(
                    menu.bounds().is_within(&viewport),
                    "{position:?}: {:?}",
                    menu.bounds()
                );
                let pointer = mouse::Cursor::Available(menu.bounds().center());
                for event in [
                    mouse::Event::ButtonPressed(mouse::Button::Left),
                    mouse::Event::ButtonReleased(mouse::Button::Left),
                ] {
                    popup.as_overlay_mut().update(
                        &Event::Mouse(event),
                        Layout::new(&popup_layout),
                        pointer,
                        &renderer,
                        &mut clipboard::Null,
                        &mut Shell::new(&mut messages),
                    );
                }
                assert_eq!(
                    messages,
                    [()],
                    "the visible popup must remain clickable at {position:?}"
                );
            }
        }
    }

    /// A reader chooses an item by its node, and a disabled one offers nothing.
    #[test]
    fn a_reader_chooses_an_item_of_an_open_menu() {
        use iced_accessibility::accesskit::{Action as A11yAction, ActionRequest, NodeId, TreeId};
        use widget::menu::Item;

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let window = Size::new(900.0, 600.0);
        let viewport = Rectangle::with_size(window);
        let mut element = surface(widget::menu::items(
            &std::collections::HashMap::new(),
            vec![
                Item::Button("Rename…", None, RowAction(7)),
                Item::ButtonDisabled("Copy path", None, RowAction(1)),
                Item::Folder("Worktrees", vec![Item::Button("New…", None, RowAction(2))]),
            ],
        ));
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(window, window),
        );
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
            Layout::new(&node),
            mouse::Cursor::Available(Point::new(20.0, 20.0)),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut Vec::new()),
            &viewport,
        );
        let overlaid = |element: &mut Element<'_, usize>, tree: &mut Tree, event: &Event| {
            let mut popup = element
                .as_widget_mut()
                .overlay(tree, Layout::new(&node), &renderer, &viewport, Vector::ZERO)
                .expect("the menu is open");
            let measured = popup.as_overlay_mut().layout(&renderer, window);
            popup.as_overlay_mut().update(
                event,
                Layout::new(&measured),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut Vec::new()),
            );
        };
        overlaid(
            &mut element,
            &mut tree,
            &Event::Window(window::Event::RedrawRequested(Instant::now())),
        );
        let read = |element: &Element<'_, usize>, tree: &Tree| -> Vec<(NodeId, Node)> {
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), tree, mouse::Cursor::Unavailable)
                .into()
        };
        let find = |nodes: &[(NodeId, Node)], name: &str| {
            nodes
                .iter()
                .find(|(_, node)| node.label() == Some(name))
                .cloned()
        };
        let click = |target: NodeId| {
            Event::A11y(
                Id::from(target.0),
                ActionRequest {
                    action: A11yAction::Click,
                    target_tree: TreeId::ROOT,
                    target_node: target,
                    data: None,
                },
            )
        };
        let choose = |element: &mut Element<'_, usize>, tree: &mut Tree, event: &Event| {
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                tree,
                event,
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            messages
        };
        let nodes = read(&element, &tree);
        let (folder, _) = find(&nodes, "Worktrees").unwrap();
        overlaid(&mut element, &mut tree, &click(folder));
        let nodes = read(&element, &tree);
        assert!(find(&nodes, "New…").is_some(), "the folder opened");

        let (disabled, item) = find(&nodes, "Copy path").unwrap();
        assert!(!item.supports_action(A11yAction::Click));
        assert!(choose(&mut element, &mut tree, &click(disabled)).is_empty());

        let (rename, _) = find(&nodes, "Rename…").unwrap();
        assert_eq!(choose(&mut element, &mut tree, &click(rename)), [7]);
        assert!(read(&element, &tree).is_empty(), "the menu closed");
    }
}

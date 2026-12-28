//! A picker's results as assistive technologies read them: a list box of
//! options, one of them selected, that the picker's search field controls.
//!
//! A picker keeps keyboard focus in its search field while Up, Down and Tab
//! move its highlight between results. Focus alone then tells a screen
//! reader nothing about the highlight, so the field names the highlighted
//! option as its active descendant ([`TextInput::combobox`]), the results
//! sit in a [`listbox`], and each result is an [`option`] that says whether
//! it is the selected one. Build the highlighted result's control with the
//! [`option_id`] the field names, so both refer to the same node.
//!
//! A list whose keys arrive while widget focus stays somewhere else, with
//! no field of its own, such as a switcher held open by a modifier or a menu
//! whose keys its window steers, is a [`held_listbox`] or a [`held_menu`]: it
//! holds the reader's focus as a modal and names its highlighted item as its
//! active descendant, while widget focus waits underneath to be returned to.
//!
//! [`TextInput::combobox`]: super::field::TextInput::combobox

use std::{borrow::Cow, cell::RefCell, collections::HashMap};

use cosmic::iced::advanced::widget::{Id, Operation, Tree, operation};
use cosmic::iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer};
use cosmic::iced::{Event, Length, Rectangle, Size, Vector};
use cosmic::{Element, Renderer, Theme};
use iced_accessibility::{
    A11yId, A11yNode, A11yTree,
    accesskit::{Node, Rect, Role},
};

/// How many names [`option_id`] keeps in each of its two generations.
const GENERATION: usize = 2048;

/// The widget ID named `name`, the same one each time it is asked for.
///
/// An accessibility node takes its ID from its widget's, and `Id::new`
/// numbers each ID it makes afresh, so a control rebuilt with a new
/// `Id::new` for every view is a new node in every snapshot. A field's
/// active descendant must name the same node from one snapshot to the next,
/// or each one would announce the highlighted result again.
///
/// Names asked for lately are kept: a full generation becomes the old one,
/// and a name found there moves back to the new one, so only names unused
/// for a whole generation are forgotten.
pub fn option_id(name: impl Into<Cow<'static, str>>) -> Id {
    #[derive(Default)]
    struct Ids {
        new: HashMap<Cow<'static, str>, Id>,
        old: HashMap<Cow<'static, str>, Id>,
    }
    thread_local! {
        static IDS: RefCell<Ids> = RefCell::new(Ids::default());
    }
    let name = name.into();
    IDS.with_borrow_mut(|ids| {
        if let Some(id) = ids.new.get(&name) {
            return id.clone();
        }
        if ids.new.len() >= GENERATION {
            ids.old = std::mem::take(&mut ids.new);
        }
        let id = ids
            .old
            .remove(&name)
            .unwrap_or_else(|| Id::new(name.clone()));
        ids.new.insert(name, id.clone());
        id
    })
}

/// `content`, a column of [`option`]s and perhaps captions about them, as a
/// list box named `label`. `id` is the one the field that filters the
/// list names as what it controls; make it with [`option_id`].
pub fn listbox<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    id: Id,
    label: impl Into<Cow<'a, str>>,
) -> Element<'a, Message> {
    Element::new(Semantics {
        content: content.into(),
        role: Kind::List {
            role: Role::ListBox,
            id,
            label: Some(label.into()),
            held: None,
        },
        passed: false,
    })
}

/// A [`listbox`] whose keys move its highlight while widget focus stays
/// elsewhere, with no field of its own to name the highlighted option: it
/// holds the reader's focus while it shows, as a modal, and names `active`,
/// the highlighted option's ID from [`option_id`], as its active descendant.
/// Widget focus is untouched, so it is where it was when the list goes, and
/// so is the reader.
pub fn held_listbox<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    id: Id,
    label: impl Into<Cow<'a, str>>,
    active: Option<Id>,
) -> Element<'a, Message> {
    Element::new(Semantics {
        content: content.into(),
        role: Kind::List {
            role: Role::ListBox,
            id,
            label: Some(label.into()),
            held: Some(active),
        },
        passed: false,
    })
}

/// `list`, a [`listbox`] or a [`held_listbox`], as one that several options
/// can be chosen from. Each [`option`] is then selected when it is chosen,
/// wherever the highlight is.
pub fn choosing_many<'a, Message: 'a>(
    list: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(Semantics {
        content: list.into(),
        role: Kind::Many,
        passed: false,
    })
}

/// `content`, a column of [`menu_item`]s, as a menu named `label`.
pub fn menu<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    id: Id,
    label: impl Into<Cow<'a, str>>,
) -> Element<'a, Message> {
    Element::new(Semantics {
        content: content.into(),
        role: Kind::List {
            role: Role::Menu,
            id,
            label: Some(label.into()),
            held: None,
        },
        passed: false,
    })
}

/// A [`menu`] that, like a [`held_listbox`], holds the reader's focus while
/// widget focus stays where the menu was opened from, and names `active`,
/// the highlighted item's ID from [`option_id`], as its active descendant.
pub fn held_menu<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    id: Id,
    label: impl Into<Cow<'a, str>>,
    active: Option<Id>,
) -> Element<'a, Message> {
    Element::new(Semantics {
        content: content.into(),
        role: Kind::List {
            role: Role::Menu,
            id,
            label: Some(label.into()),
            held: Some(active),
        },
        passed: false,
    })
}

/// `content`, a menu row's button, as an item of a [`held_menu`].
pub fn menu_item<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(Semantics {
        content: content.into(),
        role: Kind::Item {
            role: Role::MenuItem,
            selected: None,
            place: None,
        },
        passed: false,
    })
}

/// `content`, a result's button, as an option of a [`listbox`], `selected`
/// when it is the result the picker has highlighted. Its button keeps its
/// name, actions and focus; only what it is changes.
pub fn option<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    selected: bool,
) -> Element<'a, Message> {
    Element::new(Semantics {
        content: content.into(),
        role: Kind::Item {
            role: Role::ListBoxOption,
            selected: Some(selected),
            place: None,
        },
        passed: false,
    })
}

/// An [`option`] of a list box that builds only the options in and near
/// view: it is option `index`, counting from 0, of `count`. A reader takes
/// an option's place in its list from the options it can see, which in such
/// a list are only some of them, so this says where it is among them all.
pub fn option_of<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    selected: bool,
    index: usize,
    count: usize,
) -> Element<'a, Message> {
    Element::new(Semantics {
        content: content.into(),
        role: Kind::Item {
            role: Role::ListBoxOption,
            selected: Some(selected),
            place: Some((index, count)),
        },
        passed: false,
    })
}

/// An [`option_of`] a list box whose options themselves take the keyboard's
/// focus as its keys move among them. The list is then one stop for Tab, at
/// the option those keys go on from, which is `stop`: Tab passes the others.
pub fn walked_option_of<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    selected: bool,
    stop: bool,
    index: usize,
    count: usize,
) -> Element<'a, Message> {
    Element::new(Semantics {
        content: content.into(),
        role: Kind::Item {
            role: Role::ListBoxOption,
            selected: Some(selected),
            place: Some((index, count)),
        },
        passed: !stop,
    })
}

/// `content`, a control for the pointer whose action the keyboard has another
/// way to: Tab passes over it, while a reader still finds it.
pub fn passed_by_tab<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    Element::new(Semantics {
        content: content.into(),
        role: Kind::Own,
        passed: true,
    })
}

enum Kind<'a> {
    /// Whatever the content says it is.
    Own,
    /// A list box that several options can be chosen from.
    Many,
    List {
        /// A list box or a menu.
        role: Role,
        id: Id,
        label: Option<Cow<'a, str>>,
        /// When the list holds the reader's focus, its highlighted item.
        held: Option<Option<Id>>,
    },
    Item {
        /// An option or a menu item.
        role: Role,
        /// Whether an option is the selected one; a menu item is not
        /// selected, only highlighted.
        selected: Option<bool>,
        /// Its index among all of the list's options, and how many there
        /// are, when the list builds only some of them.
        place: Option<(usize, usize)>,
    },
}

struct Semantics<'a, Message> {
    content: Element<'a, Message>,
    role: Kind<'a>,
    /// Whether Tab passes over the controls inside.
    passed: bool,
}

/// An operation on controls that Tab passes over, unless one of them holds
/// the focus it would move on from.
struct Passed<'a>(&'a mut dyn Operation);

impl Operation for Passed<'_> {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        self.0
            .traverse(&mut |operation| operate(&mut Passed(operation)));
    }

    fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
        self.0.container(id, bounds);
    }

    fn scrollable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        content_bounds: Rectangle,
        translation: Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        self.0
            .scrollable(id, bounds, content_bounds, translation, state);
    }

    fn focusable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        self.0.focusable(id, bounds, &mut PassedControl(state));
    }

    fn text_input(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        state: &mut dyn operation::TextInput,
    ) {
        self.0.text_input(id, bounds, state);
    }

    fn text(&mut self, id: Option<&Id>, bounds: Rectangle, text: &str) {
        self.0.text(id, bounds, text);
    }

    fn custom(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
        self.0.custom(id, bounds, state);
    }
}

struct PassedControl<'a>(&'a mut dyn operation::Focusable);

impl operation::Focusable for PassedControl<'_> {
    fn is_focused(&self) -> bool {
        self.0.is_focused()
    }

    fn focus(&mut self) {
        self.0.focus();
    }

    fn unfocus(&mut self) {
        self.0.unfocus();
    }

    fn is_focus_stop(&self) -> bool {
        false
    }

    fn is_control(&self) -> bool {
        self.0.is_control()
    }
}

impl<Message> Widget<Message, Theme, Renderer> for Semantics<'_, Message> {
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let content = self.content.as_widget_mut();
        let tree = &mut tree.children[0];
        if self.passed {
            content.operate(tree, layout, renderer, &mut Passed(operation));
        } else {
            content.operate(tree, layout, renderer, operation);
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
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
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
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut cosmic::iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            layout,
            renderer,
            destinations,
        );
    }

    fn a11y_nodes(&self, layout: Layout<'_>, tree: &Tree, cursor: mouse::Cursor) -> A11yTree {
        let mut accessible = self
            .content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor);
        match &self.role {
            Kind::Own => accessible,
            Kind::Many => {
                if let Some(list) = accessible
                    .root_mut()
                    .iter_mut()
                    .find(|node| node.node().role() == Role::ListBox)
                {
                    list.node_mut().set_multiselectable();
                }
                accessible
            }
            Kind::List {
                role,
                id,
                label,
                held,
            } => {
                let bounds = layout.bounds() - layout.virtual_offset();
                let mut node = Node::new(*role);
                if let Some(label) = label {
                    node.set_label(label.as_ref());
                }
                if let Some(active) = held {
                    // The window publishes a modal as the reader's focus
                    // while widget focus is outside it.
                    node.set_modal();
                    if let Some(active) = active {
                        node.set_active_descendant(A11yId::from(active.clone()).into());
                    }
                }
                node.set_bounds(Rect::new(
                    f64::from(bounds.x),
                    f64::from(bounds.y),
                    f64::from(bounds.x + bounds.width),
                    f64::from(bounds.y + bounds.height),
                ));
                A11yTree::node_with_child_tree(A11yNode::new(node, id.clone()), accessible)
            }
            Kind::Item {
                role,
                selected,
                place,
            } => {
                // The result's own button: the first one its tree leads with.
                if let Some(button) = accessible
                    .root_mut()
                    .iter_mut()
                    .find(|node| node.node().role() == Role::Button)
                {
                    let node = button.node_mut();
                    node.set_role(*role);
                    if let Some(selected) = selected {
                        node.set_selected(*selected);
                    }
                    if let Some((index, count)) = *place {
                        node.set_position_in_set(index);
                        node.set_size_of_set(count);
                    }
                }
                accessible
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_controls::accessibility_probe::headless_renderer;
    use cosmic::widget;
    use iced_accessibility::{IdEq, accesskit::NodeId};

    fn accessible(element: Element<'_, ()>) -> A11yTree {
        let renderer = headless_renderer();
        let mut element = element;
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(400.0, 400.0)),
        );
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable)
    }

    fn node<'t>(tree: &'t A11yTree, id: &Id) -> &'t Node {
        let id = A11yId::from(id.clone());
        tree.root()
            .iter()
            .chain(tree.children())
            .find(|node| IdEq::eq(node.id(), &id))
            .map(A11yNode::node)
            .expect("the node is in the tree")
    }

    /// The results read as a list box whose options say which one is
    /// selected, and each keeps its button's name and click action.
    #[test]
    fn options_in_a_listbox_say_which_one_is_selected() {
        let list = option_id("listbox-test.list");
        let ids = [option_id("listbox-test.a"), option_id("listbox-test.b")];
        let tree = accessible(listbox(
            widget::column::with_children(
                ids.iter()
                    .enumerate()
                    .map(|(index, id)| {
                        option(
                            widget::button::text(format!("Result {index}"))
                                .id(id.clone())
                                .on_press(()),
                            index == 1,
                        )
                    })
                    .collect::<Vec<_>>(),
            ),
            list.clone(),
            "Results",
        ));
        let listbox = node(&tree, &list);
        assert_eq!(listbox.role(), Role::ListBox);
        assert_eq!(listbox.label(), Some("Results"));
        assert_eq!(
            listbox.children(),
            ids.iter()
                .map(|id| NodeId::from(A11yId::from(id.clone())))
                .collect::<Vec<_>>()
        );
        for (index, id) in ids.iter().enumerate() {
            let option = node(&tree, id);
            assert_eq!(option.role(), Role::ListBoxOption);
            assert_eq!(option.is_selected(), Some(index == 1));
            assert_eq!(option.label(), Some(format!("Result {index}").as_str()));
            assert!(option.supports_action(iced_accessibility::accesskit::Action::Click));
        }
    }

    /// An option of a list that builds only some of its options says where
    /// it is among them all, not among those built.
    #[test]
    fn an_option_of_a_partly_built_list_says_where_it_is_among_them_all() {
        let id = option_id("listbox-test.placed");
        let tree = accessible(listbox(
            widget::column::with_children(vec![option_of(
                widget::button::text("Result 40")
                    .id(id.clone())
                    .on_press(()),
                true,
                40,
                120,
            )]),
            option_id("listbox-test.placed-list"),
            "Results",
        ));
        let option = node(&tree, &id);
        assert_eq!(option.role(), Role::ListBoxOption);
        assert_eq!(option.position_in_set(), Some(40));
        assert_eq!(option.size_of_set(), Some(120));
    }

    /// The options that Tab passes stay controls the application can focus,
    /// and one that holds the focus is where Tab goes on from.
    #[test]
    fn tab_stops_once_in_a_list_box_whose_options_take_the_focus() {
        use operation::focusable::{focus, focus_next};
        let ids = ["a", "b", "c"].map(|name| option_id(format!("listbox-test.walked-{name}")));
        let after = option_id("listbox-test.walked-after");
        let renderer = headless_renderer();
        let options = ids.iter().enumerate().map(|(index, id)| {
            walked_option_of(
                widget::button::text("Result").id(id.clone()).on_press(()),
                false,
                index == 1,
                index,
                3,
            )
        });
        let mut element: Element<'_, ()> = widget::column::with_children(
            options
                .chain([widget::button::text("After")
                    .id(after.clone())
                    .on_press(())
                    .into()])
                .collect::<Vec<_>>(),
        )
        .into();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(400.0, 400.0)),
        );
        let mut operate = |operation: &mut dyn Operation| {
            element
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, operation);
        };
        let focused = |operate: &mut dyn FnMut(&mut dyn Operation)| -> Vec<Id> {
            let mut found = Focused::default();
            operate(&mut found);
            found.0
        };
        let tab = |operate: &mut dyn FnMut(&mut dyn Operation)| {
            let mut next: Box<dyn Operation> = Box::new(focus_next::<()>());
            loop {
                operate(next.as_mut());
                match next.finish() {
                    operation::Outcome::Chain(chained) => next = chained,
                    _ => break,
                }
            }
        };
        tab(&mut operate);
        assert_eq!(focused(&mut operate), [ids[1].clone()]);
        tab(&mut operate);
        assert_eq!(focused(&mut operate), [after.clone()]);
        operate(&mut focus::<()>(ids[0].clone()));
        assert_eq!(focused(&mut operate), [ids[0].clone()]);
        tab(&mut operate);
        assert_eq!(focused(&mut operate), [ids[1].clone()]);
    }

    /// An option Tab passes over still says which of what it holds is text, so
    /// no caller takes a click on its words for one on a control.
    #[test]
    fn a_passed_option_still_tells_text_from_controls() {
        #[derive(Default)]
        struct Controls(Vec<bool>);

        impl Operation for Controls {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }

            fn focusable(
                &mut self,
                _id: Option<&Id>,
                _bounds: Rectangle,
                state: &mut dyn operation::Focusable,
            ) {
                self.0.push(state.is_control());
            }
        }

        let renderer = headless_renderer();
        let mut element: Element<'_, ()> = walked_option_of(
            widget::row::with_children(vec![
                widget::selectable_text("Result").into(),
                widget::button::text("Open").on_press(()).into(),
            ]),
            false,
            false,
            0,
            2,
        );
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(400.0, 400.0)),
        );
        let mut controls = Controls::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut controls);
        assert_eq!(controls.0, [false, true]);
    }

    /// The controls that hold the focus.
    #[derive(Default)]
    struct Focused(Vec<Id>);

    impl Operation for Focused {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }

        fn focusable(
            &mut self,
            id: Option<&Id>,
            _bounds: Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if state.is_focused() {
                self.0.extend(id.cloned());
            }
        }
    }

    /// A held list box is a modal naming its highlighted option, so the
    /// window gives it the reader's focus; with nothing highlighted it names
    /// none.
    #[test]
    fn a_held_listbox_is_a_modal_naming_its_highlighted_option() {
        let list = option_id("listbox-test.held");
        let ids = [
            option_id("listbox-test.held.a"),
            option_id("listbox-test.held.b"),
        ];
        let held = |active: Option<Id>| {
            accessible(held_listbox(
                widget::column::with_children(
                    ids.iter()
                        .enumerate()
                        .map(|(index, id)| {
                            option(
                                widget::button::text(format!("Result {index}"))
                                    .id(id.clone())
                                    .on_press(()),
                                Some(id) == active.as_ref(),
                            )
                        })
                        .collect::<Vec<_>>(),
                ),
                list.clone(),
                "Workspaces",
                active,
            ))
        };
        let tree = held(Some(ids[1].clone()));
        let shown = node(&tree, &list);
        assert_eq!(shown.role(), Role::ListBox);
        assert!(shown.is_modal());
        assert_eq!(
            shown.active_descendant(),
            Some(NodeId::from(A11yId::from(ids[1].clone())))
        );
        assert_eq!(node(&tree, &ids[1]).is_selected(), Some(true));
        let tree = held(None);
        assert!(node(&tree, &list).is_modal());
        assert_eq!(node(&tree, &list).active_descendant(), None);
        // A picker's list box, which its field names, is no modal.
        let tree = accessible(listbox(
            widget::column::with_children(Vec::<Element<'_, ()>>::new()),
            list.clone(),
            "Results",
        ));
        assert!(!node(&tree, &list).is_modal());
    }

    /// A held menu's rows are menu items, which say nothing of selection.
    #[test]
    fn a_held_menu_names_its_highlighted_item() {
        let menu = option_id("listbox-test.menu");
        let ids = [
            option_id("listbox-test.menu.a"),
            option_id("listbox-test.menu.b"),
        ];
        let tree = accessible(held_menu(
            widget::column::with_children(
                ids.iter()
                    .map(|id| menu_item(widget::button::text("Copy").id(id.clone()).on_press(())))
                    .collect::<Vec<_>>(),
            ),
            menu.clone(),
            "Context menu",
            Some(ids[0].clone()),
        ));
        let node_of = |id: &Id| node(&tree, id);
        assert_eq!(node_of(&menu).role(), Role::Menu);
        assert_eq!(node_of(&menu).label(), Some("Context menu"));
        assert!(node_of(&menu).is_modal());
        assert_eq!(
            node_of(&menu).active_descendant(),
            Some(NodeId::from(A11yId::from(ids[0].clone())))
        );
        for id in &ids {
            assert_eq!(node_of(id).role(), Role::MenuItem);
            assert_eq!(node_of(id).is_selected(), None);
        }
    }

    /// An option's ID names the same node in every snapshot, so the field's
    /// active descendant changes only when the highlight does.
    #[test]
    fn an_option_id_is_the_same_node_each_time_it_is_asked_for() {
        let first = NodeId::from(A11yId::from(option_id("listbox-test.same")));
        let again = NodeId::from(A11yId::from(option_id(String::from("listbox-test.same"))));
        let other = NodeId::from(A11yId::from(option_id("listbox-test.other")));
        assert_eq!(first, again);
        assert_ne!(first, other);
    }
}

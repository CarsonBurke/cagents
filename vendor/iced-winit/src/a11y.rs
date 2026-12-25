use crate::Control;
use crate::futures::futures::channel::mpsc;

use iced_accessibility::accesskit::{
    ActivationHandler, Node, NodeId, Role, Tree, TreeId, TreeUpdate,
};
use iced_runtime::core;

pub struct WinitActivationHandler {
    pub event_loop: winit::event_loop::EventLoopProxy,
    pub proxy: mpsc::UnboundedSender<Control>,
    pub title: String,
    pub id: core::window::Id,
    pub node_id: u64,
}

impl ActivationHandler for WinitActivationHandler {
    fn request_initial_tree(
        &mut self,
    ) -> Option<iced_accessibility::accesskit::TreeUpdate> {
        send_control(
            &self.proxy,
            Control::AccessibilityEnabled(self.id, true),
            || self.event_loop.wake_up(),
        );
        Some(activation_tree(self.node_id, self.title.clone()))
    }
}

pub struct WinitActionHandler {
    pub event_loop: winit::event_loop::EventLoopProxy,
    pub id: core::window::Id,
    pub proxy: mpsc::UnboundedSender<Control>,
}

impl iced_accessibility::accesskit::ActionHandler for WinitActionHandler {
    fn do_action(
        &mut self,
        request: iced_accessibility::accesskit::ActionRequest,
    ) {
        send_control(
            &self.proxy,
            Control::Accessibility(self.id, request),
            || self.event_loop.wake_up(),
        );
    }
}

pub struct WinitDeactivationHandler {
    pub event_loop: winit::event_loop::EventLoopProxy,
    pub id: core::window::Id,
    pub proxy: mpsc::UnboundedSender<Control>,
}

impl iced_accessibility::accesskit::DeactivationHandler
    for WinitDeactivationHandler
{
    fn deactivate_accessibility(&mut self) {
        send_control(
            &self.proxy,
            Control::AccessibilityEnabled(self.id, false),
            || self.event_loop.wake_up(),
        );
    }
}

// Native accessibility callbacks can run off the event-loop thread. The
// runner polls this control queue with a noop waker, so enqueueing alone cannot
// wake an idle window. Wake only after admission, keeping the message available
// when the event loop resumes; a retired runner needs no further wakeup.
fn send_control(
    proxy: &mpsc::UnboundedSender<Control>,
    control: Control,
    wake: impl FnOnce(),
) {
    if proxy.unbounded_send(control).is_ok() {
        wake();
    }
}

fn activation_tree(node_id: u64, title: String) -> TreeUpdate {
    let root = NodeId(node_id);
    let mut node = Node::new(Role::Window);
    node.set_label(title);
    TreeUpdate {
        tree_id: TreeId::ROOT,
        nodes: vec![(root, node)],
        tree: Some(Tree::new(root)),
        focus: root,
    }
}

/// Read the current widget focus without changing it.
#[derive(Default)]
pub(crate) struct Focused {
    pub id: Option<core::widget::Id>,
}

impl core::widget::Operation for Focused {
    fn traverse(
        &mut self,
        operate: &mut dyn FnMut(&mut dyn core::widget::Operation),
    ) {
        operate(self);
    }

    fn focusable(
        &mut self,
        id: Option<&core::widget::Id>,
        _bounds: core::Rectangle,
        state: &mut dyn core::widget::operation::Focusable,
    ) {
        if state.is_focused() {
            self.id = id.cloned();
        }
    }
}

/// Publish a complete snapshot. Match semantic IDs against the emitted nodes:
/// a rebuilt custom ID can carry a new numeric value while naming the same widget.
pub(crate) fn tree_update(
    root: u64,
    title: String,
    widgets: iced_accessibility::A11yTree,
    focused: Option<core::widget::Id>,
    scale_factor: f64,
) -> TreeUpdate {
    use iced_accessibility::{A11yId, IdEq};
    let root = NodeId(root);
    let focus = focused
        .map(A11yId::from)
        .and_then(|focused| {
            widgets
                .root()
                .iter()
                .chain(widgets.children())
                // Keep widget focus for a clipped control so it can return,
                // but publish only focus that is visible in this snapshot.
                .find(|node| {
                    IdEq::eq(node.id(), &focused) && !node.node().is_hidden()
                })
                .map(|node| NodeId::from(node.id().clone()))
        })
        .unwrap_or(root);
    let focus = modal_focus(&widgets, focus).unwrap_or(focus);
    let mut window = Node::new(Role::Window);
    window.set_label(title);
    window.set_transform(iced_accessibility::accesskit::Affine::scale(
        scale_factor,
    ));
    window.set_children(
        widgets
            .root()
            .iter()
            .map(|node| NodeId::from(node.id().clone()))
            .collect::<Vec<_>>(),
    );
    let mut nodes: Vec<_> = widgets.into();
    nodes.push((root, window));
    TreeUpdate {
        tree_id: TreeId::ROOT,
        nodes,
        tree: Some(Tree::new(root)),
        focus,
    }
}

/// cagents patch: the node a displayed modal holds the reader's focus on,
/// when `focus`, the widget focus, is outside it.
///
/// A modal, such as a switcher or a menu whose keys the application steers,
/// owns the keyboard while widget focus stays where it was underneath, so
/// that focus returns there unchanged when the modal goes. Its reader must
/// still be in the modal, as ARIA asks of a modal's author, so the modal
/// node itself is published as focused; it names its highlighted item as
/// its active descendant. Of several, as an open list in a dialog, the inner
/// one holds it, and of others the last found.
fn modal_focus(widgets: &iced_accessibility::A11yTree, focus: NodeId) -> Option<NodeId> {
    let nodes = || widgets.root().iter().chain(widgets.children());
    let modals: Vec<NodeId> = nodes()
        .filter(|node| node.node().is_modal() && !node.node().is_hidden())
        .map(|node| NodeId::from(node.id().clone()))
        .collect();
    if modals.is_empty() {
        return None;
    }
    let children: std::collections::HashMap<NodeId, &[NodeId]> = nodes()
        .map(|node| (NodeId::from(node.id().clone()), node.node().children()))
        .collect();
    // Whether something beneath `modal` answers to `wanted`.
    let holds = |modal: NodeId, wanted: &dyn Fn(NodeId) -> bool| {
        let mut pending = children.get(&modal).copied().unwrap_or_default().to_vec();
        while let Some(node) = pending.pop() {
            if wanted(node) {
                return true;
            }
            pending.extend(children.get(&node).copied().unwrap_or_default());
        }
        false
    };
    let modal = modals
        .iter()
        .copied()
        .rfind(|modal| !holds(*modal, &|node| modals.contains(&node)))?;
    // The modal itself, or a control inside it, that has widget focus keeps it.
    (modal != focus && !holds(modal, &|node| node == focus)).then_some(modal)
}

/// cagents patch: which surfaces tell the reader they have focus.
///
/// A reader hears focus only from a surface that says it is focused, and a
/// surface says so when the platform gives it the keyboard. Two kinds of popup
/// have the reader's attention without it, and are the focused surface in
/// their window's stead while its window, or a popup of it, has the keyboard:
///
/// - one its window's keys are routed to (see
///   [`KeyboardGrabs`](crate::platform_specific)), such as a dialog or a
///   command palette, whose own control is the one being typed into;
/// - one that shows a modal, which holds the reader's focus (see
///   [`modal_focus`]), such as a menu whose keys its window steers.
///
/// Where there are several, it is the one that became so last, as a list
/// opened from a dialog is. When that one lets go or closes, the one before
/// it is focused again, or the window, which brings the reader back to its
/// focused control.
#[derive(Debug, Default)]
pub(crate) struct HostFocus {
    /// Each popup's window.
    owners: std::collections::HashMap<core::window::Id, core::window::Id>,
    /// The surfaces the platform says have the keyboard.
    keyboard: std::collections::HashSet<core::window::Id>,
    /// The popups that show a modal.
    claims: std::collections::HashSet<core::window::Id>,
    /// The popups their windows' keys are routed to.
    routed: std::collections::HashSet<core::window::Id>,
    /// The popups in either set, in the order they came to be focused in
    /// their windows' stead.
    stand_ins: Vec<core::window::Id>,
    /// What each surface was last told.
    told: std::collections::HashMap<core::window::Id, bool>,
}

impl HostFocus {
    /// A surface with an adapter, a popup of window `owner` if it has one.
    pub(crate) fn add(&mut self, id: core::window::Id, owner: Option<core::window::Id>) {
        // A new adapter starts unfocused, whatever an earlier one was told.
        self.remove(id);
        if let Some(owner) = owner {
            let _ = self.owners.insert(id, owner);
        }
    }

    /// Forgets surface `id`, whose adapter is gone.
    pub(crate) fn remove(&mut self, id: core::window::Id) {
        self.release(id);
        let _ = self.owners.remove(&id);
        let _ = self.keyboard.remove(&id);
        let _ = self.told.remove(&id);
    }

    /// Popup `id` is closing, so it stands in for its window no longer.
    pub(crate) fn release(&mut self, id: core::window::Id) {
        let _ = self.claims.remove(&id);
        let _ = self.routed.remove(&id);
        self.stand_ins.retain(|popup| *popup != id);
    }

    /// The platform gave surface `id` the keyboard or took it.
    pub(crate) fn keyboard(&mut self, id: core::window::Id, focused: bool) {
        if focused {
            let _ = self.keyboard.insert(id);
        } else {
            let _ = self.keyboard.remove(&id);
        }
    }

    /// Whether surface `id`'s tree holds the reader's focus on a modal. Only
    /// a popup's changes which surface is focused.
    pub(crate) fn claims(&mut self, id: core::window::Id, claims: bool) {
        if claims && self.owners.contains_key(&id) {
            let _ = self.claims.insert(id);
            if !self.stand_ins.contains(&id) {
                self.stand_ins.push(id);
            }
        } else if self.claims.remove(&id) && !self.routed.contains(&id) {
            self.stand_ins.retain(|popup| *popup != id);
        }
    }

    /// The keys of popup `id`'s window go to it from now on, ahead of any
    /// other popup they went to.
    pub(crate) fn routes(&mut self, id: core::window::Id) {
        if self.owners.contains_key(&id) {
            let _ = self.routed.insert(id);
            self.stand_ins.retain(|popup| *popup != id);
            self.stand_ins.push(id);
        }
    }

    fn focused(&self, id: core::window::Id) -> bool {
        // A compositor may move the keyboard to a popup late or not at all,
        // so what has it stands for its window and every popup of it.
        let window = |id: &core::window::Id| self.owners.get(id).copied().unwrap_or(*id);
        let own = window(&id);
        match self.stand_ins.iter().rfind(|popup| window(popup) == own) {
            Some(stand_in) => {
                *stand_in == id && self.keyboard.iter().any(|held| window(held) == own)
            }
            None => self.keyboard.contains(&id),
        }
    }

    /// What to tell each surface in `ids` whose focus changed since it was
    /// last told, those losing it first, so the reader never hears two
    /// surfaces focused at once.
    pub(crate) fn changes(
        &mut self,
        ids: impl IntoIterator<Item = core::window::Id>,
    ) -> Vec<(core::window::Id, bool)> {
        let mut changes: Vec<_> = ids
            .into_iter()
            .filter_map(|id| {
                let focused = self.focused(id);
                (self.told.get(&id).copied().unwrap_or(false) != focused)
                    .then_some((id, focused))
            })
            .collect();
        changes.sort_by_key(|(_, focused)| *focused);
        for (id, focused) in &changes {
            let _ = self.told.insert(*id, *focused);
        }
        changes
    }
}

/// Whether `update` shows a modal, on which or in which the reader's focus is:
/// see [`modal_focus`]. As the focus goes from a dialog to a control in it,
/// the dialog's surface keeps the reader.
pub(crate) fn shows_modal(update: &TreeUpdate) -> bool {
    update
        .nodes
        .iter()
        .any(|(_, node)| node.is_modal() && !node.is_hidden())
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced_accessibility::{A11yTree, Id};

    /// A modal list named `list`, over the window's focused field `field`,
    /// with one option, `option`; with `focused` inside the list when asked.
    fn modal_over_field(
        field: &Id,
        list: &Id,
        option: &Id,
    ) -> A11yTree {
        use iced_accessibility::A11yNode;
        let mut modal = Node::new(Role::ListBox);
        modal.set_modal();
        A11yTree::join(
            [
                A11yTree::leaf(Node::new(Role::TextInput), field.clone()),
                A11yTree::node_with_child_tree(
                    A11yNode::new(modal, list.clone()),
                    A11yTree::leaf(Node::new(Role::ListBoxOption), option.clone()),
                ),
            ]
            .into_iter(),
        )
    }

    #[test]
    fn a_popup_holding_a_modal_is_focused_in_its_windows_stead() {
        let (window, popup, other) = (
            core::window::Id::unique(),
            core::window::Id::unique(),
            core::window::Id::unique(),
        );
        let mut host = HostFocus::default();
        host.add(window, None);
        host.add(popup, Some(window));
        host.add(other, None);
        let all = [window, popup, other];
        host.keyboard(window, true);
        assert_eq!(host.changes(all), vec![(window, true)]);
        // The popup opens; it tells the reader nothing until it holds a modal.
        assert_eq!(host.changes(all), vec![]);
        host.claims(popup, true);
        assert_eq!(host.changes(all), vec![(window, false), (popup, true)]);
        // A window without the keyboard lends its popup nothing.
        host.keyboard(window, false);
        assert_eq!(host.changes(all), vec![(popup, false)]);
        host.keyboard(window, true);
        assert_eq!(host.changes(all), vec![(popup, true)]);
        // A modal in a window, rather than a popup, moves no surface's focus.
        host.claims(other, true);
        assert_eq!(host.changes(all), vec![]);
        // Letting go, or closing, gives the window back its focus.
        host.claims(popup, false);
        assert_eq!(host.changes(all), vec![(popup, false), (window, true)]);
        host.claims(popup, true);
        assert_eq!(host.changes(all), vec![(window, false), (popup, true)]);
        host.remove(popup);
        assert_eq!(host.changes([window, other]), vec![(window, true)]);
    }

    #[test]
    fn a_popup_that_gets_its_windows_keys_is_focused_in_its_stead() {
        let (window, dialog, list) = (
            core::window::Id::unique(),
            core::window::Id::unique(),
            core::window::Id::unique(),
        );
        let mut host = HostFocus::default();
        let all = [window, dialog, list];
        host.add(window, None);
        host.keyboard(window, true);
        assert_eq!(host.changes(all), vec![(window, true)]);
        // A dialog, whose tree has its own focused control and no steered modal.
        host.add(dialog, Some(window));
        host.routes(dialog);
        assert_eq!(host.changes(all), vec![(window, false), (dialog, true)]);
        // A list opened from it speaks until it closes, wherever the
        // compositor has the keyboard by then.
        host.add(list, Some(window));
        host.claims(list, true);
        assert_eq!(host.changes(all), vec![(dialog, false), (list, true)]);
        host.keyboard(window, false);
        host.keyboard(dialog, true);
        assert_eq!(host.changes(all), vec![]);
        host.release(list);
        assert_eq!(host.changes(all), vec![(list, false), (dialog, true)]);
        host.remove(list);
        // A dialog whose modal lets go still has the keys.
        host.claims(dialog, true);
        host.claims(dialog, false);
        assert_eq!(host.changes(all), vec![]);
        // Another application's window takes the keyboard and gives it back.
        host.keyboard(dialog, false);
        assert_eq!(host.changes(all), vec![(dialog, false)]);
        host.keyboard(window, true);
        assert_eq!(host.changes(all), vec![(dialog, true)]);
        host.release(dialog);
        assert_eq!(host.changes(all), vec![(dialog, false), (window, true)]);
    }

    #[test]
    fn a_modal_holds_the_readers_focus_while_widget_focus_stays_beneath() {
        let root = core::id::window_node_id();
        let (field, list, option) = (Id::unique(), Id::unique(), Id::unique());
        let node = |id: &Id| NodeId::from(iced_accessibility::A11yId::from(id.clone()));

        let update = tree_update(
            root,
            String::new(),
            modal_over_field(&field, &list, &option),
            Some(field.clone()),
            1.0,
        );
        assert_eq!(update.focus, node(&list));
        assert!(shows_modal(&update));

        // A control inside the modal keeps its own focus.
        let update = tree_update(
            root,
            String::new(),
            modal_over_field(&field, &list, &option),
            Some(option.clone()),
            1.0,
        );
        assert_eq!(update.focus, node(&option));
        assert!(shows_modal(&update));

        // A list open in a dialog holds it rather than the dialog, which has
        // it again once the list lets go.
        let dialog = Id::unique();
        let in_dialog = |content| {
            let mut node = Node::new(Role::Dialog);
            node.set_modal();
            let dialog = iced_accessibility::A11yNode::new(node, dialog.clone());
            A11yTree::node_with_child_tree(
                iced_accessibility::A11yNode::new(Node::new(Role::Group), Id::unique()),
                A11yTree::node_with_child_tree(dialog, content),
            )
        };
        let content = modal_over_field(&field, &list, &option);
        let update =
            tree_update(root, String::new(), in_dialog(content), Some(field.clone()), 1.0);
        assert_eq!(update.focus, node(&list));
        let content = A11yTree::leaf(Node::new(Role::TextInput), field.clone());
        let update =
            tree_update(root, String::new(), in_dialog(content), Some(field.clone()), 1.0);
        assert_eq!(update.focus, node(&field));
        let content = A11yTree::leaf(Node::new(Role::TextInput), field.clone());
        let update = tree_update(root, String::new(), in_dialog(content), None, 1.0);
        assert_eq!(update.focus, node(&dialog));

        // Once the modal goes, the reader is back on the field.
        let update = tree_update(
            root,
            String::new(),
            A11yTree::leaf(Node::new(Role::TextInput), field.clone()),
            Some(field.clone()),
            1.0,
        );
        assert_eq!(update.focus, node(&field));
        assert!(!shows_modal(&update));
    }

    #[test]
    fn publishes_children_and_resolves_rebuilt_focus_id() {
        let root = core::id::window_node_id();
        let emitted = Id::new("composer");
        let focused = Id::new("composer");
        let widgets =
            A11yTree::leaf(Node::new(Role::TextInput), emitted.clone());
        let update =
            tree_update(root, "Workspace".into(), widgets, Some(focused), 1.0);
        assert_eq!(
            update.focus,
            NodeId::from(iced_accessibility::A11yId::from(emitted))
        );
        assert_eq!(update.nodes.len(), 2);
        assert_eq!(update.nodes[1].1.children(), &[update.focus]);
        assert_eq!(update.nodes[1].1.label(), Some("Workspace"));
    }

    #[test]
    fn clipped_retained_focus_uses_window_until_target_returns() {
        use iced_accessibility::A11yNode;

        let root = core::id::window_node_id();
        for nested in [false, true] {
            let emitted = Id::new("clipped-workspace-control");
            let focused = Id::new("clipped-workspace-control");
            let emitted_id =
                NodeId::from(iced_accessibility::A11yId::from(emitted.clone()));
            let widgets = |hidden: bool| {
                let mut node = Node::new(Role::TextInput);
                if hidden {
                    node.set_hidden();
                }
                let target = A11yTree::leaf(node, emitted.clone());
                if nested {
                    A11yTree::node_with_child_tree(
                        A11yNode::new(Node::new(Role::Group), Id::unique()),
                        target,
                    )
                } else {
                    target
                }
            };

            let clipped = tree_update(
                root,
                String::new(),
                widgets(true),
                Some(focused.clone()),
                1.5,
            );
            assert_eq!(clipped.focus, NodeId(root));
            assert!(
                clipped.nodes.iter().any(|(id, node)| {
                    *id == emitted_id && node.is_hidden()
                })
            );

            // Camera/slot changes must not require a new focus operation or
            // discard the retained widget's original accessibility identity.
            let returned = tree_update(
                root,
                String::new(),
                widgets(false),
                Some(focused),
                1.5,
            );
            assert_eq!(returned.focus, emitted_id);
        }
    }

    #[test]
    fn missing_focus_falls_back_to_the_stable_window_root() {
        let root = core::id::window_node_id();
        let update = tree_update(
            root,
            String::new(),
            Default::default(),
            Some(Id::unique()),
            1.0,
        );
        assert_eq!(update.focus, NodeId(root));
        assert!(update.nodes[0].1.children().is_empty());
    }

    #[test]
    fn activation_keeps_the_adapter_root_and_title() {
        let node_id = core::id::window_node_id();
        let tree = activation_tree(node_id, "Window".into());
        assert_eq!(tree.focus, NodeId(node_id));
        assert_eq!(tree.nodes[0].0, NodeId(node_id));
        assert_eq!(tree.nodes[0].1.label(), Some("Window"));
    }

    #[test]
    fn native_control_is_available_when_the_idle_loop_is_woken() {
        let (proxy, mut receiver) = mpsc::unbounded();
        let id = core::window::Id::unique();
        send_control(&proxy, Control::AccessibilityEnabled(id, true), || {
            assert!(matches!(
                receiver.try_next().unwrap(),
                Some(Control::AccessibilityEnabled(window, true)) if window == id
            ));
        });
        assert!(receiver.try_next().is_err());
    }

    #[test]
    fn retired_native_control_queue_does_not_wake_the_event_loop() {
        let (proxy, receiver) = mpsc::unbounded();
        drop(receiver);
        send_control(
            &proxy,
            Control::AccessibilityEnabled(core::window::Id::unique(), false),
            || panic!("closed runner must not be woken"),
        );
    }
}

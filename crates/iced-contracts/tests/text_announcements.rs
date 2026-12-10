#![cfg(target_os = "linux")]

use accesskit_atspi_common::{
    Adapter, AdapterCallback, AppContext, Event, InterfaceSet, NodeId, NodeIdOrRoot, ObjectEvent,
    WindowBounds,
};
use iced_accessibility::accesskit::{
    ActionHandler, ActionRequest, Live, Node, NodeId as TreeNodeId, Rect, Role, Tree, TreeId,
    TreeUpdate,
};
use iced_core::widget::{Text, Tree as WidgetTree};
use iced_core::{Layout, Size, Theme, Widget, layout, mouse};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct Announcements(Arc<Mutex<Vec<(NodeId, String)>>>);

impl AdapterCallback for Announcements {
    fn register_interfaces(&self, _: &Adapter, _: NodeId, _: InterfaceSet) {}

    fn unregister_interfaces(&self, _: &Adapter, _: NodeId, _: InterfaceSet) {}

    fn emit_event(&self, _: &Adapter, event: Event) {
        if let Event::Object {
            target: NodeIdOrRoot::Node(id),
            event: ObjectEvent::Announcement(message, _),
        } = event
        {
            self.0.lock().unwrap().push((id, message));
        }
    }
}

impl Announcements {
    fn take(&self) -> Vec<(NodeId, String)> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

struct NoActions;

impl ActionHandler for NoActions {
    fn do_action(&mut self, _: ActionRequest) {}
}

fn text_node(text: &Text<'_, Theme, ()>) -> Node {
    let widget: &dyn Widget<(), Theme, ()> = text;
    let layout = layout::Node::new(Size::new(80.0, 24.0));
    let tree = widget.a11y_nodes(
        Layout::new(&layout),
        &WidgetTree::new(widget),
        mouse::Cursor::Unavailable,
    );
    let [leaf] = tree.root().as_slice() else {
        panic!("expected one text node");
    };
    assert!(tree.children().is_empty());
    leaf.node().clone()
}

const WINDOW: TreeNodeId = TreeNodeId(0);
const LABEL: TreeNodeId = TreeNodeId(1);
const STATUS: TreeNodeId = TreeNodeId(2);

fn update(label: Option<&str>, status: Option<&str>) -> TreeUpdate {
    let mut window = Node::new(Role::Window);
    let mut nodes = Vec::new();
    if let Some(label) = label {
        nodes.push((LABEL, text_node(&Text::new(label))));
    }
    if let Some(status) = status {
        nodes.push((STATUS, text_node(&Text::new(status).live(Live::Polite))));
    }
    window.set_children(nodes.iter().map(|(id, _)| *id).collect::<Vec<_>>());
    nodes.push((WINDOW, window));
    TreeUpdate {
        nodes,
        tree: Some(Tree::new(WINDOW)),
        tree_id: TreeId::ROOT,
        focus: WINDOW,
    }
}

#[test]
fn ordinary_text_stays_readable_without_becoming_a_live_region() {
    let node = text_node(&Text::new("1 minute ago").selectable());
    assert_eq!(node.role(), Role::Paragraph);
    assert_eq!(node.label(), Some("1 minute ago"));
    assert_eq!(node.bounds(), Some(Rect::new(0.0, 0.0, 80.0, 24.0)));
    assert_eq!(node.live(), None);
}

#[test]
fn only_opted_in_text_announces_on_insert_and_rename() {
    let app = AppContext::new(Some("Text announcements".into()));
    let announcements = Announcements::default();
    let mut adapter = Adapter::new(
        &app,
        announcements.clone(),
        update(None, None),
        true,
        WindowBounds::default(),
        NoActions,
    );

    adapter.update(update(Some("1 minute ago"), Some("Working")));
    let window = adapter.platform_node(adapter.root_id());
    let label = window.child_at_index(0).unwrap().unwrap();
    let status = window.child_at_index(1).unwrap().unwrap();
    assert_eq!(adapter.platform_node(label).name().unwrap(), "1 minute ago");
    assert_eq!(announcements.take(), [(status, "Working".into())]);

    adapter.update(update(Some("2 minutes ago"), Some("Working")));
    assert_eq!(
        adapter.platform_node(label).name().unwrap(),
        "2 minutes ago"
    );
    assert!(announcements.take().is_empty());

    adapter.update(update(Some("2 minutes ago"), Some("Done")));
    assert_eq!(announcements.take(), [(status, "Done".into())]);
}

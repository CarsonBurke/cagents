//! Exercise the real widget and hosted client through a private Unix socket.
//! The fake peer records decoded production requests; fences are ordered input
//! sent directly by the test, never widget events or real PTY input.
use super::*;
use cagents::{
    model::{BootId, HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe, TerminalId},
    terminal::ipc::{
        ClientEnvelope, ClientRequest, FrameCodec, FrameError, MAX_FRAME_BYTES, PROTOCOL_VERSION,
        ServerEnvelope, ServerMessage, ServerResponse, TerminalDescriptor, write_frame,
    },
};
use cagents_terminal_client::HostedTerminalHandle;
use cosmic::iced::advanced::renderer::Headless;
use iced_accessibility::{
    A11yId,
    accesskit::{Action, ActionData, ActionRequest, TreeId},
};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    thread,
};

#[derive(Clone, Debug, PartialEq)]
enum Message {
    Review(bool),
    Focus,
    Shortcut,
    Paste,
}
pub(super) struct Peer {
    _directory: tempfile::TempDir,
    pub(super) handle: HostedTerminalHandle,
    requests: crossbeam_channel::Receiver<ClientRequest>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Peer {
    pub(super) fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("review.sock");
        let listener = cagents::descriptor::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let id = TerminalId::new();
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("review-test-session"),
            boot_id: BootId::new("review-test-boot"),
            host_incarnation: HostIncarnation::new("review-test-host"),
        };
        let descriptor = TerminalDescriptor::relaunchable(
            id,
            LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: Vec::new(),
                working_directory: "/".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            None,
        );
        let handle =
            HostedTerminalHandle::connect_at(socket, id, Some(proof.clone()), |_| {}).unwrap();
        let (tx, requests) = crossbeam_channel::unbounded();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut stream = loop {
                match cagents::descriptor::accept(&listener) {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "hosted client did not connect");
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(error) => panic!("accept private peer: {error}"),
                }
            };
            stream
                .set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
            let mut connected = false;
            while !stopping.load(Ordering::Relaxed) {
                let request: ClientEnvelope = match codec.read(&mut stream) {
                    Ok(Some(request)) => request,
                    Ok(None) => break,
                    Err(FrameError::Io(error))
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        continue;
                    }
                    Err(error) => panic!("decode production request: {error}"),
                };
                let response = if !connected {
                    assert!(matches!(request.request, ClientRequest::Connect { .. }));
                    connected = true;
                    let mut descriptor = descriptor.clone();
                    descriptor.attached = true;
                    ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: vec![descriptor],
                    }
                } else {
                    tx.send(request.request).unwrap();
                    ServerResponse::Accepted
                };
                if write_frame(
                    &mut stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(request.request_id),
                        proof: proof.clone(),
                        message: ServerMessage::Response { response },
                    },
                )
                .is_err()
                {
                    break;
                }
            }
        });
        handle.wait_until_attached(Duration::from_secs(3)).unwrap();
        Self {
            _directory: directory,
            handle,
            requests,
            stop,
            worker: Some(worker),
        }
    }
    pub(super) fn fence(&self) -> Vec<ClientRequest> {
        let marker = b"accessibility-test-fence".to_vec();
        self.handle.input(marker.clone()).unwrap();
        let mut requests = Vec::new();
        loop {
            let request = self
                .requests
                .recv_timeout(Duration::from_secs(3))
                .expect("ordered wire fence");
            if matches!(&request,ClientRequest::Input { bytes,.. } if bytes==&marker) {
                break;
            }
            requests.push(request);
        }
        requests
    }
}
impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.handle.shutdown();
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            worker.join().unwrap();
        }
    }
}
pub(super) fn renderer() -> Renderer {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(<Renderer as Headless>::new(
            Font::DEFAULT,
            Pixels(16.0),
            Some("tiny-skia"),
        ))
        .unwrap()
}
fn widget(
    peer: &Peer,
    name: &str,
    barrier: ReviewInputBarrier,
    focused: bool,
    suppressed: bool,
) -> TerminalWidget<Message> {
    let mut widget = TerminalWidget::new(peer.handle.clone())
        .id(Id::new(name.to_owned()))
        .model_focused(focused)
        .review_boundary(
            barrier,
            suppressed,
            suppressed && focused,
            0,
            Message::Review,
        )
        .on_focus(Message::Focus)
        .on_shortcut(|_| Some(Message::Shortcut))
        .on_paste(|_| Message::Paste);
    widget.snapshot_override = Some(Arc::new(RenderSnapshot {
        generation: 1,
        rows: 1,
        columns: 4,
        lines: vec![Arc::new(RowSnapshot {
            cells: ["漢", "", "e\u{301}", "x"]
                .map(|text| CellSnapshot {
                    text: cagents::terminal::CellText::new(text),
                    ..Default::default()
                })
                .to_vec(),
            ..Default::default()
        })]
        .into(),
        ..RenderSnapshot::empty()
    }));
    widget
}
fn dispatch(
    widget: &mut TerminalWidget<Message>,
    tree: &mut Tree,
    renderer: &Renderer,
    event: Event,
) -> Vec<Message> {
    dispatch_at(widget, tree, renderer, event, Point::new(80.0, 80.0))
}
fn dispatch_at(
    widget: &mut TerminalWidget<Message>,
    tree: &mut Tree,
    renderer: &Renderer,
    event: Event,
    cursor: Point,
) -> Vec<Message> {
    let size = Size::new(640.0, 320.0);
    let layout = layout::Node::new(size);
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    let mut clipboard = clipboard::Null;
    widget.update(
        tree,
        &event,
        Layout::new(&layout),
        mouse::Cursor::Available(cursor),
        renderer,
        &mut clipboard,
        &mut shell,
        &Rectangle::with_size(size),
    );
    messages
}
fn action(id: impl Into<A11yId>, action: Action, data: Option<ActionData>) -> Event {
    // Match the native Winit conversion, which delivers a numeric Unique ID
    // even when the published widget owns a named Custom ID.
    let target_node: iced_accessibility::accesskit::NodeId = id.into().into();
    Event::A11y(
        Id::from(target_node.0),
        ActionRequest {
            action,
            target_tree: TreeId::ROOT,
            target_node,
            data,
        },
    )
}
fn key(named: keyboard::key::Named, code: keyboard::key::Code, down: bool) -> Event {
    let key = keyboard::Key::Named(named);
    let physical_key = keyboard::key::Physical::Code(code);
    Event::Keyboard(if down {
        keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key,
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::CTRL,
            text: None,
            repeat: false,
        }
    } else {
        keyboard::Event::KeyReleased {
            key: key.clone(),
            modified_key: key,
            physical_key,
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
        }
    })
}
fn assert_no_pty_input(requests: &[ClientRequest]) {
    assert!(
        !requests.iter().any(|request| matches!(
            request,
            ClientRequest::Key { .. }
                | ClientRequest::Input { .. }
                | ClientRequest::Paste { .. }
                | ClientRequest::Mouse { .. }
                | ClientRequest::Focus { .. }
                | ClientRequest::Scroll { .. }
        )),
        "assistive reading emitted input: {requests:?}"
    );
}
#[test]
fn real_widget_assistive_focus_selection_and_navigation_emit_no_pty_commands_on_either_peer() {
    let old = Peer::new();
    let new = Peer::new();
    let renderer = renderer();
    let shared = ReviewInputBarrier::default();
    let mut old_widget = widget(&old, "old-card", shared.clone(), true, false);
    let mut new_widget = widget(&new, "new-card", shared.clone(), false, false);
    let mut old_tree = Tree::new(&old_widget as &dyn Widget<Message, Theme, Renderer>);
    let mut new_tree = Tree::new(&new_widget as &dyn Widget<Message, Theme, Renderer>);
    let redraw = || Event::Window(window::Event::RedrawRequested(Instant::now()));
    dispatch(&mut old_widget, &mut old_tree, &renderer, redraw());
    dispatch(&mut new_widget, &mut new_tree, &renderer, redraw());
    assert!(
        old.fence()
            .iter()
            .any(|r| matches!(r, ClientRequest::Focus { focused: true, .. }))
    );
    new.fence();
    let layout = layout::Node::new(Size::new(640.0, 320.0));
    let accessible =
        new_widget.a11y_nodes(Layout::new(&layout), &new_tree, mouse::Cursor::Unavailable);

    let shifted = new_widget.a11y_nodes(
        Layout::new(&layout).with_virtual_offset(cosmic::iced::Vector::new(11.0, 37.0)),
        &new_tree,
        mouse::Cursor::Unavailable,
    );
    assert!(!accessible.root().is_empty());
    assert_eq!(accessible.children().len(), shifted.children().len());
    for (normal, shifted) in accessible
        .root()
        .iter()
        .chain(accessible.children())
        .zip(shifted.root().iter().chain(shifted.children()))
    {
        assert_eq!(normal.id(), shifted.id());
        if let Some(bounds) = normal.node().bounds() {
            let moved = shifted.node().bounds().unwrap();
            assert!((moved.x0 - (bounds.x0 - 11.0)).abs() < 0.0001);
            assert!((moved.x1 - (bounds.x1 - 11.0)).abs() < 0.0001);
            assert!((moved.y0 - (bounds.y0 - 37.0)).abs() < 0.0001);
            assert!((moved.y1 - (bounds.y1 - 37.0)).abs() < 0.0001);
        }
    }

    let published =
        new_widget.a11y_nodes(Layout::new(&layout), &new_tree, mouse::Cursor::Unavailable);
    let focus_id = published.root()[0].id().clone();
    assert_eq!(
        dispatch(
            &mut new_widget,
            &mut new_tree,
            &renderer,
            action(focus_id.clone(), Action::Focus, None)
        ),
        vec![Message::Review(true)]
    );
    // Apply the app-owned handoff to ALL mounted widgets, just as the terminal
    // builder does after TerminalReviewMode updates workspace focus.
    old_widget.model_focused = false;
    old_widget.suppress_focus_reports = true;
    new_widget.model_focused = true;
    new_widget.suppress_focus_reports = true;
    old_widget.review_active = false;
    old_widget.review_revision = 1;
    new_widget.review_active = true;
    new_widget.review_revision = 1;
    dispatch(&mut old_widget, &mut old_tree, &renderer, redraw());
    dispatch(&mut new_widget, &mut new_tree, &renderer, redraw());
    let selection = {
        let state = new_tree.state.downcast_ref::<WidgetState>();
        let mut a11y = state.a11y.borrow_mut();
        a11y.move_review(0, 1, false);
        a11y.selection.unwrap()
    };
    dispatch(
        &mut new_widget,
        &mut new_tree,
        &renderer,
        action(
            focus_id,
            Action::SetTextSelection,
            Some(ActionData::SetTextSelection(selection)),
        ),
    );
    for event in [
        key(
            keyboard::key::Named::ArrowRight,
            keyboard::key::Code::ArrowRight,
            true,
        ),
        key(
            keyboard::key::Named::ArrowRight,
            keyboard::key::Code::ArrowRight,
            false,
        ),
        Event::InputMethod(input_method::Event::Commit("must not paste".into())),
        Event::Mouse(mouse::Event::ButtonPressed(IcedMouseButton::Right)),
        Event::Mouse(mouse::Event::ButtonReleased(IcedMouseButton::Right)),
    ] {
        assert!(
            !dispatch(&mut new_widget, &mut new_tree, &renderer, event)
                .iter()
                .any(|message| matches!(
                    message,
                    Message::Paste | Message::Shortcut | Message::Focus
                ))
        );
    }
    assert_no_pty_input(&old.fence());
    assert_no_pty_input(&new.fence());
    // Reconstruct the named widget and diff retained state before addressing
    // the actual published control node by its native numeric ID.
    new_widget = widget(&new, "new-card", shared.clone(), true, true);
    new_widget.review_revision = 1;
    new_tree.diff(&mut new_widget as &mut dyn Widget<Message, Theme, Renderer>);
    let published =
        new_widget.a11y_nodes(Layout::new(&layout), &new_tree, mouse::Cursor::Unavailable);
    let control = published
        .children()
        .iter()
        .find(|node| node.node().role() == iced_accessibility::accesskit::Role::Button)
        .unwrap()
        .id()
        .clone();
    assert_eq!(
        dispatch(
            &mut new_widget,
            &mut new_tree,
            &renderer,
            action(control, Action::Click, None)
        ),
        vec![Message::Review(false)]
    );
    old_widget.suppress_focus_reports = false;
    new_widget.suppress_focus_reports = false;
    old_widget.review_active = false;
    old_widget.review_revision = 2;
    new_widget.review_active = false;
    new_widget.review_revision = 2;
    dispatch(&mut old_widget, &mut old_tree, &renderer, redraw());
    dispatch(&mut new_widget, &mut new_tree, &renderer, redraw());
    assert!(
        old.fence()
            .iter()
            .any(|r| matches!(r, ClientRequest::Focus { focused: false, .. }))
    );
    assert!(
        new.fence()
            .iter()
            .any(|r| matches!(r, ClientRequest::Focus { focused: true, .. }))
    );
    new_widget.on_shortcut = None;
    dispatch(
        &mut new_widget,
        &mut new_tree,
        &renderer,
        key(
            keyboard::key::Named::Enter,
            keyboard::key::Code::Enter,
            true,
        ),
    );
    assert!(
        new.fence()
            .iter()
            .any(|r| matches!(r, ClientRequest::Key { .. }))
    );
    // A key held during review may release after ordinary focus moves to the
    // other card. The shared app barrier must consume it there, then retire it.
    let new_id = new_widget.id.clone().unwrap();
    assert_eq!(
        dispatch(
            &mut new_widget,
            &mut new_tree,
            &renderer,
            action(new_id, Action::Focus, None)
        ),
        vec![Message::Review(true)]
    );
    old_widget.suppress_focus_reports = true;
    new_widget.suppress_focus_reports = true;
    old_widget.review_active = false;
    old_widget.review_revision = 3;
    new_widget.review_active = true;
    new_widget.review_revision = 3;
    dispatch(
        &mut new_widget,
        &mut new_tree,
        &renderer,
        key(
            keyboard::key::Named::ArrowDown,
            keyboard::key::Code::ArrowDown,
            true,
        ),
    );
    assert_no_pty_input(&new.fence());
    old_widget.model_focused = true;
    new_widget.model_focused = false;
    old_widget.suppress_focus_reports = false;
    new_widget.suppress_focus_reports = false;
    old_widget.review_active = false;
    old_widget.review_revision = 4;
    new_widget.review_active = false;
    new_widget.review_revision = 4;
    dispatch(&mut old_widget, &mut old_tree, &renderer, redraw());
    dispatch(&mut new_widget, &mut new_tree, &renderer, redraw());
    old.fence();
    new.fence();
    dispatch(
        &mut old_widget,
        &mut old_tree,
        &renderer,
        key(
            keyboard::key::Named::ArrowDown,
            keyboard::key::Code::ArrowDown,
            false,
        ),
    );
    assert_no_pty_input(&old.fence());
    old_widget.on_shortcut = None;
    dispatch(
        &mut old_widget,
        &mut old_tree,
        &renderer,
        key(
            keyboard::key::Named::ArrowDown,
            keyboard::key::Code::ArrowDown,
            true,
        ),
    );
    dispatch(
        &mut old_widget,
        &mut old_tree,
        &renderer,
        key(
            keyboard::key::Named::ArrowDown,
            keyboard::key::Code::ArrowDown,
            false,
        ),
    );
    assert_eq!(
        old.fence()
            .iter()
            .filter(|request| matches!(request, ClientRequest::Key { .. }))
            .count(),
        2
    );
}

fn click_review(
    widget: &mut TerminalWidget<Message>,
    tree: &mut Tree,
    renderer: &Renderer,
) -> Vec<Message> {
    let layout = layout::Node::new(Size::new(640.0, 320.0));
    let published = widget.a11y_nodes(Layout::new(&layout), tree, mouse::Cursor::Unavailable);
    let control = published
        .children()
        .iter()
        .find(|node| node.node().role() == iced_accessibility::accesskit::Role::Button)
        .unwrap()
        .id()
        .clone();
    dispatch(widget, tree, renderer, action(control, Action::Click, None))
}
fn reviewing(tree: &Tree) -> bool {
    tree.state
        .downcast_ref::<WidgetState>()
        .a11y
        .borrow()
        .review
}
#[test]
fn review_is_reached_only_through_assistive_technology_and_reserves_no_grid_space() {
    let peer = Peer::new();
    let renderer = renderer();
    let mut widget = widget(
        &peer,
        "chrome-free-card",
        ReviewInputBarrier::default(),
        true,
        false,
    );
    let mut tree = Tree::new(&widget as &dyn Widget<Message, Theme, Renderer>);
    // Where the button used to be painted, a press no longer toggles review.
    for event in [
        mouse::Event::ButtonPressed(IcedMouseButton::Left),
        mouse::Event::ButtonReleased(IcedMouseButton::Left),
    ] {
        let messages = dispatch_at(
            &mut widget,
            &mut tree,
            &renderer,
            Event::Mouse(event),
            Point::new(630.0, 4.0),
        );
        assert!(!messages.contains(&Message::Review(true)), "{messages:?}");
    }
    assert!(!reviewing(&tree));

    let layout = layout::Node::new(Size::new(640.0, 320.0));
    let published = widget.a11y_nodes(Layout::new(&layout), &tree, mouse::Cursor::Unavailable);
    let first_row = published
        .children()
        .iter()
        .find(|node| node.node().role() == iced_accessibility::accesskit::Role::TextRun)
        .and_then(|node| node.node().bounds())
        .unwrap();
    assert_eq!(first_row.y0, f64::from(DEFAULT_PADDING));
    // The unpainted control keeps on-screen extents for flat and mouse
    // review, confined to the padding above the first row.
    let control = published
        .children()
        .iter()
        .find(|node| node.node().role() == iced_accessibility::accesskit::Role::Button)
        .and_then(|node| node.node().bounds())
        .unwrap();
    assert_eq!((control.y0, control.y1), (0.0, first_row.y0));
    assert_eq!((control.x0, control.x1), (0.0, 640.0));
    assert_eq!(
        click_review(&mut widget, &mut tree, &renderer),
        vec![Message::Review(true)]
    );
    assert!(reviewing(&tree));
}
#[test]
fn native_review_entry_survives_old_view_events_until_acknowledged_and_cancelled() {
    let peer = Peer::new();
    let renderer = renderer();
    let mut widget = widget(
        &peer,
        "preack-card",
        ReviewInputBarrier::default(),
        true,
        false,
    );
    let mut tree = Tree::new(&widget as &dyn Widget<Message, Theme, Renderer>);
    let redraw = || Event::Window(window::Event::RedrawRequested(Instant::now()));
    dispatch(&mut widget, &mut tree, &renderer, redraw());
    peer.fence();
    assert_eq!(
        click_review(&mut widget, &mut tree, &renderer),
        vec![Message::Review(true)]
    );
    dispatch(&mut widget, &mut tree, &renderer, redraw());
    tree.diff(&mut widget as &mut dyn Widget<Message, Theme, Renderer>);
    assert!(
        reviewing(&tree),
        "old-view redraw and rebuild cannot undo pending entry"
    );
    for down in [true, false] {
        dispatch(
            &mut widget,
            &mut tree,
            &renderer,
            key(
                keyboard::key::Named::ArrowLeft,
                keyboard::key::Code::ArrowLeft,
                down,
            ),
        );
    }
    assert_no_pty_input(&peer.fence());
    widget.review_active = true;
    widget.suppress_focus_reports = true;
    widget.review_revision = 1;
    tree.diff(&mut widget as &mut dyn Widget<Message, Theme, Renderer>);
    assert!(reviewing(&tree));
    assert_eq!(
        click_review(&mut widget, &mut tree, &renderer),
        vec![Message::Review(false)]
    );
    // A later true acknowledgment must not resurrect a locally requested exit.
    widget.review_revision = 2;
    tree.diff(&mut widget as &mut dyn Widget<Message, Theme, Renderer>);
    assert!(!reviewing(&tree));
    widget.review_active = false;
    widget.suppress_focus_reports = false;
    widget.review_revision = 3;
    tree.diff(&mut widget as &mut dyn Widget<Message, Theme, Renderer>);
    assert!(!reviewing(&tree));
}
#[test]
fn same_card_cancellation_clears_pending_review_without_a_true_view_acknowledgment() {
    let peer = Peer::new();
    let renderer = renderer();
    let mut widget = widget(
        &peer,
        "cancel-card",
        ReviewInputBarrier::default(),
        true,
        false,
    );
    let mut tree = Tree::new(&widget as &dyn Widget<Message, Theme, Renderer>);
    assert_eq!(
        click_review(&mut widget, &mut tree, &renderer),
        vec![Message::Review(true)]
    );
    // The parent processes entry and explicit same-card FocusCard before rebuilding.
    // The final view is still focused, false, and globally unsuppressed.
    widget.review_revision = 2;
    tree.diff(&mut widget as &mut dyn Widget<Message, Theme, Renderer>);
    assert!(!reviewing(&tree));
    widget.on_shortcut = None;
    dispatch(
        &mut widget,
        &mut tree,
        &renderer,
        key(
            keyboard::key::Named::Enter,
            keyboard::key::Code::Enter,
            true,
        ),
    );
    assert!(
        peer.fence()
            .iter()
            .any(|request| matches!(request, ClientRequest::Key { .. }))
    );
}
#[test]
fn remounted_owner_blocks_input_and_identity_replacement_drops_selection() {
    let peer = Peer::new();
    let replacement = Peer::new();
    let renderer = renderer();
    let barrier = ReviewInputBarrier::default();
    let mut widget = widget(&peer, "remount-card", barrier.clone(), true, true);
    widget.review_revision = 5;
    let mut tree = Tree::new(&widget as &dyn Widget<Message, Theme, Renderer>);
    assert!(reviewing(&tree));
    dispatch(
        &mut widget,
        &mut tree,
        &renderer,
        key(
            keyboard::key::Named::ArrowDown,
            keyboard::key::Code::ArrowDown,
            true,
        ),
    );
    assert_no_pty_input(&peer.fence());
    // The projection is intentionally lazy until a native tree is requested.
    // Mount that tree before addressing its actual emitted text-run node.
    let layout = layout::Node::new(Size::new(640.0, 320.0));
    let published = widget.a11y_nodes(Layout::new(&layout), &tree, mouse::Cursor::Unavailable);
    let run = published
        .children()
        .iter()
        .find(|node| node.node().role() == iced_accessibility::accesskit::Role::TextRun)
        .unwrap()
        .id()
        .clone()
        .into();
    let selection = iced_accessibility::accesskit::TextSelection {
        anchor: iced_accessibility::accesskit::TextPosition {
            node: run,
            character_index: 0,
        },
        focus: iced_accessibility::accesskit::TextPosition {
            node: run,
            character_index: 1,
        },
    };
    assert_eq!(
        dispatch(
            &mut widget,
            &mut tree,
            &renderer,
            action(
                published.root()[0].id().clone(),
                Action::SetTextSelection,
                Some(ActionData::SetTextSelection(selection))
            )
        ),
        vec![Message::Review(true)]
    );
    assert!(
        tree.state
            .downcast_ref::<WidgetState>()
            .a11y
            .borrow()
            .selection
            .is_some()
    );
    assert_no_pty_input(&peer.fence());
    widget = self::widget(&replacement, "remount-card", barrier, true, true);
    widget.review_revision = 5;
    tree.diff(&mut widget as &mut dyn Widget<Message, Theme, Renderer>);
    assert!(
        reviewing(&tree),
        "active owner blocks input until replacement cancellation arrives"
    );
    assert!(
        tree.state
            .downcast_ref::<WidgetState>()
            .a11y
            .borrow()
            .selection
            .is_none()
    );
    dispatch(
        &mut widget,
        &mut tree,
        &renderer,
        key(
            keyboard::key::Named::ArrowLeft,
            keyboard::key::Code::ArrowLeft,
            true,
        ),
    );
    assert_no_pty_input(&replacement.fence());
    widget.review_active = false;
    widget.suppress_focus_reports = false;
    widget.review_revision = 6;
    tree.diff(&mut widget as &mut dyn Widget<Message, Theme, Renderer>);
    assert!(!reviewing(&tree));
}

/// A program that follows drags, as a pane divider or a scrollbar in one does,
/// gets the held button with each motion, and none once every button is up.
#[test]
fn a_drag_tells_the_program_which_button_is_held() {
    use cagents::terminal::{MouseAction as Did, MouseButton as Button};
    let peer = Peer::new();
    let renderer = renderer();
    let mut widget = widget(
        &peer,
        "dragged-card",
        ReviewInputBarrier::default(),
        true,
        false,
    );
    widget.snapshot_override = Some(Arc::new(RenderSnapshot {
        generation: 1,
        rows: 10,
        columns: 40,
        scroll: ScrollSnapshot {
            mouse_tracking: true,
            ..Default::default()
        },
        ..RenderSnapshot::empty()
    }));
    let mut tree = Tree::new(&widget as &dyn Widget<Message, Theme, Renderer>);
    let mut at = |event, x| {
        dispatch_at(
            &mut widget,
            &mut tree,
            &renderer,
            Event::Mouse(event),
            Point::new(x, 80.0),
        );
    };
    let moved = |x| mouse::Event::CursorMoved {
        position: Point::new(x, 80.0),
    };
    at(moved(60.0), 60.0);
    at(mouse::Event::ButtonPressed(IcedMouseButton::Left), 60.0);
    at(moved(100.0), 100.0);
    at(mouse::Event::ButtonPressed(IcedMouseButton::Right), 100.0);
    at(moved(140.0), 140.0);
    at(mouse::Event::ButtonReleased(IcedMouseButton::Right), 140.0);
    at(moved(180.0), 180.0);
    at(mouse::Event::ButtonReleased(IcedMouseButton::Left), 180.0);
    // This one was not pressed here, so its release is not the program's.
    at(mouse::Event::ButtonReleased(IcedMouseButton::Middle), 180.0);
    at(moved(220.0), 220.0);
    // Another window takes the pointer, and the release with it.
    at(mouse::Event::ButtonPressed(IcedMouseButton::Left), 220.0);
    dispatch(
        &mut widget,
        &mut tree,
        &renderer,
        Event::Window(window::Event::Unfocused),
    );
    dispatch_at(
        &mut widget,
        &mut tree,
        &renderer,
        Event::Mouse(moved(260.0)),
        Point::new(260.0, 80.0),
    );
    let sent: Vec<_> = peer
        .fence()
        .into_iter()
        .filter_map(|request| match request {
            ClientRequest::Mouse { input, .. } => {
                Some((input.action, input.button, input.any_button_pressed))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        sent,
        [
            (Did::Motion, None, false),
            (Did::Press, Some(Button::Left), true),
            (Did::Motion, Some(Button::Left), true),
            (Did::Press, Some(Button::Right), true),
            (Did::Motion, Some(Button::Right), true),
            (Did::Release, Some(Button::Right), true),
            (Did::Motion, Some(Button::Left), true),
            (Did::Release, Some(Button::Left), false),
            (Did::Motion, None, false),
            (Did::Press, Some(Button::Left), true),
            (Did::Release, Some(Button::Left), false),
            (Did::Motion, None, false),
        ]
    );
}

/// A program that selects or resizes by dragging gets the pointer's place along
/// the nearest edge while it is outside, wherever it goes there, and a hover
/// outside stays the app's.
#[test]
fn a_drag_out_of_the_grid_follows_the_pointer_along_its_edge() {
    use cagents::terminal::MouseAction as Did;
    let peer = Peer::new();
    let renderer = renderer();
    let mut widget = widget(
        &peer,
        "dragged-out-card",
        ReviewInputBarrier::default(),
        true,
        false,
    );
    widget.snapshot_override = Some(Arc::new(RenderSnapshot {
        generation: 1,
        rows: 10,
        columns: 40,
        scroll: ScrollSnapshot {
            mouse_tracking: true,
            ..Default::default()
        },
        ..RenderSnapshot::empty()
    }));
    let geometry = widget.geometry(Rectangle::with_size(Size::new(640.0, 320.0)));
    let inside = Point::new(60.0, 80.0);
    let (column, row) = geometry.cell_at(Point::new(
        inside.x - geometry.grid_bounds.x,
        inside.y - geometry.grid_bounds.y,
    ));
    let (right, bottom) = (geometry.columns - 1, geometry.rows - 1);
    let mut tree = Tree::new(&widget as &dyn Widget<Message, Theme, Renderer>);
    let mut at = |event, position| {
        dispatch_at(
            &mut widget,
            &mut tree,
            &renderer,
            Event::Mouse(event),
            position,
        );
    };
    let moved = |position| mouse::Event::CursorMoved { position };
    at(mouse::Event::ButtonPressed(IcedMouseButton::Left), inside);
    let below = Point::new(60.0, 4000.0);
    at(moved(below), below);
    let sideways = Point::new(4000.0, 4000.0);
    at(moved(sideways), sideways);
    let above = Point::new(-4000.0, -4000.0);
    at(mouse::Event::ButtonReleased(IcedMouseButton::Left), above);
    at(moved(below), below);

    let sent: Vec<_> = peer
        .fence()
        .into_iter()
        .filter_map(|request| match request {
            ClientRequest::Mouse { input, .. } => {
                assert!(input.x >= 0.0 && input.x < input.screen_width as f32);
                assert!(input.y >= 0.0 && input.y < input.screen_height as f32);
                Some((
                    input.action,
                    (
                        (input.x / input.cell_width as f32) as u16,
                        (input.y / input.cell_height as f32) as u16,
                    ),
                ))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        sent,
        [
            (Did::Press, (column, row)),
            (Did::Motion, (column, bottom)),
            (Did::Motion, (right, bottom)),
            (Did::Release, (0, 0)),
        ]
    );
}

/// The mouse's back and forward buttons are the window's, whatever reads the
/// mouse in the terminal, until Shift gives them to it.
#[test]
fn the_side_buttons_reach_a_program_only_with_shift() {
    use cagents::terminal::MouseAction as Did;
    let peer = Peer::new();
    let renderer = renderer();
    let mut widget = widget(
        &peer,
        "side-button-card",
        ReviewInputBarrier::default(),
        true,
        false,
    );
    widget.snapshot_override = Some(Arc::new(RenderSnapshot {
        generation: 1,
        rows: 10,
        columns: 40,
        scroll: ScrollSnapshot {
            mouse_tracking: true,
            ..Default::default()
        },
        ..RenderSnapshot::empty()
    }));
    let mut tree = Tree::new(&widget as &dyn Widget<Message, Theme, Renderer>);
    let layout = layout::Node::new(Size::new(640.0, 320.0));
    // Whether the widget kept the event from the window.
    let mut kept = |event| {
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        widget.update(
            &mut tree,
            &event,
            Layout::new(&layout),
            mouse::Cursor::Available(Point::new(80.0, 80.0)),
            &renderer,
            &mut clipboard::Null,
            &mut shell,
            &Rectangle::with_size(layout.size()),
        );
        shell.is_event_captured()
    };
    for shift in [false, true] {
        let modifiers = if shift {
            keyboard::Modifiers::SHIFT
        } else {
            keyboard::Modifiers::empty()
        };
        kept(Event::Keyboard(keyboard::Event::ModifiersChanged(
            modifiers,
        )));
        for button in [IcedMouseButton::Back, IcedMouseButton::Forward] {
            for event in [
                mouse::Event::ButtonPressed(button),
                mouse::Event::ButtonReleased(button),
            ] {
                assert_eq!(kept(Event::Mouse(event)), shift, "{event:?}");
            }
        }
    }
    let sent: Vec<_> = peer
        .fence()
        .into_iter()
        .filter_map(|request| match request {
            ClientRequest::Mouse { input, .. } => Some((input.action, input.button)),
            _ => None,
        })
        .collect();
    assert_eq!(
        sent,
        [
            (Did::Press, Some(MouseButton::Back)),
            (Did::Release, Some(MouseButton::Back)),
            (Did::Press, Some(MouseButton::Forward)),
            (Did::Release, Some(MouseButton::Forward)),
        ]
    );
}

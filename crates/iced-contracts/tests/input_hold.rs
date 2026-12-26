use std::cell::Cell;
use std::rc::Rc;

use iced_accessibility::accesskit::{Action, ActionRequest, NodeId, TreeId};
use iced_core::keyboard::key::{Code, Physical};
use iced_core::{Event, Point, Size, input_method, keyboard, mouse, touch, widget, window};
use iced_winit::input_hold::{InputHoldQueue, should_hold};
use iced_winit::runtime::window::{
    hold_input, is_holding_input, observe_held_input, release_input,
};

fn key_press(ch: &str, code: Code) -> Event {
    Event::Keyboard(keyboard::Event::KeyPressed {
        key: keyboard::Key::Character(ch.into()),
        modified_key: keyboard::Key::Character(ch.into()),
        physical_key: Physical::Code(code),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: Some(ch.into()),
        repeat: false,
    })
}

#[test]
fn runtime_input_hold_tracks_state_and_handles_reentrant_release_and_replace() {
    release_input();
    assert!(!is_holding_input());

    let seen = Rc::new(Cell::new(0_usize));
    let seen_cb = Rc::clone(&seen);
    hold_input(move |_| {
        seen_cb.set(seen_cb.get() + 1);
    });
    assert!(is_holding_input());

    observe_held_input(&key_press("a", Code::KeyA));
    observe_held_input(&key_press("b", Code::KeyB));
    assert_eq!(seen.get(), 2);

    // Re-entrant release inside the observer must stay released.
    hold_input(|_| {
        release_input();
    });
    observe_held_input(&key_press("c", Code::KeyC));
    assert!(!is_holding_input());

    // Re-entrant replacement inside the observer must keep the new observer.
    let second = Rc::new(Cell::new(0_usize));
    let second_cb = Rc::clone(&second);
    hold_input(move |_| {
        let second_inner = Rc::clone(&second_cb);
        hold_input(move |_| {
            second_inner.set(second_inner.get() + 1);
        });
    });
    observe_held_input(&key_press("a", Code::KeyA));
    assert!(is_holding_input());
    assert_eq!(second.get(), 0);
    observe_held_input(&key_press("b", Code::KeyB));
    assert_eq!(second.get(), 1);

    release_input();
    assert!(!is_holding_input());
}

#[test]
fn should_hold_holds_user_interactions_and_passes_window_lifecycle_events() {
    assert!(should_hold(&key_press("a", Code::KeyA)));
    assert!(should_hold(&Event::Keyboard(
        keyboard::Event::ModifiersChanged(keyboard::Modifiers::SHIFT)
    )));
    assert!(should_hold(&Event::Mouse(mouse::Event::ButtonPressed(
        mouse::Button::Left
    ))));
    assert!(should_hold(&Event::Mouse(mouse::Event::CursorMoved {
        position: Point::new(10.0, 20.0),
    })));
    assert!(should_hold(&Event::Touch(touch::Event::FingerPressed {
        id: touch::Finger(1),
        position: Point::new(5.0, 5.0),
    })));
    assert!(should_hold(&Event::InputMethod(
        input_method::Event::Commit("hello".into())
    )));
    assert!(should_hold(&Event::Window(window::Event::Focused)));
    assert!(should_hold(&Event::Window(window::Event::Unfocused)));
    assert!(should_hold(&Event::Window(window::Event::FileHovered(
        Vec::new()
    ))));
    assert!(should_hold(&Event::Window(window::Event::FileDropped(
        Vec::new()
    ))));
    assert!(should_hold(&Event::Window(window::Event::FilesHoveredLeft)));
    assert!(should_hold(&Event::A11y(
        widget::Id::unique(),
        ActionRequest {
            action: Action::Click,
            target_tree: TreeId::ROOT,
            target_node: NodeId(1),
            data: None,
        },
    )));

    assert!(!should_hold(&Event::Window(window::Event::CloseRequested)));
    assert!(!should_hold(&Event::Window(window::Event::Closed)));
    assert!(!should_hold(&Event::Window(window::Event::Occluded(true))));
    assert!(!should_hold(&Event::Window(window::Event::Moved(
        Point::new(1.0, 2.0)
    ))));
    assert!(!should_hold(&Event::Window(window::Event::Resized(
        Size::new(800.0, 600.0)
    ))));
    assert!(!should_hold(&Event::Window(window::Event::Rescaled(2.0))));
    assert!(!should_hold(&Event::Window(
        window::Event::KeyboardLayoutChanged(None)
    )));
    assert!(!should_hold(&Event::ClipboardReadFailed));
}

#[test]
fn hold_queue_preserves_order_per_event_cursors_and_lifecycle_passthrough() {
    let win = window::Id::unique();
    let mut queue = InputHoldQueue::default();
    let initial = mouse::Cursor::Available(Point::new(10.0, 10.0));
    queue.track_cursor(win, initial);

    // Batch 1: press precedes motion, plus a close request that must pass through.
    let moved_to = Point::new(500.0, 300.0);
    let mut events = vec![
        (
            Some(win),
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        ),
        (Some(win), Event::Window(window::Event::CloseRequested)),
        (
            Some(win),
            Event::Mouse(mouse::Event::CursorMoved { position: moved_to }),
        ),
        (Some(win), key_press("a", Code::KeyA)),
    ];
    let mut observed = 0;
    queue.hold_from(
        &mut events,
        |_| mouse::Cursor::Available(moved_to),
        |_| observed += 1,
    );

    assert_eq!(observed, 3);
    assert_eq!(
        events,
        vec![(Some(win), Event::Window(window::Event::CloseRequested))]
    );

    // Batch 2: leave then press, followed by a later key on the release turn.
    let mut batch2 = vec![
        (Some(win), Event::Mouse(mouse::Event::CursorLeft)),
        (
            Some(win),
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)),
        ),
        (Some(win), key_press("b", Code::KeyB)),
    ];
    queue.hold_from(&mut batch2, |_| mouse::Cursor::Unavailable, |_| {});
    assert!(batch2.is_empty());

    let first = queue.pop_next().unwrap();
    assert_eq!(
        first.event,
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
    );
    assert_eq!(first.cursor, initial, "press keeps pre-motion position");

    let second = queue.pop_next().unwrap();
    assert_eq!(
        second.event,
        Event::Mouse(mouse::Event::CursorMoved { position: moved_to })
    );
    assert_eq!(second.cursor, mouse::Cursor::Available(moved_to));

    let third = queue.pop_next().unwrap();
    assert_eq!(third.event, key_press("a", Code::KeyA));
    assert_eq!(third.cursor, mouse::Cursor::Available(moved_to));

    let fourth = queue.pop_next().unwrap();
    assert_eq!(fourth.event, Event::Mouse(mouse::Event::CursorLeft));
    assert_eq!(fourth.cursor, mouse::Cursor::Unavailable);

    let fifth = queue.pop_next().unwrap();
    assert_eq!(
        fifth.event,
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right))
    );
    assert_eq!(fifth.cursor, mouse::Cursor::Unavailable);

    let sixth = queue.pop_next().unwrap();
    assert_eq!(sixth.event, key_press("b", Code::KeyB));
    assert!(queue.is_empty());
}

#[test]
fn hold_queue_coalesces_consecutive_cursor_moves_without_losing_press_positions() {
    let win1 = window::Id::unique();
    let win2 = window::Id::unique();
    let mut queue = InputHoldQueue::default();

    let p1 = Point::new(10.0, 10.0);
    let p2 = Point::new(25.0, 30.0);
    let p3 = Point::new(40.0, 50.0);
    let p4 = Point::new(120.0, 80.0);
    let p5 = Point::new(200.0, 160.0);
    let p_other = Point::new(5.0, 5.0);

    // Consecutive moves on the same window coalesce across batches, but never
    // across a button press or a different window.
    let mut batch1 = vec![
        (
            Some(win1),
            Event::Mouse(mouse::Event::CursorMoved { position: p1 }),
        ),
        (
            Some(win1),
            Event::Mouse(mouse::Event::CursorMoved { position: p2 }),
        ),
    ];
    queue.hold_from(&mut batch1, |_| mouse::Cursor::Available(p2), |_| {});

    let mut batch2 = vec![
        (
            Some(win1),
            Event::Mouse(mouse::Event::CursorMoved { position: p3 }),
        ),
        (
            Some(win1),
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        ),
        (
            Some(win1),
            Event::Mouse(mouse::Event::CursorMoved { position: p4 }),
        ),
        (
            Some(win1),
            Event::Mouse(mouse::Event::CursorMoved { position: p5 }),
        ),
        (
            Some(win2),
            Event::Mouse(mouse::Event::CursorMoved { position: p_other }),
        ),
    ];
    queue.hold_from(&mut batch2, |_| mouse::Cursor::Available(p5), |_| {});

    let first = queue.pop_next().unwrap();
    assert_eq!(first.window, Some(win1));
    assert_eq!(
        first.event,
        Event::Mouse(mouse::Event::CursorMoved { position: p3 })
    );
    assert_eq!(first.cursor, mouse::Cursor::Available(p3));

    let second = queue.pop_next().unwrap();
    assert_eq!(second.window, Some(win1));
    assert_eq!(
        second.event,
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
    );
    assert_eq!(second.cursor, mouse::Cursor::Available(p3));

    let third = queue.pop_next().unwrap();
    assert_eq!(third.window, Some(win1));
    assert_eq!(
        third.event,
        Event::Mouse(mouse::Event::CursorMoved { position: p5 })
    );
    assert_eq!(third.cursor, mouse::Cursor::Available(p5));

    let fourth = queue.pop_next().unwrap();
    assert_eq!(fourth.window, Some(win2));
    assert_eq!(
        fourth.event,
        Event::Mouse(mouse::Event::CursorMoved { position: p_other })
    );
    assert!(queue.is_empty());
}

#[test]
fn hold_queue_keeps_unfocused_ordered_after_held_button_press() {
    let win = window::Id::unique();
    let mut queue = InputHoldQueue::default();

    let mut events = vec![
        (
            Some(win),
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        ),
        (Some(win), Event::Window(window::Event::Unfocused)),
    ];
    queue.hold_from(&mut events, |_| mouse::Cursor::Unavailable, |_| {});
    assert!(events.is_empty());

    assert_eq!(
        queue.pop_next().unwrap().event,
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
    );
    assert_eq!(
        queue.pop_next().unwrap().event,
        Event::Window(window::Event::Unfocused)
    );
    assert!(queue.is_empty());
}

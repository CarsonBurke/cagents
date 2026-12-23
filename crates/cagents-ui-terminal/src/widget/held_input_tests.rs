//! That a child which was sent a press is always sent its release, once, as the
//! person moves on with the key or button still down.
use super::key_repeat_tests::{Mounted, down, keys, up};
use super::*;
use cagents::terminal::{KeyAction, TerminalKey, ipc::ClientRequest};
use keyboard::{
    Modifiers,
    key::{Code, Named},
};

const PLAIN: Modifiers = Modifiers::empty();

fn letter(letter: char) -> keyboard::Key {
    keyboard::Key::Character(letter.to_string().into())
}

fn redraw() -> Event {
    Event::Window(window::Event::RedrawRequested(Instant::now()))
}

/// The whole key events the peer received since the last fence.
fn inputs(terminal: &Mounted) -> Vec<KeyInput> {
    terminal
        .peer
        .fence()
        .into_iter()
        .filter_map(|request| match request {
            ClientRequest::Key { input, .. } => Some(input),
            _ => None,
        })
        .collect()
}

/// The buttons the peer was told of since the last fence, and whether any was
/// still down after each.
fn buttons(terminal: &Mounted) -> Vec<(MouseAction, Option<MouseButton>, bool)> {
    terminal
        .peer
        .fence()
        .into_iter()
        .filter_map(|request| match request {
            ClientRequest::Mouse { input, .. } => {
                Some((input.action, input.button, input.any_button_pressed))
            }
            _ => None,
        })
        .collect()
}

/// A terminal whose program reads the mouse.
fn tracking_the_mouse() -> Mounted {
    let mut terminal = Mounted::new();
    let mut snapshot = (*terminal.widget.handle.frame()).clone();
    snapshot.scroll.mouse_tracking = true;
    terminal.widget.snapshot_override = Some(Arc::new(snapshot));
    terminal
}

/// The chord that moves to another pane is often still held when this one
/// loses the keyboard, and its keys come up over there (#5707).
#[test]
fn a_terminal_losing_the_keyboard_releases_its_keys_before_it_reports_the_loss() {
    let mut terminal = Mounted::new();
    let control = keyboard::Key::Named(Named::Control);
    terminal.send(down(control, Code::ControlLeft, PLAIN, false));
    terminal.send(down(letter('x'), Code::KeyX, Modifiers::CTRL, false));
    terminal.peer.fence();

    terminal.widget.model_focused = false;
    terminal.send(redraw());
    let told = terminal
        .peer
        .fence()
        .into_iter()
        .filter_map(|request| match request {
            ClientRequest::Key { input, .. } => Some((
                Some((input.action, input.key, input.modifiers.control)),
                None,
            )),
            ClientRequest::Focus { focused, .. } => Some((None, Some(focused))),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        told,
        [
            (
                Some((KeyAction::Release, TerminalKey::Character('x'), true)),
                None
            ),
            (
                Some((KeyAction::Release, TerminalKey::ControlLeft, false)),
                None
            ),
            (None, Some(false)),
        ]
    );

    // Come back to with a key still down, it is told nothing twice that
    // matters: the worker drops a release whose press has already ended, and a
    // repeat is held back here.
    terminal.widget.model_focused = true;
    terminal.send(redraw());
    terminal.send(down(letter('x'), Code::KeyX, PLAIN, true));
    assert_eq!(keys(&terminal.peer), []);
}

#[test]
fn a_window_losing_the_keyboard_releases_keys_and_leaves_a_drag_be() {
    let mut terminal = tracking_the_mouse();
    terminal.send(down(letter('x'), Code::KeyX, PLAIN, false));
    terminal.send(Event::Mouse(mouse::Event::ButtonPressed(
        IcedMouseButton::Right,
    )));
    terminal.peer.fence();

    terminal.send(Event::Window(window::Event::Unfocused));
    assert_eq!(
        keys(&terminal.peer),
        [(KeyAction::Release, TerminalKey::Character('x'))]
    );
    // The window keeps the pointer until the button comes up, wherever it is.
    terminal.send(Event::Mouse(mouse::Event::ButtonReleased(
        IcedMouseButton::Right,
    )));
    assert_eq!(
        buttons(&terminal),
        [(MouseAction::Release, Some(MouseButton::Right), false)]
    );
}

/// Closing a pane or changing tab takes its widget away, with no last event.
#[test]
fn a_terminal_taken_off_the_screen_releases_what_it_held() {
    let mut terminal = tracking_the_mouse();
    terminal.send(down(letter('x'), Code::KeyX, PLAIN, false));
    terminal.send(Event::Mouse(mouse::Event::ButtonPressed(
        IcedMouseButton::Right,
    )));
    terminal.peer.fence();

    terminal.tree = Tree::empty();
    let released = terminal
        .peer
        .fence()
        .into_iter()
        .filter(|request| {
            matches!(
                request,
                ClientRequest::Key { input, .. } if input.action == KeyAction::Release
            ) || matches!(
                request,
                ClientRequest::Mouse { input, .. } if input.action == MouseAction::Release
            )
        })
        .count();
    assert_eq!(released, 2);
}

#[test]
fn a_screen_reader_taking_over_the_keys_releases_what_is_held() {
    let mut terminal = Mounted::new();
    terminal.send(down(letter('x'), Code::KeyX, PLAIN, false));
    terminal.peer.fence();
    terminal.state().a11y.borrow_mut().review = true;
    terminal.send(redraw());
    assert_eq!(
        keys(&terminal.peer),
        [(KeyAction::Release, TerminalKey::Character('x'))]
    );
}

/// Ctrl and Shift added to a held key spell this widget's paste chord, and
/// the release used to be taken for the end of one. The program's key it stays
/// (#5707).
#[test]
fn a_held_key_stays_the_programs_when_modifiers_join_it() {
    let chord = Modifiers::CTRL | Modifiers::SHIFT;
    let mut terminal = Mounted::new();
    terminal.widget = terminal.widget.on_shortcut(|event| match event {
        keyboard::Event::KeyPressed { modifiers, .. } => modifiers.control().then_some(()),
        _ => None,
    });
    terminal.send(down(letter('v'), Code::KeyV, PLAIN, false));
    terminal.send(down(letter('v'), Code::KeyV, chord, true));
    terminal.send(Event::Keyboard(keyboard::Event::KeyReleased {
        key: letter('v'),
        modified_key: letter('V'),
        physical_key: keyboard::key::Physical::Code(Code::KeyV),
        location: keyboard::Location::Standard,
        modifiers: chord,
    }));
    let key = TerminalKey::Character('v');
    assert_eq!(
        keys(&terminal.peer),
        [
            (KeyAction::Press, key),
            (KeyAction::Repeat, key),
            (KeyAction::Release, key),
        ]
    );
}

/// A shortcut that moves the keyboard never sees its own key come up here. The
/// next use of that key is the program's from start to end.
#[test]
fn a_shortcut_whose_release_went_elsewhere_does_not_take_a_later_one() {
    let mut terminal = Mounted::new();
    terminal.widget = terminal.widget.on_shortcut(|event| match event {
        keyboard::Event::KeyPressed { modifiers, .. } => modifiers.alt().then_some(()),
        _ => None,
    });
    terminal.send(down(letter('x'), Code::KeyX, Modifiers::ALT, false));
    assert_eq!(keys(&terminal.peer), []);
    terminal.send(down(letter('x'), Code::KeyX, PLAIN, false));
    terminal.send(up(letter('x'), Code::KeyX));
    let key = TerminalKey::Character('x');
    assert_eq!(
        keys(&terminal.peer),
        [(KeyAction::Press, key), (KeyAction::Release, key)]
    );

    // Pressed again without having come up, a key the program holds ends its
    // first press before the shortcut takes the second.
    terminal.send(down(letter('x'), Code::KeyX, PLAIN, false));
    terminal.send(down(letter('x'), Code::KeyX, Modifiers::ALT, false));
    assert_eq!(
        keys(&terminal.peer),
        [(KeyAction::Press, key), (KeyAction::Release, key)]
    );
}

#[test]
fn one_of_two_shifts_coming_up_leaves_shift_held() {
    let shift = keyboard::Key::Named(Named::Shift);
    let mut terminal = Mounted::new();
    terminal.send(down(shift.clone(), Code::ShiftLeft, PLAIN, false));
    terminal.send(Event::Keyboard(keyboard::Event::KeyPressed {
        key: shift.clone(),
        modified_key: shift.clone(),
        physical_key: keyboard::key::Physical::Code(Code::ShiftRight),
        location: keyboard::Location::Right,
        modifiers: Modifiers::SHIFT,
        text: None,
        repeat: false,
    }));
    terminal.send(up(shift.clone(), Code::ShiftLeft));
    terminal.send(up(shift, Code::ShiftRight));
    assert_eq!(
        inputs(&terminal)
            .into_iter()
            .map(|input| (input.action, input.key, input.modifiers.shift))
            .collect::<Vec<_>>(),
        [
            (KeyAction::Press, TerminalKey::ShiftLeft, true),
            (KeyAction::Press, TerminalKey::ShiftRight, true),
            (KeyAction::Release, TerminalKey::ShiftLeft, true),
            (KeyAction::Release, TerminalKey::ShiftRight, false),
        ]
    );
}

/// A click on a terminal without the keyboard presses before the keyboard
/// arrives, and is not over until the button comes up. Losing the keyboard
/// again with the button down ends it.
#[test]
fn a_click_that_brings_the_keyboard_is_held_until_it_ends() {
    let press = || Event::Mouse(mouse::Event::ButtonPressed(IcedMouseButton::Right));
    let pressed = (MouseAction::Press, Some(MouseButton::Right), true);
    let released = (MouseAction::Release, Some(MouseButton::Right), false);
    let mut terminal = tracking_the_mouse();
    terminal.widget.model_focused = false;
    terminal.send(redraw());
    terminal.peer.fence();

    terminal.send(press());
    terminal.widget.model_focused = true;
    terminal.send(redraw());
    assert_eq!(buttons(&terminal), [pressed]);
    terminal.widget.model_focused = false;
    terminal.send(redraw());
    assert_eq!(buttons(&terminal), [released]);
    terminal.send(Event::Mouse(mouse::Event::ButtonReleased(
        IcedMouseButton::Right,
    )));
    assert_eq!(buttons(&terminal), []);
}

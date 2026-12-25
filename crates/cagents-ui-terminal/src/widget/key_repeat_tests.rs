//! Which key events the real widget sends the hosted terminal, as its peer
//! receives them.
use super::accessibility_tests::{Peer, renderer};
use super::*;
use cagents::terminal::{KeyAction, TerminalKey, ipc::ClientRequest};

/// A focused widget with no shortcuts, so every key is the child's.
fn widget(peer: &Peer) -> TerminalWidget<()> {
    TerminalWidget::new(peer.handle.clone())
        .id(Id::new("card"))
        .model_focused(true)
}

/// Hands the widget one event, and returns the input method it asked for.
fn dispatch(
    widget: &mut TerminalWidget<()>,
    tree: &mut Tree,
    renderer: &Renderer,
    event: Event,
) -> InputMethod {
    let size = Size::new(640.0, 320.0);
    let layout = layout::Node::new(size);
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    widget.update(
        tree,
        &event,
        Layout::new(&layout),
        mouse::Cursor::Available(Point::new(80.0, 80.0)),
        renderer,
        &mut clipboard::Null,
        &mut shell,
        &Rectangle::with_size(size),
    );
    shell.input_method().clone()
}

fn down(
    key: keyboard::Key,
    code: keyboard::key::Code,
    modifiers: keyboard::Modifiers,
    repeat: bool,
) -> Event {
    Event::Keyboard(keyboard::Event::KeyPressed {
        modified_key: key.clone(),
        key,
        physical_key: keyboard::key::Physical::Code(code),
        location: keyboard::Location::Standard,
        modifiers,
        text: None,
        repeat,
    })
}

fn up(key: keyboard::Key, code: keyboard::key::Code) -> Event {
    Event::Keyboard(keyboard::Event::KeyReleased {
        modified_key: key.clone(),
        key,
        physical_key: keyboard::key::Physical::Code(code),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
    })
}

/// The keys the peer received since the last fence.
fn keys(peer: &Peer) -> Vec<(KeyAction, TerminalKey)> {
    peer.fence()
        .into_iter()
        .filter_map(|request| match request {
            ClientRequest::Key { input, .. } => Some((input.action, input.key)),
            _ => None,
        })
        .collect()
}

/// A mounted, focused widget and the peer its keys go to.
struct Mounted {
    peer: Peer,
    renderer: Renderer,
    widget: TerminalWidget<()>,
    tree: Tree,
}

impl Mounted {
    fn new() -> Self {
        let peer = Peer::new();
        let widget = widget(&peer);
        let tree = Tree::new(&widget as &dyn Widget<(), Theme, Renderer>);
        let mut mounted = Self {
            peer,
            renderer: renderer(),
            widget,
            tree,
        };
        mounted.send(Event::Window(
            window::Event::RedrawRequested(Instant::now()),
        ));
        mounted.peer.fence();
        mounted
    }

    fn send(&mut self, event: Event) -> InputMethod {
        dispatch(&mut self.widget, &mut self.tree, &self.renderer, event)
    }

    fn state(&mut self) -> &mut WidgetState {
        self.tree.state.downcast_mut::<WidgetState>()
    }
}

#[test]
fn alternate_screen_wheel_sends_one_key_tap_per_row() {
    let mut terminal = Mounted::new();
    let mut snapshot = (*terminal.widget.handle.frame()).clone();
    snapshot.scroll.alternate_screen = true;
    terminal.widget.snapshot_override = Some(Arc::new(snapshot));
    terminal.widget.scroll_size = 2;
    terminal.send(Event::Mouse(mouse::Event::WheelScrolled {
        delta: ScrollDelta::Lines { x: 0.0, y: -1.0 },
    }));
    assert_eq!(
        keys(&terminal.peer),
        [(KeyAction::Tap, TerminalKey::ArrowDown); 2]
    );
}

/// Escape closes the terminal's context menu on its key-down, which the menu
/// takes. Held a moment longer, the key repeats into the terminal, which never
/// had its press: the program must not take that repeat as an Escape of its
/// own (#4348). A key the terminal did send keeps repeating.
#[test]
fn a_repeat_whose_press_went_elsewhere_is_not_sent_to_the_program() {
    use keyboard::key::{Code, Named};
    let plain = keyboard::Modifiers::empty();
    let escape = keyboard::Key::Named(Named::Escape);
    let mut terminal = Mounted::new();

    terminal.send(down(escape.clone(), Code::Escape, plain, true));
    terminal.send(down(escape.clone(), Code::Escape, plain, true));
    assert_eq!(keys(&terminal.peer), [], "the menu took this key's press");
    // The worker pairs releases with the presses it wrote, so the release
    // is its to drop.
    terminal.send(up(escape.clone(), Code::Escape));
    assert_eq!(
        keys(&terminal.peer),
        [(KeyAction::Release, TerminalKey::Escape)]
    );

    terminal.send(down(escape.clone(), Code::Escape, plain, false));
    terminal.send(down(escape.clone(), Code::Escape, plain, true));
    terminal.send(up(escape.clone(), Code::Escape));
    assert_eq!(
        keys(&terminal.peer),
        [
            (KeyAction::Press, TerminalKey::Escape),
            (KeyAction::Repeat, TerminalKey::Escape),
            (KeyAction::Release, TerminalKey::Escape),
        ]
    );
    // Released, the key is nobody's again.
    terminal.send(down(escape, Code::Escape, plain, true));
    assert_eq!(keys(&terminal.peer), []);
}

/// The key-up of a key held while a shortcut moves the focus, or while the
/// window loses the keyboard, never comes here. The program is told anyway, or
/// it would take the key for held.
#[test]
fn leaving_releases_the_keys_still_held() {
    use keyboard::key::Code;
    let plain = keyboard::Modifiers::empty();
    let j = keyboard::Key::Character("j".into());
    let pressed = (KeyAction::Press, TerminalKey::Character('j'));
    let released = (KeyAction::Release, TerminalKey::Character('j'));
    let redraw = || Event::Window(window::Event::RedrawRequested(Instant::now()));
    let mut terminal = Mounted::new();

    terminal.send(down(j.clone(), Code::KeyJ, plain, false));
    terminal.widget.model_focused = false;
    terminal.send(redraw());
    terminal.send(redraw());
    assert_eq!(keys(&terminal.peer), [pressed, released]);

    terminal.widget.model_focused = true;
    terminal.send(redraw());
    assert_eq!(keys(&terminal.peer), [], "returning presses nothing");

    terminal.send(down(j.clone(), Code::KeyJ, plain, false));
    terminal.send(Event::Window(window::Event::Unfocused));
    assert_eq!(keys(&terminal.peer), [pressed, released]);

    // Switching tabs takes the widget down without another event.
    terminal.send(down(j, Code::KeyJ, plain, false));
    let Mounted { peer, tree, .. } = terminal;
    drop(tree);
    assert_eq!(keys(&peer), [pressed, released]);
}

/// Shift with Num Lock on makes a keypad 4 a Left. When Shift comes up first,
/// the same key repeats and comes up as a 4, which the program never had: it
/// would take Left for held.
#[test]
fn a_keypad_key_comes_up_as_it_went_down() {
    use cagents::terminal::KeypadKey;
    use keyboard::key::{Code, Named};
    let left = keyboard::Key::Named(Named::ArrowLeft);
    let four = keyboard::Key::Character("4".into());
    let mut terminal = Mounted::new();
    terminal.send(down(left, Code::Numpad4, keyboard::Modifiers::SHIFT, false));
    terminal.send(down(
        four.clone(),
        Code::Numpad4,
        keyboard::Modifiers::empty(),
        true,
    ));
    terminal.send(up(four, Code::Numpad4));
    let key = TerminalKey::Keypad(KeypadKey::ArrowLeft);
    assert_eq!(
        keys(&terminal.peer),
        [
            (KeyAction::Press, key),
            (KeyAction::Repeat, key),
            (KeyAction::Release, key),
        ]
    );
}

/// Typing brings a view scrolled into the history back to the prompt. A
/// modifier on its own types nothing, an alternate screen has no history, and
/// the reader can turn this off.
#[test]
fn typing_returns_a_scrolled_view_to_the_prompt() {
    use keyboard::key::{Code, Named};
    let plain = keyboard::Modifiers::empty();
    let typed = || {
        down(
            keyboard::Key::Character("l".into()),
            Code::KeyL,
            plain,
            false,
        )
    };
    let scrolled = |alternate_screen| {
        let mut terminal = Mounted::new();
        let mut snapshot = (*terminal.widget.handle.frame()).clone();
        snapshot.scroll.total = 100;
        snapshot.scroll.len = 20;
        snapshot.scroll.offset = 30;
        snapshot.scroll.alternate_screen = alternate_screen;
        terminal.widget.snapshot_override = Some(Arc::new(snapshot));
        terminal
    };

    let mut terminal = scrolled(false);
    terminal.send(down(
        keyboard::Key::Named(Named::Shift),
        Code::ShiftLeft,
        plain,
        false,
    ));
    assert!(terminal.state().owed_scroll.is_none());
    terminal.send(typed());
    assert!(matches!(
        terminal.state().owed_scroll,
        Some(ViewportScroll::Bottom)
    ));

    let mut terminal = scrolled(false);
    terminal.widget.scroll_on_input = false;
    terminal.send(typed());
    assert!(terminal.state().owed_scroll.is_none());

    let mut terminal = scrolled(true);
    terminal.send(typed());
    assert!(terminal.state().owed_scroll.is_none());

    // A Ctrl+V held back for an image is typing too, though its owner sends it.
    for scroll_on_input in [true, false] {
        let mut terminal = scrolled(false);
        let mut snapshot = (*terminal.widget.current_snapshot()).clone();
        snapshot.scroll.bracketed_paste = true;
        terminal.widget.snapshot_override = Some(Arc::new(snapshot));
        terminal.widget.key_pastes_images = true;
        terminal.widget.on_clipboard_paste = Some(Box::new(|_| ()));
        terminal.widget.scroll_on_input = scroll_on_input;
        terminal.send(down(
            keyboard::Key::Character("v".into()),
            Code::KeyV,
            keyboard::Modifiers::CTRL,
            false,
        ));
        assert_eq!(terminal.state().image_keys.len(), 1, "held for an image");
        assert_eq!(terminal.state().owed_scroll.is_some(), scroll_on_input);
    }
}

/// The copy chord is the widget's. When its Shift (or Command) comes up first,
/// the held key repeats as the program's own chord, which for Control+C is an
/// interrupt: the program never had the press, so it gets no repeat either.
#[test]
fn a_repeat_after_a_clipboard_chord_is_not_sent_to_the_program() {
    use keyboard::{Modifiers, key::Code};
    #[cfg(target_os = "linux")]
    let (chord, left) = (Modifiers::CTRL | Modifiers::SHIFT, Modifiers::CTRL);
    #[cfg(target_os = "macos")]
    let (chord, left) = (Modifiers::LOGO, Modifiers::empty());
    let c = keyboard::Key::Character("c".into());
    let mut terminal = Mounted::new();

    terminal.send(down(c.clone(), Code::KeyC, chord, false));
    terminal.send(down(c.clone(), Code::KeyC, left, true));
    assert_eq!(keys(&terminal.peer), []);
    // Pressed on its own, the same key is the program's.
    terminal.send(up(c.clone(), Code::KeyC));
    terminal.peer.fence();
    terminal.send(down(c.clone(), Code::KeyC, left, false));
    terminal.send(down(c, Code::KeyC, left, true));
    assert_eq!(
        keys(&terminal.peer)
            .into_iter()
            .map(|(action, _)| action)
            .collect::<Vec<_>>(),
        [KeyAction::Press, KeyAction::Repeat]
    );
}

/// With text selected, Escape drops the selection and is not the program's.
/// The repeat of an Escape that closed the context menu is not a second
/// Escape, so it leaves the selection; and held after dropping one, the key
/// does not start reaching the program.
#[test]
fn an_escape_repeat_neither_drops_a_selection_nor_reaches_the_program() {
    use keyboard::key::{Code, Named};
    let plain = keyboard::Modifiers::empty();
    let escape = keyboard::Key::Named(Named::Escape);
    let mut terminal = Mounted::new();
    let selection = Selection::new(
        SelectionCell { row: 0, column: 0 },
        SelectionMode::Character,
        SelectionGrid {
            rows: &[],
            offset: 0,
            columns: 0,
        },
    );
    terminal.state().selection = Some(selection);

    terminal.send(down(escape.clone(), Code::Escape, plain, true));
    assert_eq!(terminal.state().selection, Some(selection));
    terminal.send(up(escape.clone(), Code::Escape));
    terminal.peer.fence();

    terminal.send(down(escape.clone(), Code::Escape, plain, false));
    assert_eq!(terminal.state().selection, None);
    terminal.send(down(escape.clone(), Code::Escape, plain, true));
    terminal.send(up(escape, Code::Escape));
    assert_eq!(keys(&terminal.peer), []);
}

/// A terminal left while it had the focus comes back in a new widget, perhaps
/// beside the pane that has it now. Its program must not go on thinking it does.
#[test]
fn a_remounted_terminal_reports_that_it_lost_the_focus() {
    let mut terminal = Mounted::new();
    let redraw = || Event::Window(window::Event::RedrawRequested(Instant::now()));
    let reports = |terminal: &Mounted| -> Vec<bool> {
        let requests = terminal.peer.fence().into_iter();
        requests
            .filter_map(|request| match request {
                ClientRequest::Focus { focused, .. } => Some(focused),
                _ => None,
            })
            .collect()
    };
    terminal.widget.model_focused = false;
    terminal.tree = Tree::new(&terminal.widget as &dyn Widget<(), Theme, Renderer>);
    terminal.send(redraw());
    assert_eq!(reports(&terminal), [false]);
    terminal.send(redraw());
    assert!(reports(&terminal).is_empty(), "said once");
}

/// Text goes to the program whether or not its cursor shows, so an input
/// method must stay open: closed, the first letters of a word go in raw.
#[test]
fn composing_stays_possible_while_the_cursor_is_hidden_or_out_of_view() {
    use cagents::terminal::CursorSnapshot;
    let mut terminal = Mounted::new();
    let geometry = terminal
        .widget
        .geometry(Rectangle::with_size(Size::new(640.0, 320.0)));
    let last_row = geometry.rows - 1;
    let mut composes_at = |cursor: Option<(u16, u16)>, visible| {
        let mut snapshot = (*terminal.widget.handle.frame()).clone();
        snapshot.cursor = cursor.map(|(column, row)| CursorSnapshot {
            column,
            row,
            shape: CursorShape::Block,
            color: Rgb::default(),
            visible,
            blinking: false,
        });
        terminal.widget.snapshot_override = Some(Arc::new(snapshot));
        match terminal.send(Event::Window(
            window::Event::RedrawRequested(Instant::now()),
        )) {
            InputMethod::Enabled { cursor, .. } => Some(cursor),
            InputMethod::Disabled => None,
        }
    };

    assert_eq!(
        composes_at(Some((3, 2)), false),
        geometry.cell_bounds(3, 2),
        "the program hides its cursor"
    );
    let bottom = geometry.cell_bounds(3, last_row);
    assert!(bottom.is_some());
    assert_eq!(
        composes_at(Some((3, last_row + 40)), false),
        bottom,
        "the prompt is scrolled out of view"
    );
    assert_eq!(composes_at(None, false), geometry.cell_bounds(0, last_row));

    terminal.widget.model_focused = false;
    assert_eq!(
        terminal.send(Event::Window(window::Event::RedrawRequested(
            Instant::now(),
        ))),
        InputMethod::Disabled
    );
}

/// The pane keeps counting its "Select all" requests while its widget is taken
/// down and mounted again, as by switching worktrees. Coming back selects
/// nothing, so the next Escape is the program's.
#[test]
fn a_remounted_terminal_does_not_repeat_an_earlier_select_all() {
    use keyboard::key::{Code, Named};
    let escape = || {
        down(
            keyboard::Key::Named(Named::Escape),
            Code::Escape,
            keyboard::Modifiers::empty(),
            false,
        )
    };
    let mut terminal = Mounted::new();
    let mut live = (*terminal.widget.handle.frame()).clone();
    live.columns = 80;
    live.scroll.total = 100;
    live.scroll.len = 20;
    live.scroll.offset = 80;
    let live = Arc::new(live);
    // A terminal hidden for a while comes back without its screen at first.
    let hibernated = Arc::new(RenderSnapshot::detached(1));

    for first in [live.clone(), hibernated] {
        terminal.widget.select_all_request = 1;
        terminal.widget.snapshot_override = Some(first);
        terminal.tree = Tree::new(&terminal.widget as &dyn Widget<(), Theme, Renderer>);
        terminal.send(Event::Window(
            window::Event::RedrawRequested(Instant::now()),
        ));
        terminal.widget.snapshot_override = Some(live.clone());
        terminal.peer.fence();
        terminal.send(escape());
        assert_eq!(
            keys(&terminal.peer),
            [(KeyAction::Press, TerminalKey::Escape)]
        );

        terminal.widget.select_all_request = 2;
        terminal.send(Event::Window(
            window::Event::RedrawRequested(Instant::now()),
        ));
        let selection = terminal.state().selection.expect("asked for while shown");
        assert_eq!(
            selection.span(),
            (
                SelectionCell { row: 0, column: 0 },
                SelectionCell {
                    row: 99,
                    column: 79
                }
            )
        );
    }
}

#[test]
fn command_errors_name_the_gesture_and_suppress_self_retrying_backpressure() {
    use cagents::model::TerminalId;
    use cagents_terminal_client::HostedTerminalHandle;

    let (handle, release_guard) =
        HostedTerminalHandle::blocked_commands_for_test(TerminalId::new());
    let widget = TerminalWidget::new(handle.clone())
        .id(Id::new("errors"))
        .model_focused(true)
        .width_settled(true)
        .on_command_error(|command, error| (command, error));
    let mut state = WidgetState::default();
    let bounds = Rectangle::with_size(Size::new(640.0, 320.0));
    let geometry =
        TerminalGeometry::new(bounds, DEFAULT_FONT_SIZE, 1.0, "", LINE_HEIGHT_RATIO, 8.0);

    // 1. Resize `Full` retries via NextFrame redraw and emits no error.
    state.pty_size.pending = Some((
        geometry.terminal_size(),
        Instant::now() - RESIZE_SETTLE - Duration::from_millis(1),
    ));
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    widget.synchronize_size(&mut state, geometry, &mut shell);
    assert_eq!(shell.redraw_request(), window::RedrawRequest::NextFrame);
    assert!(
        messages.is_empty(),
        "resize Full must stay silent: {messages:?}"
    );

    // 2. Focus `Full` retries via request_redraw and emits no error.
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    widget.synchronize_focus(&mut state, &mut shell);
    assert!(shell.redraw_request() != window::RedrawRequest::Wait);
    assert!(
        messages.is_empty(),
        "focus Full must stay silent: {messages:?}"
    );

    // 3. Mouse motion `Full` stays silent, while wheel reports Scroll and clicks report Input.
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    assert!(!widget.send_mouse(
        &state,
        geometry,
        Point::new(40.0, 40.0),
        MouseAction::Motion,
        None,
        &mut shell,
    ));
    assert!(
        messages.is_empty(),
        "mouse motion Full must stay silent: {messages:?}"
    );

    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    assert!(!widget.send_mouse(
        &state,
        geometry,
        Point::new(40.0, 40.0),
        MouseAction::Press,
        Some(MouseButton::WheelUp),
        &mut shell,
    ));
    assert_eq!(
        messages,
        vec![(TerminalWidgetCommand::Scroll, TerminalSendError::Full)]
    );

    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    assert!(!widget.send_mouse(
        &state,
        geometry,
        Point::new(40.0, 40.0),
        MouseAction::Press,
        Some(MouseButton::Left),
        &mut shell,
    ));
    assert_eq!(
        messages,
        vec![(TerminalWidgetCommand::Input, TerminalSendError::Full)]
    );

    // 4. Scroll `Full` reports Scroll, not Input.
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    widget.apply_scroll(ViewportScroll::Lines(-3), &mut shell);
    assert_eq!(
        messages,
        vec![(TerminalWidgetCommand::Scroll, TerminalSendError::Full)]
    );

    // 5. Paste `Full` reports Paste, not Input.
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    widget.paste("hello".to_owned(), &mut shell);
    assert_eq!(
        messages,
        vec![(TerminalWidgetCommand::Paste, TerminalSendError::Full)]
    );

    // 6. Keyboard press `Full` reports Input.
    let mut tree = Tree::new(
        &widget as &dyn Widget<(TerminalWidgetCommand, TerminalSendError), Theme, Renderer>,
    );
    let renderer = renderer();
    let size = Size::new(640.0, 320.0);
    let layout = layout::Node::new(size);
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    let mut widget = widget;
    widget.update(
        &mut tree,
        &down(
            keyboard::Key::Character("x".into()),
            keyboard::key::Code::KeyX,
            keyboard::Modifiers::empty(),
            false,
        ),
        Layout::new(&layout),
        mouse::Cursor::Available(Point::new(80.0, 80.0)),
        &renderer,
        &mut clipboard::Null,
        &mut shell,
        &bounds,
    );
    assert_eq!(
        messages,
        vec![(TerminalWidgetCommand::Input, TerminalSendError::Full)]
    );

    // 7. Once closed, resize reports Resize on a live widget and stays silent on read_only;
    // focus reports Input only when focused and stays silent on unfocused blur.
    release_guard();
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    widget.synchronize_size(&mut state, geometry, &mut shell);
    assert_eq!(
        messages,
        vec![(TerminalWidgetCommand::Resize, TerminalSendError::Closed)]
    );

    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    widget.synchronize_focus(&mut state, &mut shell);
    assert_eq!(
        messages,
        vec![(TerminalWidgetCommand::Input, TerminalSendError::Closed)]
    );

    let unfocused_widget = TerminalWidget::new(handle.clone())
        .id(Id::new("errors-blur"))
        .model_focused(false)
        .on_command_error(|command, error| (command, error));
    let mut blur_state = WidgetState {
        focused: Some(true),
        ..WidgetState::default()
    };
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    unfocused_widget.synchronize_focus(&mut blur_state, &mut shell);
    assert!(
        messages.is_empty(),
        "unfocused focus-out Closed must stay silent: {messages:?}"
    );

    let read_only_widget = TerminalWidget::new(handle)
        .id(Id::new("errors-ro"))
        .read_only(true)
        .width_settled(true)
        .on_command_error(|command, error| (command, error));
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    read_only_widget.synchronize_size(&mut state, geometry, &mut shell);
    assert!(
        messages.is_empty(),
        "read_only resize Closed must stay silent: {messages:?}"
    );
}

/// Rows of text, `offset` rows into a history of a hundred.
fn grid(rows: &[&str], offset: u64) -> RenderSnapshot {
    let cells = |text: &str| {
        text.chars()
            .map(|character| CellSnapshot {
                text: cagents::terminal::CellText::new(&character.to_string()),
                ..CellSnapshot::default()
            })
            .collect()
    };
    RenderSnapshot {
        generation: 1,
        columns: 5,
        rows: rows.len() as u16,
        scroll: ScrollSnapshot {
            total: 100,
            offset,
            len: rows.len() as u64,
            pruned: 7,
            ..ScrollSnapshot::default()
        },
        lines: rows
            .iter()
            .map(|text| {
                Arc::new(RowSnapshot {
                    cells: cells(text),
                    ..RowSnapshot::default()
                })
            })
            .collect(),
        ..RenderSnapshot::empty()
    }
}

/// A terminal that is out of reach can still be read and copied from. It is
/// sent nothing meanwhile, and once it is back the new connection is told
/// what the old one was.
#[test]
fn a_selection_outlasts_the_time_its_terminal_is_out_of_reach() {
    let redraw = || Event::Window(window::Event::RedrawRequested(Instant::now()));
    let mut terminal = Mounted::new();
    let screen = Arc::new(grid(&["hello"], 40));
    terminal.widget.snapshot_override = Some(screen.clone());
    terminal.send(redraw());
    terminal.peer.fence();
    let shown = TerminalWidget::<()>::selection_grid(&screen);
    let selected = Selection::new(
        SelectionCell { row: 47, column: 0 },
        SelectionMode::Character,
        shown,
    )
    .extended_to(SelectionCell { row: 47, column: 4 }, shown);
    terminal.state().selection = Some(selected);
    assert_eq!(terminal.state().focused, Some(true));

    terminal.widget.paused = true;
    terminal.widget.read_only = true;
    terminal.send(redraw());
    terminal.send(down(
        keyboard::Key::Character("x".into()),
        keyboard::key::Code::KeyX,
        keyboard::Modifiers::empty(),
        false,
    ));
    terminal.send(redraw());
    assert!(terminal.peer.fence().is_empty(), "it is sent nothing");
    let copied = TerminalWidget::<()>::selected_text(&screen, terminal.state());
    assert_eq!(copied.as_deref(), Some("hello"));

    // Attached again, before its first screen has come.
    terminal.widget.paused = false;
    terminal.widget.read_only = false;
    terminal.widget.snapshot_override = Some(Arc::new(RenderSnapshot::empty()));
    terminal.send(redraw());
    assert_eq!(terminal.state().focused, Some(true), "told its focus again");
    assert!(terminal.state().selection.is_some());
    terminal.widget.snapshot_override = Some(screen);
    terminal.send(redraw());
    assert!(terminal.state().selection.is_some());

    // Another grid's rows aren't what was selected.
    let mut other = grid(&["other"], 0);
    other.scroll.total = 1;
    terminal.widget.snapshot_override = Some(Arc::new(other));
    terminal.send(redraw());
    assert!(terminal.state().selection.is_none());
}

/// Tab stays in a terminal that is out of reach, so Enter is what presses the
/// button beneath it. A held Enter, from a command typed as the link went,
/// doesn't.
#[test]
fn enter_in_a_terminal_out_of_reach_is_what_its_pane_makes_of_it() {
    let mut terminal = Mounted::new();
    terminal.widget = widget(&terminal.peer)
        .paused(true)
        .on_read_only_submit(Some(()));
    let layout = layout::Node::new(Size::new(640.0, 320.0));
    let mut pressed = |repeat| {
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        terminal.widget.update(
            &mut terminal.tree,
            &down(
                keyboard::Key::Named(keyboard::key::Named::Enter),
                keyboard::key::Code::Enter,
                keyboard::Modifiers::empty(),
                repeat,
            ),
            Layout::new(&layout),
            mouse::Cursor::Available(Point::new(80.0, 80.0)),
            &terminal.renderer,
            &mut clipboard::Null,
            &mut shell,
            &Rectangle::with_size(Size::new(640.0, 320.0)),
        );
        messages.len()
    };
    assert_eq!(pressed(true), 0);
    assert_eq!(pressed(false), 1);
    assert!(keys(&terminal.peer).is_empty());
}

#[test]
fn a_terminal_out_of_reach_shows_its_lowest_written_rows() {
    let shown = |rows: &[&str], room, cursor| {
        let mut snapshot = grid(rows, 40);
        snapshot.cursor = Some(CursorSnapshot {
            column: 0,
            row: cursor,
            shape: CursorShape::Block,
            color: Rgb::default(),
            visible: true,
            blinking: false,
        });
        let shown = lowest_rows(Arc::new(snapshot), room);
        let text = shown
            .lines
            .iter()
            .map(|line| line.cells.iter().map(|cell| cell.text.as_str()).collect())
            .collect::<Vec<String>>();
        (
            text,
            shown.scroll.top(),
            shown.cursor.map(|cursor| cursor.row),
        )
    };
    let strings = |rows: &[&str]| rows.iter().map(ToString::to_string).collect::<Vec<_>>();

    // The prompt is at the end, and a row is known by the same name.
    assert_eq!(
        shown(&["a", "b", "c"], 2, 2),
        (strings(&["b", "c"]), 48, Some(1))
    );
    // Room is taken from the blank rows first.
    assert_eq!(
        shown(&["a", "b", " ", ""], 2, 1),
        (strings(&["a", "b"]), 47, Some(1))
    );
    assert_eq!(shown(&["a"], 2, 0), (strings(&["a"]), 47, Some(0)));
}

use super::*;
use crate::ui_controls::{
    accessibility_probe::headless_renderer, culled_column, hover_reveal::region,
};
use cosmic::{
    iced::{
        Color,
        advanced::{clipboard, renderer::Headless, widget::operation::focusable},
        runtime::{
            UserInterface,
            user_interface::{self, Cache},
        },
        window,
    },
    widget,
};
use iced_accessibility::accesskit::{Node, NodeId, Role, Toggled, TreeId};
use std::time::{Duration, Instant};

const ROW: f32 = 48.0;
/// The middle of a row's first line, where its glyph is, and of its second,
/// where the tile is.
const LINE: f32 = 14.0;
const TILE_LINE: f32 = 34.0;
const WINDOW: Size = Size::new(320.0, 240.0);
/// How many rows fill the window.
const SHOWN: usize = 5;
const GLYPH_SHADE: [u8; 3] = [0, 255, 0];

/// What a list hears from its rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Heard {
    Open(usize),
    Press(usize),
    Reach(usize),
    End,
}

/// The rows of a list, each a button with its mark at the leading edge.
#[derive(Clone, Copy)]
struct Rows {
    count: usize,
    /// The state of the first row; the others are unchecked.
    first: CheckState,
    ready: bool,
    /// Whether a row shows its tile while the pointer is anywhere on it.
    hover: bool,
    /// Whether the marks are Tab stops.
    stops: bool,
    /// Whether every row shows its tile.
    selecting: bool,
}

fn stop(index: usize) -> Id {
    Id::new(format!("mark-{index}"))
}

impl Rows {
    fn view<'a>(self) -> Element<'a, Heard> {
        let sweep = MarkSweep::new();
        let marks = sweep.clone();
        let list = culled_column((0..self.count as u64).collect(), move |index| {
            self.row(&marks, index)
        })
        .estimate(ROW);
        widget::scrollable(mark_sweep(list, &sweep).on_end(Heard::End))
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn row<'a>(self, sweep: &MarkSweep, index: usize) -> Element<'a, Heard> {
        let [red, green, blue] = GLYPH_SHADE;
        let glyph = widget::container(widget::Space::new().width(16).height(16)).class(
            cosmic::theme::Container::custom(move |_| widget::container::Style {
                background: Some(Color::from_rgb8(red, green, blue).into()),
                ..Default::default()
            }),
        );
        let state = if index == 0 {
            self.first
        } else {
            CheckState::Unchecked
        };
        let over = Region::new();
        let mut mark = row_mark(state, format!("Select {index}"))
            .beneath(glyph, LINE, TILE_LINE)
            .shown(self.selecting)
            .on_press_maybe(self.ready.then_some(Heard::Press(index)))
            .sweep(sweep, Heard::Reach(index));
        if self.hover {
            mark = mark.region(&over);
        }
        if self.stops {
            mark = mark.id(stop(index));
        }
        let content = widget::row::with_children(vec![
            mark.into(),
            widget::Space::new().width(Length::Fill).into(),
        ]);
        let button = widget::button::custom(content)
            .padding(0)
            .width(Length::Fill)
            .height(Length::Fixed(ROW))
            .on_press(Heard::Open(index));
        region(button, &over)
    }
}

/// A list in a window, built again for every event and driven as the runtime
/// drives it.
struct Window {
    rows: Rows,
    cache: Option<Cache>,
    renderer: Renderer,
    pointer: mouse::Cursor,
    now: Instant,
}

impl Window {
    fn new(count: usize) -> Self {
        Self {
            rows: Rows {
                count,
                first: CheckState::Unchecked,
                ready: true,
                hover: true,
                stops: false,
                selecting: false,
            },
            cache: None,
            renderer: headless_renderer(),
            pointer: mouse::Cursor::Unavailable,
            now: Instant::now(),
        }
    }

    fn with<T>(
        &mut self,
        f: impl FnOnce(
            &mut UserInterface<'_, Heard, Theme, Renderer>,
            &mut Renderer,
            mouse::Cursor,
        ) -> T,
    ) -> T {
        let cache = self.cache.take().unwrap_or_default();
        let mut ui = UserInterface::build(self.rows.view(), WINDOW, cache, &mut self.renderer);
        let result = f(&mut ui, &mut self.renderer, self.pointer);
        self.cache = Some(ui.into_cache());
        result
    }

    /// Sends `event`. Returns what the list heard, and whether a frame was
    /// asked for.
    fn send(&mut self, event: Event) -> (Vec<Heard>, bool) {
        self.with(|ui, renderer, pointer| {
            let mut heard = Vec::new();
            let (state, _) = ui.update(
                &[event],
                pointer,
                renderer,
                &mut clipboard::Null,
                &mut heard,
            );
            let asks = matches!(
                state,
                user_interface::State::Updated {
                    redraw_request: window::RedrawRequest::NextFrame,
                    ..
                }
            );
            (heard, asks)
        })
    }

    /// Draws a frame, long enough after the last for any motion to be over.
    fn frame(&mut self) -> (Vec<Heard>, bool) {
        self.now += Duration::from_secs(1);
        self.send(Event::Window(window::Event::RedrawRequested(self.now)))
    }

    fn point(&mut self, x: f32, y: f32) -> Vec<Heard> {
        let position = Point::new(x, y);
        self.pointer = mouse::Cursor::Available(position);
        self.send(Event::Mouse(mouse::Event::CursorMoved { position }))
            .0
    }

    fn press(&mut self) -> Vec<Heard> {
        self.send(Event::Mouse(mouse::Event::ButtonPressed(
            mouse::Button::Left,
        )))
        .0
    }

    fn release(&mut self) -> Vec<Heard> {
        self.send(Event::Mouse(mouse::Event::ButtonReleased(
            mouse::Button::Left,
        )))
        .0
    }

    /// Whether the row `index` places from the window's top draws a tile. Its
    /// glyph is there whether or not it does.
    fn shows_tile(&mut self, index: usize) -> bool {
        self.frame();
        let (width, height) = (WINDOW.width as u32, WINDOW.height as u32);
        let pixels = self.with(|ui, renderer, pointer| {
            ui.draw(
                renderer,
                &Theme::dark(),
                &renderer::Style::default(),
                pointer,
            );
            renderer.screenshot(Size::new(width, height), 1.0, Color::BLACK)
        });
        let pixel = |x: usize, line: f32| {
            let y = (index as f32 * ROW + line) as usize;
            let at = (y * width as usize + x) * 4;
            <[u8; 3]>::try_from(&pixels[at..at + 3]).unwrap()
        };
        assert_eq!(pixel(15, LINE), GLYPH_SHADE, "what the row is stays");
        // Up and to the left of the middle, where no check or dash passes,
        // against the row beside it.
        pixel(15 - 5, TILE_LINE - 5.0) != pixel(3, TILE_LINE - 5.0)
    }

    /// The rows' marks as assistive technology meets them, from the top.
    fn announced(&mut self) -> Vec<Node> {
        self.with(|ui, _, pointer| {
            let tree = ui.a11y_nodes(pointer);
            let mut marks: Vec<Node> = tree
                .root()
                .iter()
                .chain(tree.children())
                .map(|node| node.node().clone())
                .filter(|node| node.role() == Role::CheckBox)
                .collect();
            let top = |node: &Node| node.bounds().map_or(0.0, |bounds| bounds.y0);
            marks.sort_by(|a, b| top(a).total_cmp(&top(b)));
            marks
        })
    }
}

#[test]
fn a_row_shows_its_tile_while_it_is_pointed_at_checked_or_has_the_keyboard() {
    let mut window = Window::new(SHOWN);
    assert!(!window.shows_tile(0) && !window.shows_tile(1));
    window.point(200.0, 60.0);
    assert!(!window.shows_tile(0));
    assert!(window.shows_tile(1), "the pointer is on the second row");
    window.rows.first = CheckState::Checked;
    assert!(window.shows_tile(0));
    window.point(200.0, 400.0);
    assert!(window.shows_tile(0), "checked, wherever the pointer is");
    assert!(!window.shows_tile(1));

    window.rows.stops = true;
    window.with(|ui, renderer, _| {
        ui.operate(renderer, &mut focusable::focus::<()>(stop(2)));
    });
    assert!(window.shows_tile(2), "the keyboard is on the third");
    assert!(!window.shows_tile(1));

    window.rows.selecting = true;
    assert!((0..SHOWN).all(|row| window.shows_tile(row)));
}

#[test]
fn a_mark_without_a_region_shows_its_tile_when_pointed_at_or_partly_checked() {
    let mut window = Window::new(SHOWN);
    window.rows.hover = false;
    window.point(200.0, 10.0);
    assert!(
        !window.shows_tile(0),
        "the pointer is elsewhere on its header"
    );
    window.point(10.0, 10.0);
    assert!(window.shows_tile(0));
    window.rows.first = CheckState::Mixed;
    window.point(200.0, 400.0);
    assert!(window.shows_tile(0), "a dash, wherever the pointer is");
    assert_eq!(window.announced()[0].toggled(), Some(Toggled::Mixed));
}

#[test]
fn the_glyph_and_the_tile_keep_their_places_whatever_the_state() {
    let renderer = headless_renderer();
    for two_lines in [true, false] {
        for state in [
            CheckState::Unchecked,
            CheckState::Mixed,
            CheckState::Checked,
        ] {
            let mut mark = row_mark(state, "Select").on_press(Heard::Press(0));
            if two_lines {
                let glyph = widget::Space::new().width(16).height(16);
                mark = mark.beneath(glyph, LINE, TILE_LINE);
            }
            let mut mark = Element::from(mark);
            let mut tree = Tree::new(mark.as_widget());
            let node = mark.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(300.0, ROW)),
            );
            assert_eq!(node.size(), Size::new(30.0, ROW), "it fills its row");
            let [glyph, tile] = [GLYPH, TILE].map(|part| node.children()[part].bounds());
            let line = if two_lines { TILE_LINE } else { ROW / 2.0 };
            assert_eq!(tile.center(), Point::new(15.0, line));
            assert!(!two_lines || glyph.center() == Point::new(15.0, LINE));
            assert!(!two_lines || glyph.y + glyph.height < tile.y, "apart");
        }
    }
}

#[test]
fn a_press_anywhere_on_the_leading_edge_is_the_marks_and_not_the_rows() {
    let mut window = Window::new(SHOWN);
    for (x, y) in [(1.0, 1.0), (28.0, 47.0), (15.0, LINE)] {
        window.point(x, y);
        assert_eq!(window.press(), [Heard::Press(0)], "as the button goes down");
        assert_eq!(window.release(), [Heard::End]);
    }
    window.point(31.0, 20.0);
    assert_eq!(window.press(), []);
    assert_eq!(window.release(), [Heard::Open(0)]);

    // One that can't be pressed leaves the press to its row.
    window.rows.ready = false;
    window.point(10.0, 20.0);
    assert!(!window.shows_tile(0));
    assert_eq!(window.press(), []);
    assert_eq!(window.release(), [Heard::Open(0)]);
    window.rows.first = CheckState::Checked;
    assert!(window.shows_tile(0), "it still says that it is checked");
}

#[test]
fn a_tap_presses_as_it_lifts() {
    let mut window = Window::new(SHOWN);
    window.point(10.0, 20.0);
    let (id, position) = (touch::Finger(1), Point::new(10.0, 20.0));
    let pressed = || Event::Touch(touch::Event::FingerPressed { id, position });
    let lifted = || Event::Touch(touch::Event::FingerLifted { id, position });
    let lost = || Event::Touch(touch::Event::FingerLost { id, position });
    assert_eq!(window.send(pressed()).0, []);
    assert!(window.shows_tile(0));
    assert_eq!(window.send(lifted()).0, [Heard::Press(0)]);
    assert!(!window.shows_tile(0), "a lifted finger hovers nothing");
    window.send(pressed());
    window.send(lost());
    assert_eq!(window.send(lifted()).0, []);
}

#[test]
fn every_row_is_announced_as_a_checkbox_whether_or_not_its_tile_is_drawn() {
    let mut window = Window::new(SHOWN);
    window.rows.first = CheckState::Checked;
    let marks = window.announced();
    assert_eq!(marks.len(), SHOWN);
    for (index, mark) in marks.iter().enumerate() {
        assert_eq!(mark.label(), Some(&*format!("Select {index}")));
        assert_eq!(mark.toggled(), Some(Toggled::from(index == 0)));
        assert!(mark.supports_action(Action::Click) && !mark.supports_action(Action::Focus));
        let bounds = mark.bounds().expect("it says where it is");
        assert_eq!((bounds.width(), bounds.height()), (30.0, f64::from(ROW)));
    }

    window.rows.stops = true;
    let marks = window.announced();
    assert!(marks.iter().all(|mark| mark.supports_action(Action::Focus)));
    let click = ActionRequest {
        action: Action::Click,
        target_tree: TreeId::ROOT,
        target_node: NodeId(0),
        data: None,
    };
    let (heard, _) = window.send(Event::A11y(stop(3), click));
    assert_eq!(heard, [Heard::Press(3)]);
}

#[test]
fn a_held_press_reaches_each_row_once_as_the_pointer_comes_to_it() {
    let mut window = Window::new(SHOWN);
    window.point(10.0, 10.0);
    assert_eq!(window.press(), [Heard::Press(0)]);
    assert_eq!(window.point(12.0, 30.0), [], "it is on this row already");
    assert_eq!(window.point(200.0, 60.0), [Heard::Reach(1)]);
    assert_eq!(window.point(201.0, 70.0), []);
    assert_eq!(window.point(10.0, 150.0), [Heard::Reach(3)]);
    assert_eq!(window.point(10.0, 400.0), [Heard::Reach(4)], "past the end");
    assert_eq!(window.point(10.0, 500.0), []);
    assert_eq!(window.point(10.0, -50.0), [Heard::Reach(0)], "past the top");
    assert_eq!(window.release(), [Heard::End]);
    assert_eq!(window.point(10.0, 100.0), []);

    // Only a press on a mark begins one.
    window.point(200.0, 10.0);
    window.press();
    assert_eq!(window.point(10.0, 100.0), []);
    assert_eq!(window.release(), []);
}

#[test]
fn a_held_press_goes_on_to_rows_that_were_not_there_when_it_began() {
    let mut window = Window::new(200);
    window.frame();
    window.point(10.0, 10.0);
    assert_eq!(window.press(), [Heard::Press(0)]);
    let far = 4000.0;
    let mut heard = window
        .send(Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels { x: 0.0, y: -far },
        }))
        .0;
    for _ in 0..3 {
        heard.extend(window.frame().0);
    }
    let under = ((far + 10.0) / ROW) as usize;
    assert_eq!(heard, [Heard::Reach(under)]);
    assert_eq!(window.point(10.0, 60.0), [Heard::Reach(under + 1)]);
    assert_eq!(
        window.release(),
        [Heard::End],
        "though its first row is gone"
    );
}

#[test]
fn a_held_press_ends_where_its_release_is_lost() {
    let mut window = Window::new(SHOWN);
    window.point(10.0, 10.0);
    window.press();
    let (heard, _) = window.send(Event::Mouse(mouse::Event::CursorLeft));
    assert_eq!(heard, [Heard::End]);
    assert_eq!(window.point(10.0, 100.0), []);

    window.point(10.0, 10.0);
    window.press();
    window.point(200.0, 10.0);
    assert_eq!(window.press(), [Heard::End], "it can't be down twice");
    assert_eq!(window.point(10.0, 100.0), []);
}

#[test]
fn a_list_at_rest_asks_for_no_frames() {
    let mut window = Window::new(SHOWN);
    window.rows.first = CheckState::Checked;
    window.frame();
    assert!(!window.frame().1);
    // Nor does one whose pointer has come to rest on a mark.
    window.point(10.0, 60.0);
    for _ in 0..3 {
        window.frame();
    }
    assert!(!window.frame().1);
}

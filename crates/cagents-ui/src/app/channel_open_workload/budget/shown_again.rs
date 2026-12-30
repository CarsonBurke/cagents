//! The window keeps a chat's widgets while another channel is shown. Whatever
//! happened meanwhile, the chat must look as it does when its widgets are made
//! anew.
use super::*;
use cagents_ui_transcript::chat_ui::virtualized::constructed_rows;

/// Exchanges in each chat, more than the window shows at once.
const TURNS: usize = 6;
const SIZE: iced::Size = iced::Size::new(1100.0, 760.0);
const NARROW: iced::Size = iced::Size::new(860.0, 560.0);
/// The transcript's scrollbar is this close to the window's right edge. Its
/// thumb tells the height of the whole transcript, of which new widgets have
/// only estimated what is above the view.
const SCROLLBAR: usize = 16;

/// What the window shows: its pixels, and the name and place of each control
/// and text.
struct Picture {
    width: usize,
    pixels: Vec<u8>,
    parts: Vec<(String, iced::Rectangle)>,
}

impl Picture {
    fn of(window: &mut Window) -> Self {
        // Once everything that moves has come to rest.
        window.clock += Duration::from_secs(5);
        window.measure();
        let mut parts = window.parts();
        // Those further down stand where the rows above them are estimated to
        // end, which a row that was laid out before knows better.
        let view = iced::Rectangle::with_size(window.size);
        parts.retain(|(_, place)| view.intersects(place));
        drop(window.frame(&[]));
        let size = iced::Size::new(window.size.width as u32, window.size.height as u32);
        Self {
            width: size.width as usize,
            pixels: iced::advanced::renderer::Headless::screenshot(
                &mut window.renderer,
                size,
                1.0,
                iced::Color::BLACK,
            ),
            parts,
        }
    }

    /// Whether a message can be read in it. A transcript that waits is empty,
    /// and looks the same with any widgets.
    fn shows_a_message(&self) -> bool {
        let said = ["the next change", "cache.get(&key)"];
        let says = |text: &str| said.iter().any(|said| text.contains(said));
        self.parts.iter().any(|(text, _)| says(text))
    }

    /// Where the two differ, if they do. The end of a transcript is drawn to
    /// within a pixel, by the heights of the rows above it, which new widgets
    /// have only estimated. So a part may be that far up or down, and then
    /// squares of the window are compared rather than pixels.
    fn difference(&self, other: &Self) -> Option<String> {
        let mut moved = false;
        for (one, other) in self.parts.iter().zip(&other.parts) {
            let ((name, place), (other_name, other_place)) = (one, other);
            let level = iced::Rectangle {
                y: place.y,
                ..*other_place
            };
            if name != other_name || *place != level || (place.y - other_place.y).abs() >= 1.0 {
                return Some(format!("{one:?} against {other:?}"));
            }
            moved |= place.y != other_place.y;
        }
        if self.parts.len() != other.parts.len() {
            let (one, other) = (self.parts.len(), other.parts.len());
            return Some(format!("{one} parts against {other}"));
        }
        // A pixel up or down gives a square one of its rows for another.
        let (side, most) = if moved { (8, 256 / 8) } else { (1, 0) };
        let differences = self.squares(side).zip(other.squares(side));
        let mut places = differences
            .enumerate()
            .filter(|(_, (one, other))| {
                one.iter()
                    .zip(other)
                    .any(|(one, other)| one.abs_diff(*other) > most)
            })
            .map(|(index, _)| {
                let across = self.width / side;
                (index % across * side, index / across * side)
            })
            .filter(|(x, _)| x + side <= self.width - SCROLLBAR);
        let first = places.next()?;
        let (from, to, count) = places.fold((first, first, 1), |(from, to, count), (x, y)| {
            let from = (x.min(from.0), y.min(from.1));
            let to = (x.max(to.0), y.max(to.1));
            (from, to, count + 1)
        });
        Some(format!(
            "{count} squares of {side} pixels from {from:?} to {to:?}"
        ))
    }

    /// The mean color of each square of `side` pixels, row by row.
    fn squares(&self, side: usize) -> impl Iterator<Item = [u32; 3]> + '_ {
        let height = self.pixels.len() / 4 / self.width;
        let down = (0..height / side).map(move |square| square * side);
        down.flat_map(move |top| {
            (0..self.width / side).map(move |square| {
                let left = square * side;
                let mut sum = [0; 3];
                for y in top..top + side {
                    let row = (y * self.width + left) * 4;
                    for pixel in self.pixels[row..row + side * 4].chunks_exact(4) {
                        for (sum, channel) in sum.iter_mut().zip(pixel) {
                            *sum += u32::from(*channel);
                        }
                    }
                }
                sum.map(|sum| sum / (side * side) as u32)
            })
        })
    }
}

type Act<'a> = &'a dyn Fn(&mut Window);

/// Each case goes on from the one before it.
struct Case<'a> {
    name: &'static str,
    before: Act<'a>,
    while_away: Act<'a>,
    afterwards: Act<'a>,
}

#[test]
fn a_chat_shown_again_looks_as_if_its_widgets_were_new() {
    let scale = Scale {
        worktrees: 6,
        channels: 3,
        chats: 3,
        side_by_side: 1,
        loose_terminals: 1,
        closed_cards: 4,
        historical_views: 8,
    };
    let (mut window, chats, channels) = Window::on(&scale, SIZE, TURNS, 0, None);
    // The first channel has a terminal beside its chat.
    let (chat, left, other) = (&chats[1], channels[1], channels[2]);
    let hosted = window
        .hosted
        .iter()
        .position(|hosted| hosted.target == chat.target)
        .expect("the chat has a connection");
    let over_the_transcript = iced::Point::new(700.0, 300.0);
    let point = |window: &mut Window, position: iced::Point| {
        window.pointer = iced::mouse::Cursor::Available(position);
        window.event(iced::Event::Mouse(iced::mouse::Event::CursorMoved {
            position,
        }));
    };
    let press = |window: &mut Window, event: fn(iced::mouse::Button) -> iced::mouse::Event| {
        window.event(iced::Event::Mouse(event(iced::mouse::Button::Left)));
    };
    let scroll = |window: &mut Window, y: f32| {
        let place =
            |window: &Window| chat_ui::reading_offset_for_test(&window.app, chat.target.card);
        let before = place(window);
        point(window, over_the_transcript);
        window.event(iced::Event::Mouse(iced::mouse::Event::WheelScrolled {
            delta: iced::mouse::ScrollDelta::Pixels { x: 0.0, y },
        }));
        assert_ne!(place(window), before, "the transcript scrolled");
    };
    let goes_on = |window: &mut Window| {
        window.hosted[hosted].go_on(&" and the next step reads the cache".repeat(60));
        chat.say_more_hidden(window);
    };
    let reads_on_to_the_end = |window: &mut Window| scroll(window, -100_000.0);
    let nothing = |_: &mut Window| {};
    let resting = Case {
        name: "nothing happened",
        before: &nothing,
        while_away: &nothing,
        afterwards: &nothing,
    };
    let cases = [
        Case {
            before: &|window| point(window, over_the_transcript),
            ..resting
        },
        Case {
            name: "the chat said more",
            while_away: &goes_on,
            ..resting
        },
        Case {
            name: "the person had scrolled up",
            before: &|window| scroll(window, 700.0),
            ..resting
        },
        Case {
            name: "the person had scrolled up and the chat said more",
            while_away: &goes_on,
            ..resting
        },
        Case {
            name: "the chat said more and the person read on to its end",
            while_away: &goes_on,
            afterwards: &reads_on_to_the_end,
            ..resting
        },
        Case {
            name: "text was selected",
            before: &|window| {
                let before = Picture::of(window);
                press(window, iced::mouse::Event::ButtonPressed);
                point(window, over_the_transcript + iced::Vector::new(90.0, 60.0));
                press(window, iced::mouse::Event::ButtonReleased);
                assert!(
                    before.difference(&Picture::of(window)).is_some(),
                    "the selection shows"
                );
            },
            ..resting
        },
        Case {
            name: "the pointer had left the window and the message was changed",
            before: &|window| {
                window.pointer = iced::mouse::Cursor::Unavailable;
                window.event(iced::Event::Mouse(iced::mouse::Event::CursorLeft));
            },
            while_away: &|window| {
                window.update(Message::ChatUi(chat_ui::Action::Composer(
                    chat.target,
                    iced::widget::text_editor::Action::Edit(
                        iced::widget::text_editor::Edit::Paste(Arc::new(
                            "First the parser.\nThen the cache.\nThen the digest.".into(),
                        )),
                    ),
                )));
            },
            ..resting
        },
        Case {
            name: "the window became narrower",
            while_away: &|window| {
                window.size = NARROW;
                window.measure();
            },
            ..resting
        },
        Case {
            name: "the window became wider, the chat said more and the person read on to its end",
            before: &|window| scroll(window, 700.0),
            while_away: &|window| {
                window.size = SIZE;
                window.measure();
                goes_on(window);
            },
            afterwards: &reads_on_to_the_end,
        },
    ];
    window.open(left);
    chat.assert_arrived(&window);
    let still = Picture::of(&mut window);
    assert_eq!(
        still.difference(&Picture::of(&mut window)),
        None,
        "nothing in the window moves by itself"
    );
    let mut differences = Vec::new();
    let mut differs = |difference: String| {
        // In case what follows doesn't come to its end.
        eprintln!("{difference}");
        differences.push(difference);
    };
    for case in cases {
        (case.before)(&mut window);
        window.open(other);
        assert!(!chat_ui::shown_for_test(&window.app, chat.target.card));
        (case.while_away)(&mut window);
        let built = constructed_rows();
        window.open(left);
        assert!(chat_ui::shown_for_test(&window.app, chat.target.card));
        chat.assert_arrived(&window);
        let rebuilt = constructed_rows() - built;
        if case.name == resting.name && rebuilt > 0 {
            differs(format!("{}: {rebuilt} rows were built again", case.name));
        }
        (case.afterwards)(&mut window);
        let kept = Picture::of(&mut window);
        window.cache = None;
        let new = Picture::of(&mut window);
        for (widgets, picture) in [("kept", &kept), ("new", &new)] {
            if !picture.shows_a_message() {
                let parts = &picture.parts;
                differs(format!(
                    "{}: the {widgets} widgets show no message: {parts:?}",
                    case.name
                ));
            }
        }
        if let Some(difference) = kept.difference(&new) {
            differs(format!("{}: {difference}", case.name));
        }
    }
    assert!(differences.is_empty(), "{differences:#?}");
}

/// What the widgets of chats hold while another channel is shown. Run it alone:
/// the heap count is process-wide.
#[test]
#[ignore = "a measurement, not a check"]
fn what_the_widgets_of_chats_not_shown_hold() {
    let scale = Scale {
        worktrees: 12,
        channels: 9,
        chats: 9,
        side_by_side: 1,
        loose_terminals: 0,
        closed_cards: 4,
        historical_views: 8,
    };
    let (mut window, _chats, channels) = Window::on(&scale, WINDOW, super::TURNS, 0, None);
    let (shown, others) = channels.split_last().expect("channels");
    // Drops the widgets of the channel that is shown with those that are kept.
    let freed = |window: &mut Window| {
        crate::test_heap::start();
        let before = crate::test_heap::live();
        window.cache = None;
        let freed = before - crate::test_heap::live();
        crate::test_heap::stop();
        freed as f64 / f64::from(1u32 << 20)
    };
    window.open(*shown);
    freed(&mut window);
    window.measure();
    let alone = freed(&mut window);
    println!("the channel shown: {alone:.2} MiB");
    for count in [1, 4, others.len()] {
        for channel in &others[..count] {
            window.open(*channel);
        }
        window.open(*shown);
        let kept = freed(&mut window) - alone;
        println!(
            "{count} others: {kept:.2} MiB, {:.2} each",
            kept / count as f64
        );
    }
}

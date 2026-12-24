//! The desktop's primary selection in a page, run for real: selecting sets
//! it, and a middle click pastes it.
//!
//! It needs the CEF runtime the build linked, and no display.

#[allow(dead_code, reason = "each test uses part of the shared support")]
mod support;

use std::time::Duration;

use cagents_browser::protocol::{Event, Modifiers, MouseButton, Pointer, Request};
use support::{Host, PANE};

/// A word to select over a field that says what it holds, emptied by a click.
const FIELD: &str = "<title>field</title><style>* { margin: 0; font-size: 40px }\
    p { height: 100px } textarea { width: 390px; height: 150px }</style>\
    <p>selected</p><textarea></textarea><script>\
    const field = document.querySelector('textarea');\
    field.addEventListener('mousedown', () => { field.value = ''; });\
    field.addEventListener('input',\
      () => { document.title = `holds ${field.value}`; });\
    </script>";

/// A field that says when it has focus, and what a paste into it brought.
const PASTED: &str = "<title>field</title><style>* { margin: 0; font-size: 40px }\
    textarea { width: 390px; height: 150px }</style><textarea></textarea><script>\
    const field = document.querySelector('textarea');\
    field.addEventListener('focus', () => { document.title = 'focused'; });\
    field.addEventListener('paste', (event) => {\
      document.title = `heard ${event.clipboardData.getData('text/plain')}`;\
    });\
    </script>";

/// A link, and how long after a middle click on it the next press came.
const LINK: &str = "<title>link</title><style>* { margin: 0; font-size: 80px }</style>\
    <a href='/other'>a link to it</a><script>\
    let clicked = 0;\
    let clicks = 0;\
    addEventListener('mouseup', (event) => {\
      if (event.button === 1) clicked = performance.now();\
    });\
    addEventListener('mousedown', (event) => {\
      if (event.button === 2 && clicked)\
        document.title = `click ${++clicks} after ${Math.round(performance.now() - clicked)}`;\
    });\
    </script>";

fn click(host: &Host, x: f32, y: f32, button: MouseButton) {
    for action in [
        Pointer::Move,
        Pointer::Press { button },
        Pointer::Release { button },
    ] {
        host.send(Request::Pointer {
            pane: PANE,
            x,
            y,
            action,
        });
    }
}

/// Chromium drops clicks until it has drawn the page, so each is tried until
/// it is heard.
fn until_heard<T>(host: &Host, act: impl Fn(), wanted: impl Fn(&Event) -> Option<T>) -> T {
    (0..30)
        .find_map(|_| {
            act();
            host.within(Duration::from_secs(1), &wanted)
        })
        .expect("the page heard no click")
}

#[test]
fn selected_text_is_the_primary_selection_and_a_middle_click_pastes_it() {
    let base = support::serve(|_| FIELD.into());
    let host = Host::start("primary-selection");
    host.open(base, None);
    host.send(Request::SetFocus {
        pane: PANE,
        focused: true,
    });
    let selected = until_heard(
        &host,
        || {
            click(&host, 60.0, 25.0, MouseButton::Left);
            click(&host, 60.0, 25.0, MouseButton::Left);
        },
        |event| match event {
            Event::ClipboardWrite {
                text,
                primary: true,
                ..
            } => Some(text.clone()),
            _ => None,
        },
    );
    assert_eq!(selected.trim(), "selected");

    // Typed before the text is in, it belongs after it. The page has a moment
    // to begin its paste, which a busy computer can miss.
    let mut held = Vec::new();
    for _ in 0..5 {
        click(&host, 100.0, 150.0, MouseButton::Middle);
        for pressed in [true, false] {
            host.send(Request::Key {
                pane: PANE,
                pressed,
                key: "x".into(),
                code: "KeyX".into(),
                location: Default::default(),
                modifiers: Default::default(),
                repeat: false,
            });
        }
        let text = host.within(Duration::from_secs(5), |event| match event {
            Event::ClipboardRead { id, primary, .. } => {
                assert!(primary, "it asked for the clipboard");
                host.send(Request::Paste {
                    pane: PANE,
                    id: *id,
                    text: Some("from elsewhere".into()),
                });
                None
            }
            Event::Title {
                title: Some(title), ..
            } if title.contains("elsewhere") && title.contains('x') => Some(title.clone()),
            _ => None,
        });
        if text.as_deref() == Some("holds from elsewherex") {
            return;
        }
        held.push(text);
    }
    panic!("the key never landed after the pasted text: {held:?}");
}

/// A paste key is a paste the page hears of, with the system's text, also once
/// a click has moved the focus: an editor formats or refuses it there.
#[test]
fn a_paste_key_after_a_click_is_a_paste_the_page_hears() {
    let base = support::serve(|_| PASTED.into());
    let host = Host::start("paste-key");
    host.open(base, None);
    host.send(Request::SetFocus {
        pane: PANE,
        focused: true,
    });
    until_heard(
        &host,
        || click(&host, 100.0, 50.0, MouseButton::Left),
        |event| match event {
            Event::Title {
                title: Some(title), ..
            } if title == "focused" => Some(()),
            _ => None,
        },
    );
    for pressed in [true, false] {
        host.send(Request::Key {
            pane: PANE,
            pressed,
            key: "v".into(),
            code: "KeyV".into(),
            location: Default::default(),
            modifiers: Modifiers {
                control: pressed,
                ..Default::default()
            },
            repeat: false,
        });
    }
    let heard = host.within(Duration::from_secs(5), |event| match event {
        Event::ClipboardRead { id, primary, .. } => {
            assert!(!primary, "it asked for the primary selection");
            host.send(Request::Paste {
                pane: PANE,
                id: *id,
                text: Some("from elsewhere".into()),
            });
            None
        }
        Event::Title {
            title: Some(title), ..
        } if title.starts_with("heard") => Some(title.clone()),
        _ => None,
    });
    assert_eq!(heard.as_deref(), Some("heard from elsewhere"));
}

/// Input after a middle click waits for its paste, but not where there is
/// none: opening links one after another must not stutter.
#[test]
fn what_follows_a_middle_click_on_a_link_is_not_kept_waiting() {
    let base = support::serve(|_| LINK.into());
    let host = Host::start("middle-click");
    host.open(base, None);
    // The fastest of a few: a busy computer is slow by itself, but a wait
    // that has to run out slows every one.
    let fastest = (0..5)
        .map(|_| {
            until_heard(
                &host,
                || {
                    click(&host, 60.0, 40.0, MouseButton::Middle);
                    click(&host, 60.0, 40.0, MouseButton::Right);
                },
                |event| match event {
                    Event::Title {
                        title: Some(title), ..
                    } => title.split_once(" after ")?.1.parse::<u32>().ok(),
                    Event::ClipboardRead { id, .. } => {
                        host.send(Request::Paste {
                            pane: PANE,
                            id: *id,
                            text: None,
                        });
                        None
                    }
                    _ => None,
                },
            )
        })
        .min()
        .unwrap();
    assert!(fastest < 200, "it waited {fastest} ms");
}

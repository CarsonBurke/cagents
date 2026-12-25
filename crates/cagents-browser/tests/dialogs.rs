//! The dialogs a page opens, run for real: the person's answer reaches the
//! page that waits on it, and a page left alone, or an agent's, goes on.
//!
//! It needs the CEF runtime the build linked, and no display.

#[allow(dead_code, reason = "each test uses part of the shared support")]
mod support;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use cagents_browser::{
    agent,
    protocol::{Dialog, DialogKind, Event, MouseButton, Pointer, Request},
};
use support::{Host, PANE};

/// Asks twice, then says what it was told; a third question comes later.
const ASKS: &str = "<title>asking</title><script>\
    setTimeout(() => {\
      const sure = confirm('Delete 3 lists?');\
      const name = prompt('Name it', 'Untitled');\
      document.title = `${sure} ${name}`;\
      setTimeout(() => { document.title = `then ${confirm('Really?')}`; }, 100);\
    }, 0);\
    </script>";

/// Minds being left once the person has clicked it.
const UNSAVED: &str = "<title>saved</title><p>Notes</p><script>\
    addEventListener('click', () => { document.title = 'unsaved'; });\
    addEventListener('beforeunload', event => event.preventDefault());\
    </script>";

fn dialog(host: &Host) -> Dialog {
    host.until(|event| match event {
        Event::Dialog {
            pane,
            dialog: Some(dialog),
        } => {
            assert_eq!(*pane, PANE);
            Some(dialog.clone())
        }
        _ => None,
    })
}

fn answer(host: &Host, dialog: &Dialog, accept: bool, text: Option<&str>, silence: bool) {
    host.send(Request::AnswerDialog {
        pane: PANE,
        id: dialog.id,
        accept,
        text: text.map(str::to_owned),
        silence,
    });
}

fn titled(event: &Event, wanted: &str) -> Option<()> {
    matches!(event, Event::Title { title: Some(title), .. } if title == wanted).then_some(())
}

#[test]
fn the_persons_answers_reach_the_page() {
    let base = support::serve(|_| ASKS.into());
    let host = Host::start("dialogs");
    host.open(base.clone(), None);
    let sure = dialog(&host);
    assert_eq!(sure.kind, DialogKind::Confirm);
    assert_eq!(sure.message, "Delete 3 lists?");
    assert_eq!(sure.origin.as_deref(), Some(base.trim_end_matches('/')));
    assert!(!sure.again);
    answer(&host, &sure, true, None, false);
    let name = dialog(&host);
    assert_eq!(
        name.kind,
        DialogKind::Prompt {
            text: "Untitled".into()
        }
    );
    assert!(name.again);
    // The first one's answer, said again, isn't this one's.
    answer(&host, &sure, true, Some("wrong"), false);
    answer(&host, &name, true, Some("Groceries"), false);
    host.until(|event| titled(event, "true Groceries"));
    let really = dialog(&host);
    answer(&host, &really, false, None, false);
    host.until(|event| titled(event, "then false"));
}

#[test]
fn a_silenced_page_asks_no_more_until_it_loads_again() {
    let base = support::serve(|_| ASKS.into());
    let host = Host::start("silence");
    host.open(base, None);
    answer(&host, &dialog(&host), true, None, false);
    answer(&host, &dialog(&host), false, None, true);
    host.until(|event| {
        assert!(
            !matches!(
                event,
                Event::Dialog {
                    dialog: Some(_),
                    ..
                }
            ),
            "it asked again"
        );
        titled(event, "then false")
    });
    host.send(Request::Reload {
        pane: PANE,
        fresh: false,
        past_cache: false,
    });
    assert!(!dialog(&host).again);
}

/// Clicks the page until it says it heard: Chromium drops clicks until it has
/// drawn the page.
fn touch_the_page(host: &Host) {
    let clicked = (0..30).any(|_| {
        for action in [
            Pointer::Move,
            Pointer::Press {
                button: MouseButton::Left,
            },
            Pointer::Release {
                button: MouseButton::Left,
            },
        ] {
            host.send(Request::Pointer {
                pane: PANE,
                x: 100.0,
                y: 100.0,
                action,
            });
        }
        host.within(Duration::from_secs(1), |event| titled(event, "unsaved"))
            .is_some()
    });
    assert!(clicked, "the page heard no click");
}

#[test]
fn leaving_a_page_that_minds_waits_for_the_person() {
    let base = support::serve(|path| match path {
        "/next" => "<title>next</title>".into(),
        _ => UNSAVED.into(),
    });
    let host = Host::start("leave");
    // Only a pane with a profile of its own can pass to an agent.
    let profile = agent::Profile::new("leave-test").expect("a profile name");
    host.open(base.clone(), Some(profile));
    touch_the_page(&host);
    let go = || {
        host.send(Request::Navigate {
            pane: PANE,
            url: format!("{base}next"),
            fresh: false,
        });
    };
    go();
    let leave = dialog(&host);
    assert_eq!(leave.kind, DialogKind::Leave { reload: false });
    answer(&host, &leave, false, None, false);
    assert!(
        host.within(Duration::from_secs(1), |event| titled(event, "next"))
            .is_none(),
        "it left"
    );
    // Nor does it leave when the page passes to an agent before the person
    // has answered.
    go();
    let leave = dialog(&host);
    let drive = |driven| host.send(Request::SetDriven { pane: PANE, driven });
    drive(true);
    host.until(|event| matches!(event, Event::Dialog { dialog: None, .. }).then_some(()));
    answer(&host, &leave, true, None, false);
    drive(false);
    assert!(
        host.within(Duration::from_secs(1), |event| titled(event, "next"))
            .is_none(),
        "it left"
    );
    go();
    let leave = dialog(&host);
    assert!(!leave.again, "it has asked nothing of its own");
    answer(&host, &leave, true, None, false);
    host.until(|event| titled(event, "next"));
}

#[test]
fn going_elsewhere_refuses_the_dialog_a_page_waits_on() {
    let base = support::serve(|path| match path {
        "/next" => "<title>next</title>".into(),
        _ => "<title>asking</title><script>setTimeout(() => alert('Hello'), 0)</script>".into(),
    });
    let host = Host::start("dialog-navigate");
    host.open(base.clone(), None);
    dialog(&host);
    host.send(Request::Navigate {
        pane: PANE,
        url: format!("{base}next"),
        fresh: false,
    });
    host.until(|event| matches!(event, Event::Dialog { dialog: None, .. }).then_some(()));
    host.until(|event| titled(event, "next"));
}

#[test]
fn an_untouched_prompt_gives_back_all_it_offered() {
    let base = support::serve(|_| {
        "<title>asking</title><script>\
         setTimeout(() => {\
           const text = prompt('Edit it', 'x'.repeat(20000));\
           document.title = `${text?.length}`;\
         }, 0);\
         </script>"
            .into()
    });
    let host = Host::start("long-prompt");
    host.open(base, None);
    let asked = dialog(&host);
    let DialogKind::Prompt { text } = &asked.kind else {
        panic!("{asked:?}");
    };
    assert!(text.len() < 20_000, "it was cut to fit a message");
    answer(&host, &asked, true, None, false);
    host.until(|event| titled(event, "20000"));
}

#[test]
fn an_embedded_page_is_named_with_the_one_around_it() {
    let base = support::serve(|path| match path {
        "/embedded" => "<script>\
             setTimeout(() => parent.postMessage(`${confirm('Win a prize?')}`, '*'), 0);\
             </script>"
            .into(),
        _ => "<title>around</title><script>\
             addEventListener('message', ({ data }) => { document.title = data; });\
             const frame = document.createElement('iframe');\
             frame.src = `//localhost:${location.port}/embedded`;\
             document.documentElement.append(frame);\
             </script>"
            .into(),
    });
    let host = Host::start("embedded-dialog");
    host.open(base.clone(), None);
    let around = base.trim_end_matches('/');
    let asked = dialog(&host);
    assert_eq!(asked.origin, Some(around.replace("127.0.0.1", "localhost")));
    assert_eq!(asked.embedder.as_deref(), Some(around));
    answer(&host, &asked, true, None, false);
    host.until(|event| titled(event, "true"));
}

#[test]
fn another_frames_dialog_waits_for_the_one_shown() {
    let base = support::serve(|path| match path {
        // Runs in a process of its own, so it goes on while the page around
        // it waits.
        "/embedded" => "<script>\
             addEventListener('message', () => setTimeout(() => {\
               parent.postMessage(`${confirm('Win a prize?')}`, '*');\
             }, 300));\
             parent.postMessage('ready', '*');\
             </script>"
            .into(),
        _ => "<title>around</title><script>\
             let sure;\
             addEventListener('message', ({ data, source }) => {\
               if (data === 'ready') {\
                 source.postMessage('ask', '*');\
                 setTimeout(() => { sure = confirm('Delete 3 lists?'); }, 100);\
               } else {\
                 document.title = `${sure} ${data}`;\
               }\
             });\
             const frame = document.createElement('iframe');\
             frame.src = `//localhost:${location.port}/embedded`;\
             document.documentElement.append(frame);\
             </script>"
            .into(),
    });
    let host = Host::start("two-dialogs");
    host.open(base, None);
    let asked = dialog(&host);
    assert_eq!(asked.message, "Delete 3 lists?");
    let other = host.within(Duration::from_secs(2), |event| match event {
        Event::Dialog { dialog, .. } => Some(dialog.clone()),
        _ => None,
    });
    assert_eq!(other, None, "the one shown went, or another took its place");
    answer(&host, &asked, true, None, false);
    let prize = dialog(&host);
    assert_eq!(prize.message, "Win a prize?");
    assert!(prize.again);
    answer(&host, &prize, false, None, false);
    host.until(|event| titled(event, "true false"));
}

/// Chromium leaves a page that takes half a second to say whether it minds,
/// but waits for a person it has asked, whatever another frame does.
#[test]
fn another_frames_dialog_doesnt_leave_the_page_unasked() {
    // Asked of the frame by way of the server: a message the page sends it
    // before the question goes only once that is answered.
    let asked = Arc::new(AtomicBool::new(false));
    let ask = Arc::clone(&asked);
    let base = support::serve(move |path| match path {
        "/next" => "<title>next</title>".into(),
        "/ask" => ask.load(Ordering::SeqCst).to_string(),
        "/embedded" => "<script>\
             const wait = setInterval(async () => {\
               if (await (await fetch('/ask')).text() !== 'true') return;\
               clearInterval(wait);\
               alert('Win a prize');\
             }, 200);\
             parent.postMessage('ready', '*');\
             </script>"
            .into(),
        _ => "<title>saved</title><p>Notes</p><script>\
             const frame = document.createElement('iframe');\
             frame.style = 'position: fixed; bottom: 0; width: 20px; height: 20px';\
             frame.src = `//localhost:${location.port}/embedded`;\
             addEventListener('message', () => addEventListener('click', () => {\
               document.title = 'unsaved';\
             }));\
             addEventListener('beforeunload', event => event.preventDefault());\
             document.documentElement.append(frame);\
             </script>"
            .into(),
    });
    let host = Host::start("leave-two-dialogs");
    host.open(base.clone(), None);
    touch_the_page(&host);
    host.send(Request::Navigate {
        pane: PANE,
        url: format!("{base}next"),
        fresh: false,
    });
    let leave = dialog(&host);
    assert_eq!(leave.kind, DialogKind::Leave { reload: false });
    let stays = |time| {
        let left = host.within(time, |event| titled(event, "next"));
        assert!(left.is_none(), "it left");
    };
    asked.store(true, Ordering::SeqCst);
    stays(Duration::from_secs(2));
    answer(&host, &leave, false, None, false);
    let prize = dialog(&host);
    assert_eq!(prize.message, "Win a prize");
    answer(&host, &prize, true, None, false);
    stays(Duration::from_secs(1));
}

#[test]
fn the_question_before_leaving_goes_before_another_frames_dialog() {
    let base = support::serve(|path| match path {
        "/next" => "<title>next</title>".into(),
        "/embedded" => "<script>\
             addEventListener('message', () => setTimeout(() => {\
               parent.postMessage('asking', '*');\
               setTimeout(() => alert('Win a prize'), 100);\
             }, 300));\
             parent.postMessage('ready', '*');\
             </script>"
            .into(),
        // Goes on by itself while the frame's alert is up.
        _ => "<title>saved</title><p>Notes</p><script>\
             const frame = document.createElement('iframe');\
             frame.style = 'position: fixed; bottom: 0; width: 20px; height: 20px';\
             frame.src = `//localhost:${location.port}/embedded`;\
             addEventListener('message', ({ data }) => {\
               if (data === 'asking') {\
                 setTimeout(() => { location = '/next'; }, 300);\
                 return;\
               }\
               addEventListener('click', () => {\
                 document.title = 'unsaved';\
                 frame.contentWindow.postMessage('ask', '*');\
               }, { once: true });\
             });\
             addEventListener('beforeunload', event => event.preventDefault());\
             document.documentElement.append(frame);\
             </script>"
            .into(),
    });
    let host = Host::start("leave-first");
    host.open(base, None);
    touch_the_page(&host);
    let prize = dialog(&host);
    assert_eq!(prize.message, "Win a prize");
    let leave = dialog(&host);
    assert_eq!(leave.kind, DialogKind::Leave { reload: false });
    let stays = || {
        let left = host.within(Duration::from_secs(1), |event| titled(event, "next"));
        assert!(left.is_none(), "it left");
    };
    stays();
    answer(&host, &leave, false, None, false);
    let again = dialog(&host);
    assert_ne!(again.id, prize.id);
    assert_eq!(
        Dialog {
            id: prize.id,
            ..again.clone()
        },
        prize
    );
    answer(&host, &again, true, None, false);
    stays();
}

#[test]
fn a_page_being_left_asks_nothing_more() {
    let base = support::serve(|path| match path {
        "/next" => "<title>next</title>".into(),
        _ => "<title>asking</title><script>\
             setTimeout(() => { if (!confirm('Go on?')) alert('Cancelled'); }, 0);\
             </script>"
            .into(),
    });
    let host = Host::start("dialog-leaving");
    host.open(base.clone(), None);
    dialog(&host);
    host.send(Request::Navigate {
        pane: PANE,
        url: format!("{base}next"),
        fresh: false,
    });
    host.until(|event| {
        assert!(
            !matches!(
                event,
                Event::Dialog {
                    dialog: Some(_),
                    ..
                }
            ),
            "it asked again"
        );
        titled(event, "next")
    });
}

#[test]
fn a_page_an_agent_drives_asks_the_person_nothing() {
    let base = support::serve(|_| ASKS.into());
    let host = Host::start("agent-dialogs");
    let profile = agent::Profile::new("dialogs-test").expect("a profile name");
    host.open_driven(base, profile);
    // Its agent isn't connected, so each is dismissed.
    host.until(|event| {
        assert!(!matches!(event, Event::Dialog { .. }), "{event:?}");
        titled(event, "then false")
    });
}

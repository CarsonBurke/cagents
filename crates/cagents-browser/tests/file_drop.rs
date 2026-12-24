//! Files dropped on a page from outside its pane, run for real: a page that
//! takes them reads them, and one that doesn't stays.
//!
//! It needs the CEF runtime the build linked, and no display.

#[allow(dead_code, reason = "each test uses part of the shared support")]
mod support;

use std::time::Duration;

use cagents_browser::{
    agent,
    protocol::{Event, MouseButton, Pointer, Request},
};
use support::{Host, PANE};

/// Takes files in its upper half only, says what they hold, and asks before it
/// is left.
const PAGE: &str = "<title>page</title><style>* { margin: 0 }\
    div { height: 150px; background: silver }</style><div></div><script>\
    const zone = document.querySelector('div');\
    let drops = 0;\
    zone.addEventListener('dragover', (event) => event.preventDefault());\
    zone.addEventListener('drop', async (event) => {\
      event.preventDefault();\
      const files = [...event.dataTransfer.files];\
      const texts = await Promise.all(files.map((file) => file.text()));\
      drops += 1;\
      document.title = `${drops} ` +\
        files.map((file, i) => `${file.name}=${texts[i]}`).join(' ');\
    });\
    addEventListener('beforeunload', (event) => event.preventDefault());\
    </script>";

/// Shows where it takes files only while some are over it, a frame after it
/// hears of them, and takes text files only.
const HIDDEN_AREA: &str = "<title>page</title><style>* { margin: 0 }\
    div { height: 150px; background: silver }</style><div hidden></div><script>\
    const zone = document.querySelector('div');\
    document.addEventListener('dragenter', (event) => {\
      requestAnimationFrame(() => { zone.hidden = false; });\
      document.title = `over ${event.dataTransfer.types} ${event.dataTransfer.files.length}`;\
    });\
    document.addEventListener('dragleave', (event) => {\
      if (event.relatedTarget) return;\
      zone.hidden = true;\
      document.title = 'left';\
    });\
    zone.addEventListener('dragover', (event) => {\
      if (event.dataTransfer.items[0].type === 'text/plain') event.preventDefault();\
    });\
    zone.addEventListener('drop', (event) => {\
      event.preventDefault();\
      zone.hidden = true;\
      document.title = `dropped ${event.dataTransfer.files[0].name}`;\
    });\
    </script>";

fn drop_at(host: &Host, y: f32, paths: &[&std::path::Path]) {
    let paths: Vec<_> = paths.iter().map(|path| path.to_str().unwrap()).collect();
    host.send(Request::DropFiles {
        pane: PANE,
        x: 100.0,
        y,
        paths: paths.join("\0"),
    });
}

#[test]
fn a_page_reads_the_files_dropped_on_it_and_a_near_miss_leaves_it_there() {
    let files = tempfile::tempdir().unwrap();
    let (first, second) = (files.path().join("one.txt"), files.path().join("a b.html"));
    std::fs::write(&first, "first").unwrap();
    std::fs::write(&second, "<title>opened</title>").unwrap();
    let base = support::serve(|_| PAGE.into());
    let host = Host::start("file-drop");
    host.open(base, None);

    let title = |event: &Event| match event {
        Event::Title {
            title: Some(title), ..
        } if title != "page" => Some(title.clone()),
        _ => None,
    };
    // Chromium drops nothing until it has drawn the page.
    let taken = (0..30)
        .find_map(|_| {
            drop_at(&host, 50.0, &[&first, &second]);
            host.within(Duration::from_secs(1), title)
        })
        .expect("the page heard no drop");
    let held = "one.txt=first a b.html=<title>opened</title>";
    assert!(taken.ends_with(held), "{taken}");

    // Beside where the page takes them, Chromium would open the file, or ask
    // whether to leave a page that was used.
    for action in [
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
            y: 250.0,
            action,
        });
    }
    drop_at(&host, 250.0, &[&second]);
    let after = host.within(Duration::from_secs(2), |event| match event {
        Event::Address { url, .. } => Some(format!("{url:?}")),
        Event::Dialog { .. } => Some("it asked about leaving the page".into()),
        _ => title(event).filter(|title| title == "opened"),
    });
    assert_eq!(after, None, "the file replaced the page");
    drop_at(&host, 50.0, &[&first]);
    // The page can say its last title again after the stopped navigation.
    host.until(|event| title(event).filter(|title| title.ends_with(" one.txt=first")));
}

#[test]
fn a_page_hears_of_files_while_they_are_over_it() {
    let files = tempfile::tempdir().unwrap();
    let file = files.path().join("one.txt");
    std::fs::write(&file, "first").unwrap();
    let base = support::serve(|_| HIDDEN_AREA.into());
    let host = Host::start("file-hover");
    host.open(base, None);
    let titled = |wanted: &'static str| {
        move |event: &Event| {
            matches!(event, Event::Title { title: Some(title), .. } if title == wanted)
                .then_some(())
        }
    };
    let over = |at| host.send(Request::DragFiles { pane: PANE, at });
    // Chromium passes nothing on until it has drawn the page.
    (0..30)
        .find_map(|_| {
            over(None);
            over(Some((100.0, 50.0)));
            host.within(Duration::from_secs(1), titled("over Files 0"))
        })
        .expect("the page heard of no files");
    over(None);
    host.until(titled("left"));
    over(Some((100.0, 50.0)));
    host.until(titled("over Files 0"));
    drop_at(&host, 50.0, &[&file]);
    host.until(titled("dropped one.txt"));
    // A drop that comes before the page heard that files are over it.
    drop_at(&host, 50.0, &[&file]);
    host.until(titled("dropped one.txt"));
}

#[test]
fn an_agents_page_gets_no_files() {
    let files = tempfile::tempdir().unwrap();
    let file = files.path().join("one.txt");
    std::fs::write(&file, "first").unwrap();
    let base = support::serve(|_| PAGE.into());
    let host = Host::start("agent-file-drop");
    host.open(base, agent::Profile::new("bea"));
    host.until(|event| matches!(event, Event::Loading { loading: false, .. }).then_some(()));
    for _ in 0..3 {
        host.send(Request::DragFiles {
            pane: PANE,
            at: Some((100.0, 50.0)),
        });
        drop_at(&host, 50.0, &[&file]);
        let taken = host.within(Duration::from_secs(1), |event| match event {
            Event::Title {
                title: Some(title), ..
            } => title.contains("one.txt").then(|| title.clone()),
            _ => None,
        });
        assert_eq!(taken, None);
    }
}

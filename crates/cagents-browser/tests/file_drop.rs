//! Files dropped on a page from outside its pane, run for real: a page that
//! takes them reads them, and one that doesn't stays.
//!
//! It needs the CEF runtime the build linked, and no display.

#[allow(dead_code, reason = "each test uses part of the shared support")]
mod support;

use std::time::Duration;

use cagents_browser::{
    agent,
    protocol::{Event, Request},
};
use support::{Host, PANE};

/// Takes files in its upper half only, and says what they hold.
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

    // Beside where the page takes them, Chromium would open the file.
    drop_at(&host, 250.0, &[&second]);
    let after = host.within(Duration::from_secs(2), |event| match event {
        Event::Address { url, .. } => Some(format!("{url:?}")),
        _ => title(event).filter(|title| title == "opened"),
    });
    assert_eq!(after, None, "the file replaced the page");
    drop_at(&host, 50.0, &[&first]);
    // The page can say its last title again after the stopped navigation.
    host.until(|event| title(event).filter(|title| title.ends_with(" one.txt=first")));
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

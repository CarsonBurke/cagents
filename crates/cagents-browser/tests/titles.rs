//! The titles a pane reports as it goes from page to page, run for real.
//!
//! It needs the CEF runtime the build linked, and no display.

#[allow(dead_code, reason = "each test uses part of the shared support")]
mod support;

use cagents_browser::protocol::{Event, Request};
use std::time::Duration;
use support::{Host, PANE};

/// Every title reported until the pane has loaded.
fn loaded(host: &Host) -> Vec<Option<String>> {
    let mut titles = Vec::new();
    host.until(|event| match event {
        Event::Title { title, .. } => {
            titles.push(title.clone());
            None
        }
        Event::Loading { loading: false, .. } => Some(()),
        _ => None,
    });
    titles
}

/// Waits until the pane is at `url`, has loaded and is left with the title
/// `wanted`. The title can come after the page has loaded, and what is still
/// said of the page before comes ahead of the new address.
fn arrives(host: &Host, url: &str, wanted: Option<&str>) {
    let (mut there, mut loaded, mut last) = (false, false, None);
    let mut said = Vec::new();
    let arrived = host.within(Duration::from_secs(30), |event| {
        match event {
            Event::Address { url: address, .. } => there = address == url,
            Event::Loading { loading, .. } => loaded = !loading,
            Event::Document { .. } => {}
            Event::Title { title, .. } => {
                if let Some(title) = title {
                    assert!(
                        !title.contains("token") && !title.contains("127.0.0.1"),
                        "{title}"
                    );
                }
                last = Some(title.clone());
            }
            _ => return None,
        }
        said.push(format!("{event:?}"));
        let titled = last.as_ref().is_some_and(|last| last.as_deref() == wanted);
        (there && loaded && titled).then_some(())
    });
    assert!(
        arrived.is_some(),
        "{url} isn't left with {wanted:?}: {said:#?}"
    );
}

/// A page without a title is one the engine names by its address, which can
/// carry a token: neither that nor the last page's title is reported for it.
#[test]
fn each_page_reports_its_own_title_and_an_untitled_one_none() {
    let base = support::serve(|path| match path {
        "/" => "<title>First</title><p>one".into(),
        "/moves" => "<title>Moves</title><script>onload = () => {\
             history.pushState({}, '', '/moved?token=s'); document.title = 'Moved'; }</script>"
            .into(),
        _ => "<p>no title".into(),
    });
    let host = Host::start("titles");
    let untitled = format!("{base}untitled?token=s");
    let go = |url: &str| {
        host.send(Request::Navigate {
            pane: PANE,
            url: url.to_owned(),
            fresh: false,
        });
    };

    host.open(base.clone(), None);
    arrives(&host, &base, Some("First"));
    go(&untitled);
    arrives(&host, &untitled, None);
    host.send(Request::Back { pane: PANE });
    arrives(&host, &base, Some("First"));
    host.send(Request::Forward { pane: PANE });
    arrives(&host, &untitled, None);
    host.send(Request::Reload {
        pane: PANE,
        fresh: false,
        past_cache: false,
    });
    // An untitled page loaded again may say nothing: it still has none.
    let again = loaded(&host);
    assert!(again.iter().all(Option::is_none), "{again:?}");

    go(&base);
    arrives(&host, &base, Some("First"));
    host.send(Request::Reload {
        pane: PANE,
        fresh: false,
        past_cache: false,
    });
    let again = loaded(&host);
    assert!(
        again.iter().all(|title| title.as_deref() == Some("First")),
        "{again:?}"
    );

    go(&format!("{base}moves"));
    host.until(|event| match event {
        Event::Title {
            title: Some(title), ..
        } => {
            assert!(!title.contains("token"), "{title}");
            (title == "Moved").then_some(())
        }
        _ => None,
    });
}

/// A page that changes its title while another address loads still says so:
/// the person may stop the load and stay.
#[test]
fn a_page_keeps_its_title_while_another_loads() {
    let base = support::serve(|path| {
        if path == "/slow" {
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
        "<title>0</title><script>let n = 0; setInterval(() => document.title = ++n, 200)</script>"
            .into()
    });
    let host = Host::start("titles-pending");
    host.open(base.clone(), None);
    loaded(&host);
    host.send(Request::Navigate {
        pane: PANE,
        url: format!("{base}slow"),
        fresh: false,
    });
    host.until(|event| matches!(event, Event::Loading { loading: true, .. }).then_some(()));
    let mut changed = 0;
    host.until(|event| {
        if let Event::Title { title, .. } = event {
            assert!(title.is_some(), "the page lost its title");
            changed += 1;
        }
        (changed == 3).then_some(())
    });
}

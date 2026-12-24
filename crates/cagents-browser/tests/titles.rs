//! The titles a pane reports as it goes from page to page, run for real.
//!
//! It needs the CEF runtime the build linked, and no display.

#[allow(dead_code, reason = "each test uses part of the shared support")]
mod support;

use cagents_browser::protocol::{Event, Request};
use support::{Host, PANE};

/// Every title reported until the pane has loaded, the last of which its tab
/// is left with.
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
    let titled = |titles: Vec<Option<String>>, wanted: Option<&str>| {
        assert_eq!(
            titles.last().map(Option::as_deref),
            Some(wanted),
            "{titles:?}"
        );
        for title in titles.into_iter().flatten() {
            assert!(
                !title.contains("token") && !title.contains("127.0.0.1"),
                "{title}"
            );
        }
    };
    let go = |path: &str| {
        host.send(Request::Navigate {
            pane: PANE,
            url: format!("{base}{path}"),
            fresh: false,
        });
        loaded(&host)
    };

    host.open(base.clone(), None);
    titled(loaded(&host), Some("First"));
    titled(go("untitled?token=s"), None);
    host.send(Request::Back { pane: PANE });
    titled(loaded(&host), Some("First"));
    host.send(Request::Forward { pane: PANE });
    titled(loaded(&host), None);
    host.send(Request::Reload {
        pane: PANE,
        fresh: false,
        past_cache: false,
    });
    // An untitled page loaded again may say nothing: it still has none.
    let again = loaded(&host);
    assert!(again.iter().all(Option::is_none), "{again:?}");

    titled(go(""), Some("First"));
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

    host.send(Request::Navigate {
        pane: PANE,
        url: format!("{base}moves"),
        fresh: false,
    });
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

//! A second host started with the profile of one that runs, as a second
//! cagents window's is, run for real.
//!
//! It needs the CEF runtime the build linked, and no display.

#[allow(dead_code, reason = "each test uses part of the shared support")]
mod support;

use cagents_browser::protocol::{Event, PaneId};
use support::Host;

/// The second says that the profile is in use rather than that it failed,
/// and the first goes on serving its panes.
#[test]
fn a_second_host_says_that_the_profile_is_in_use() {
    let base = support::serve(|path| format!("<title>{path}</title>"));
    let first = Host::start("second-host");
    let shows = |pane: PaneId, path: &str| {
        first.open_in(pane, format!("{base}{path}"), None);
        let title = format!("/{path}");
        first.until(|event| {
            matches!(event, Event::Title { title: Some(shown), .. } if *shown == title)
                .then_some(())
        });
    };
    shows(PaneId(1), "before");

    let second = first.start_beside();
    let said = second.until(|event| match event {
        Event::ProfileInUse => Some(Ok(())),
        Event::Ready { .. } | Event::Failed { .. } => Some(Err(format!("{event:?}"))),
        _ => None,
    });
    assert_eq!(said, Ok(()));

    shows(PaneId(2), "after");
}

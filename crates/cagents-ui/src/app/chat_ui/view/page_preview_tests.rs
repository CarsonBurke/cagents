//! A page's preview on its card, in the actual transcript view.

use super::figure_tests::{redraw, texts};
use super::*;

/// The step an agent's `cagents artifact show` leaves, as a transcript
/// reads it back.
pub(super) fn shown_page(id: uuid::Uuid) -> chat::Item {
    let shown = crate::artifact::Shown {
        id,
        title: "Bundle size after the split".into(),
        path: format!("/var/tmp/artifacts/{id}.html").into(),
        bytes: 1307,
    };
    chat::Item {
        id: format!("show-report-{id}"),
        role: chat::Role::Assistant,
        content: ItemContent::Command {
            label: String::new(),
            command: "cagents artifact show bundle-report.html".into(),
            working_directory: "/project".into(),
            action: chat::CommandAction::Run,
            status: chat::ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: Some(20),
            output: crate::artifact::shown_lines(&shown),
        },
        started_at: None,
        at: None,
    }
}

#[test]
fn a_page_card_asks_for_its_preview_and_says_why_none_could_be_drawn() {
    let id = uuid::Uuid::from_u128(0x7398);
    let (mut runtime, _handle) = prepared_runtime_for_test(&[shown_page(id)]);
    let mut tree = None;
    let before = texts(&runtime, &mut tree);
    assert!(
        before
            .iter()
            .any(|text| text == "Bundle size after the split"),
        "the card shows the page's title: {before:?}"
    );
    let dark = redraw(&runtime)
        .into_iter()
        .find_map(|message| match message {
            Message::ChatUi(Action::LoadPagePreview(_, asked, dark)) if asked == id => Some(dark),
            _ => None,
        })
        .expect("the card on screen asked for its preview");
    assert!(runtime.page_previews.begin_for_test(id, dark));
    let reason = "The page took longer than 10 seconds to draw";
    drop(page_previews::complete(
        &mut runtime,
        id,
        dark,
        page_previews::Outcome::Failed(reason.into()),
    ));
    // The row was drawn before, so this also shows that a preview's arrival
    // draws its card again.
    let after = texts(&runtime, &mut tree);
    assert!(
        after
            .iter()
            .any(|text| *text == format!("No preview: {reason}")),
        "{after:?}"
    );
    assert!(
        !redraw(&runtime)
            .into_iter()
            .any(|message| matches!(message, Message::ChatUi(Action::LoadPagePreview(..)))),
        "a page that failed isn't asked for again"
    );
}

#[test]
fn one_preview_arrival_rebuilds_only_its_card_in_parent_and_child_transcripts() {
    let ids = [11, 12, 13].map(uuid::Uuid::from_u128);
    let pages = ids.map(shown_page);
    for child in [false, true] {
        let (mut runtime, handle) = prepared_runtime_for_test(if child { &[] } else { &pages });
        if child {
            let mut snapshot = (*handle.snapshot()).clone();
            snapshot.subagents.push(chat::Subagent {
                id: "scout".into(),
                kind: "Explore".into(),
                description: "Scout".into(),
                status: chat::ToolStatus::Succeeded,
                model: None,
                waiting: false,
                detail: String::new(),
                background: false,
                items: pages.iter().cloned().map(Arc::new).collect(),
            });
            handle.replace_snapshot_for_test(snapshot);
            runtime.refresh();
            runtime.select_subagent(Some("scout".into()));
            preparation::drain_fixture(&mut runtime);
        }
        let dark = cosmic::theme::is_dark();
        let mut tree = None;
        let before = texts(&runtime, &mut tree);
        assert_eq!(
            before
                .iter()
                .filter(|text| *text == "Bundle size after the split")
                .count(),
            pages.len(),
            "{before:?}"
        );
        assert!(runtime.page_previews.begin_for_test(ids[1], dark));
        drop(page_previews::complete(
            &mut runtime,
            ids[1],
            dark,
            page_previews::Outcome::Ready {
                handle: iced::widget::image::Handle::from_rgba(20, 10, vec![0xff; 800]),
                size: (20, 10),
            },
        ));
        let built = PAGE_CARD_VIEWS.with(std::cell::Cell::get);
        texts(&runtime, &mut tree);
        assert_eq!(
            PAGE_CARD_VIEWS.with(std::cell::Cell::get) - built,
            1,
            "child={child}"
        );
    }
}

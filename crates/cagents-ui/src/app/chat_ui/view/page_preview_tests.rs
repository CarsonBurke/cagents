//! A page's preview on its card, in the actual transcript view.

use super::figure_tests::{redraw, texts};
use super::*;

/// The step an agent's `cagents artifact show` leaves, as a transcript
/// reads it back.
fn shown_page(id: uuid::Uuid) -> chat::Item {
    let shown = crate::artifact::Shown {
        id,
        title: "Bundle size after the split".into(),
        path: format!("/var/tmp/artifacts/{id}.html").into(),
        bytes: 1307,
    };
    chat::Item {
        id: "show-report".into(),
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

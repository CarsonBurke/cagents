//! A page's preview on its card, in the actual transcript view.

use super::figure_tests::{app_elsewhere, back_on_the_primary, redraw, texts};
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

/// A card in a device's window asks for its picture as one on this computer
/// does, naming the copy the device keeps.
#[test]
fn a_page_card_in_a_devices_window_asks_for_the_devices_page() {
    if !crate::app::chat_ui::tests::test_on_fixture_device(
        "app::chat_ui::view::page_preview_tests::a_page_card_in_a_devices_window_asks_for_the_devices_page",
    ) {
        return;
    }
    let id = uuid::Uuid::from_u128(0x7399);
    let (runtime, _handle) = prepared_runtime_for_test(&[shown_page(id)]);
    let mut tree = None;
    drop(texts(&runtime, &mut tree));
    let dark = redraw(&runtime)
        .into_iter()
        .find_map(|message| match message {
            Message::ChatUi(Action::LoadPagePreview(_, asked, dark)) if asked == id => Some(dark),
            _ => None,
        })
        .expect("the card on screen asked for its preview");
    let interest = runtime.page_previews.interest(id, dark);
    assert!(interest.in_view());
    let page = interest.on_device().expect("the device keeps the page");
    assert_eq!(page.device, "fixture");
    assert_eq!(
        page.path,
        std::path::Path::new(&format!("/var/tmp/artifacts/{id}.html"))
    );
}

/// A page card in a pane on another device says why it has no preview,
/// and isn't asked for again.
#[test]
fn a_page_elsewhere_says_why_it_has_no_preview() {
    let id = uuid::Uuid::from_u128(0x5592);
    let (mut runtime, _handle) = prepared_runtime_for_test(&[shown_page(id)]);
    let mut tree = None;
    drop(texts(&runtime, &mut tree));
    let dark = redraw(&runtime)
        .into_iter()
        .find_map(|message| match message {
            Message::ChatUi(Action::LoadPagePreview(_, asked, dark)) if asked == id => Some(dark),
            _ => None,
        })
        .expect("the card on screen asked for its preview");
    drop(page_previews::refuse(
        &mut runtime,
        id,
        dark,
        &crate::app::chat_ui::page_elsewhere("another computer"),
    ));
    let after = texts(&runtime, &mut tree);
    assert!(
        after.iter().any(|text| *text
            == format!(
                "No preview: {}",
                crate::app::chat_ui::page_elsewhere("another computer")
            )),
        "{after:?}"
    );
    assert!(
        !redraw(&runtime)
            .into_iter()
            .any(|message| matches!(message, Message::ChatUi(Action::LoadPagePreview(..)))),
    );
}

/// A page card in a pane on another device, asked for through the window
/// as the card asks, says why it has no preview, and its page can't be
/// opened from this computer's copy. Once the pane is found to be the
/// primary's, the card asks for its preview again.
#[test]
fn a_page_elsewhere_is_refused_through_the_window_until_it_is_the_primarys() {
    let id = uuid::Uuid::from_u128(0x7724);
    let (runtime, _handle) = prepared_runtime_for_test(&[shown_page(id)]);
    let (mut app, target) = app_elsewhere(runtime);
    let mut tree = None;
    drop(texts(app.chat_runtime(target).unwrap(), &mut tree));
    let asked = |app: &crate::app::Cagents| {
        redraw(app.chat_runtime(target).unwrap())
            .into_iter()
            .find_map(|message| match message {
                Message::ChatUi(Action::LoadPagePreview(_, asked, dark)) if asked == id => {
                    Some(dark)
                }
                _ => None,
            })
    };
    let dark = asked(&app).expect("the card on screen asked for its preview");
    assert_eq!(
        app.handle_chat_action(Action::LoadPagePreview(target, id, dark))
            .units(),
        0
    );
    let refused = format!(
        "No preview: {}",
        crate::app::chat_ui::page_elsewhere("another computer")
    );
    let shown = texts(app.chat_runtime(target).unwrap(), &mut tree);
    assert!(shown.contains(&refused), "{shown:?}");
    assert_eq!(asked(&app), None);

    let page = crate::artifact::Shown {
        id,
        title: "Bundle size after the split".into(),
        path: format!("/var/tmp/artifacts/{id}.html").into(),
        bytes: 1307,
    };
    drop(app.handle_chat_action(Action::OpenArtifact(target, page)));
    assert_eq!(
        app.status.as_ref().map(|notice| notice.message.as_str()),
        Some(
            crate::app::device_refusals::elsewhere_notice(crate::app::device_keys::away()).as_str()
        )
    );

    back_on_the_primary(&mut app, target);
    let shown = texts(app.chat_runtime(target).unwrap(), &mut tree);
    assert!(!shown.contains(&refused), "{shown:?}");
    assert_eq!(
        asked(&app),
        Some(dark),
        "the card asks for its preview again"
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

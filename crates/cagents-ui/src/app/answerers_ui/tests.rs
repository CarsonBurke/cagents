use super::*;
use crate::app::tests::context_inspector_test_app;

const DESK: uuid::Uuid = uuid::Uuid::from_u128(1);
const NUC: uuid::Uuid = uuid::Uuid::from_u128(2);

fn computer(peer: uuid::Uuid) -> Answerer {
    Answerer {
        peer,
        computer: if peer == DESK { "desk" } else { "nuc" }.into(),
        automations: vec!["Permission reviewer".into()],
    }
}

/// A window that shows Settings, Chats.
fn window() -> Cagents {
    let mut app = context_inspector_test_app(false);
    app.workspace.resize_viewport(1200.0);
    app.settings_ui.category = SettingsCategory::NativeChat;
    drop(app.update(Message::Sidebar(SidebarAction::OpenSettings)));
    assert!(app.settings_visible());
    app
}

fn asked(app: &Cagents) -> Option<Answering> {
    let pending = app.settings_ui.answerers.pending.as_ref();
    pending.map(|(request, _)| request.clone())
}

fn answer(app: &mut Cagents, result: Result<Vec<Answerer>, Unanswered>) {
    let number = app.settings_ui.answerers.number;
    let answered = Action::Answered { number, result };
    drop(app.update(Message::Answerers(answered)));
}

fn stop(app: &mut Cagents, peer: uuid::Uuid) {
    let ask = Action::Ask(Answering::Stop { peer });
    drop(app.update(Message::Answerers(ask)));
}

fn shown(app: &Cagents) -> Vec<(uuid::Uuid, Answers)> {
    match app.answerers() {
        Answerers::Known(known) => {
            let known = known.into_iter();
            known
                .map(|(computer, stands)| (computer.peer, stands))
                .collect()
        }
        _ => Vec::new(),
    }
}

fn unreached() -> Unanswered {
    Unanswered::Unreached("gone".into())
}

const YES: Answers = Answers::Yes { waits: false };
const WAITS: Answers = Answers::Yes { waits: true };

#[test]
fn a_computer_stopped_stays_listed_as_stopped_until_the_page_is_left() {
    let mut app = window();
    assert_eq!(asked(&app), Some(Answering::Read));
    answer(&mut app, Ok(vec![computer(DESK), computer(NUC)]));
    assert_eq!(shown(&app), [(DESK, YES), (NUC, YES)]);

    stop(&mut app, DESK);
    assert_eq!(asked(&app), Some(Answering::Stop { peer: DESK }));
    assert_eq!(shown(&app), [(DESK, WAITS), (NUC, WAITS)]);
    // One at a time.
    stop(&mut app, NUC);
    assert_eq!(asked(&app), Some(Answering::Stop { peer: DESK }));
    answer(&mut app, Ok(vec![computer(NUC)]));
    assert_eq!(shown(&app), [(DESK, Answers::Stopped), (NUC, YES)]);
    stop(&mut app, DESK);
    assert_eq!(asked(&app), None);

    drop(app.update(Message::SelectSettingsCategory(
        SettingsCategory::Appearance,
    )));
    drop(app.update(Message::SelectSettingsCategory(
        SettingsCategory::NativeChat,
    )));
    answer(&mut app, Ok(vec![computer(NUC)]));
    assert_eq!(shown(&app), [(NUC, YES)]);
}

#[test]
fn a_stop_nobody_confirmed_is_read_again_and_never_called_done() {
    let mut app = window();
    answer(&mut app, Ok(vec![computer(DESK)]));
    stop(&mut app, DESK);
    answer(&mut app, Err(unreached()));
    assert_eq!(asked(&app), Some(Answering::Read));
    answer(&mut app, Ok(vec![computer(DESK)]));
    assert_eq!(shown(&app), [(DESK, Answers::NotStopped)]);

    // This time it was, and only its reply was lost.
    stop(&mut app, DESK);
    answer(&mut app, Err(unreached()));
    answer(&mut app, Ok(Vec::new()));
    assert_eq!(shown(&app), [(DESK, Answers::Stopped)]);
}

#[test]
fn leaving_the_page_takes_no_stop_back() {
    let mut app = window();
    answer(&mut app, Ok(vec![computer(DESK)]));
    stop(&mut app, DESK);
    let cancel = app
        .settings_ui
        .answerers
        .pending
        .as_ref()
        .unwrap()
        .1
        .clone();
    drop(app.update(Message::SelectSettingsCategory(
        SettingsCategory::Appearance,
    )));
    assert!(!cancel.is_cancelled());
    answer(&mut app, Ok(Vec::new()));
    assert!(shown(&app).is_empty());
}

#[test]
fn what_could_not_be_read_says_so_and_an_older_cagents_shows_nothing() {
    let mut app = window();
    answer(&mut app, Err(unreached()));
    assert!(matches!(app.answerers(), Answerers::Unread));
    drop(app.update(Message::Answerers(Action::Ask(Answering::Read))));
    assert_eq!(asked(&app), Some(Answering::Read));
    answer(&mut app, Err(Unanswered::Outdated("older".into())));
    assert!(matches!(app.answerers(), Answerers::Unsaid));
}

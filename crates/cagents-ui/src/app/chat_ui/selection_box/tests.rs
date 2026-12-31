use super::super::page_box::{completions, written};
use super::*;
use crate::app::chat_ui::new_chat_scope_tests::add_project;
use crate::app::chat_ui::tests::{chat_runtime, chat_runtime_mut, open_session_at};
use crate::app::tests::{KeyPress, Keyboard as Window, context_inspector_test_app};
use crate::candidates_ui::test_support as list;
use keyboard::key::Named;

const API: &str = "/workspace/acme-api";
const SHOP: &str = "/workspace/web-shop";

fn subject(title: &str) -> Subject {
    Subject {
        card: CardRef {
            project: API.into(),
            key: crate::work::ItemKey::Branch("fix/zoom".into()),
        },
        title: title.into(),
        project_name: "acme-api".into(),
        name: "fix/zoom".into(),
        pull_request: None,
        worktree: None,
        item: None,
        filed: None,
    }
}

#[test]
fn a_message_says_where_each_candidate_is_and_what_was_left_on_it() {
    let bare = subject("Keep\nthe zoom");
    let full = Subject {
        pull_request: Some("https://github.com/acme/api/pull/7".into()),
        worktree: Some("/trees/api-zoom".into()),
        ..subject("Fix the zoom")
    };
    let left = Left {
        notes: vec!["src/zoom.rs:4: Rename this\nplease".into(), "Good".into()],
        waiting: Vec::new(),
    };
    assert_eq!(
        message_about(
            "  Look at these. ",
            &[(&bare, &Left::default()), (&full, &left)]
        ),
        "Look at these.\n\
         \n- Keep the zoom\
         \n  Branch: fix/zoom in acme-api\
         \n- Fix the zoom\
         \n  Pull request: https://github.com/acme/api/pull/7\
         \n  Branch: fix/zoom in acme-api\
         \n  Worktree: /trees/api-zoom\
         \n  Comments:\
         \n  - src/zoom.rs:4: Rename this\n    please\
         \n  - Good"
    );
}

#[test]
fn a_steward_command_is_its_words_and_other_commands_stay() {
    let found: Vec<_> = completions(&COMMANDS, "STEWARD")
        .map(|row| row.insertion)
        .collect();
    assert_eq!(found, ["/steward", "/steward-merge"]);
    assert_eq!(completions(&COMMANDS, "merge").count(), 1);
    assert_eq!(completions(&COMMANDS, "model").count(), 0);
    assert_eq!(written(&COMMANDS, "/steward"), COMMANDS[0].words);
    assert_eq!(written(&COMMANDS, "/review"), "/review");
    assert_eq!(
        spelled_out(&COMMANDS, "/steward-merge and tell me"),
        format!("{} and tell me", COMMANDS[1].words)
    );
    assert_eq!(spelled_out(&COMMANDS, "/stewards"), "/stewards");
    assert_eq!(spelled_out(&COMMANDS, "Then /steward"), "Then /steward");
}

/// A window whose focused pane lists two branches of one project and one of
/// another.
fn listing() -> Cagents {
    let mut app = context_inspector_test_app(false);
    app.device_ui.devices = vec!["local".into()];
    app.refresh_ui.focused = true;
    add_project(&mut app, "acme-api", API);
    add_project(&mut app, "web-shop", SHOP);
    drop(app.workspace.resize_viewport(1600.0));
    drop(app.open_utility_card(CardKind::Work));
    drop(app.workspace.resize_viewport(1600.0));
    let at = |name: &str, root: &str, hours| {
        let mut item = list::branch("atlas", name, name, hours);
        item.project = root.into();
        item
    };
    let mut board = list::board(
        &["acme-api", "web-shop"],
        vec![
            at("fix/zoom", API, 1),
            at("fix/scroll", API, 2),
            at("fix/cart", SHOP, 3),
        ],
    );
    board.projects[0].repository = API.into();
    board.projects[1].repository = SHOP.into();
    app.candidates_ui = list::viewing(board, Vec::new());
    app
}

fn act(app: &mut Cagents, action: ListAction) {
    drop(app.update(Message::CandidatesUi(action)));
}

fn shown(app: &Cagents) -> &Runtime {
    chat_runtime(
        app,
        app.page_box_card(&Candidates).expect("the box is there"),
    )
}

fn text(app: &Cagents) -> String {
    shown(app).composer.text().trim_end().to_owned()
}

fn fill(app: &mut Cagents, text: &str) {
    let card = app.page_box_card(&Candidates).expect("the box is there");
    chat_runtime_mut(app, card).replace_draft(text_editor::Content::with_text(text));
}

fn send(app: &mut Cagents) {
    let submit = shown(app).submit_action(PromptMode::Send, true);
    drop(app.update(Message::ChatUi(submit)));
}

/// Sends, and answers what the box asks the daemon first.
fn send_answered(app: &mut Cagents, result: Result<Vec<Left>, String>) {
    send(app);
    let asked = app.selection_chat.gathered;
    assert!(
        app.selection_chat.gathering.is_some(),
        "the comments are read"
    );
    drop(app.update(Message::SelectionChat(BoxAction::Gathered(asked, result))));
}

/// What the next window has in the box.
fn kept(app: &Cagents) -> Option<String> {
    app.unsent_page_chats()
        .remove(Candidates.key())
        .map(|kept| kept.text)
}

/// The cards of each chat the window has besides the box's.
fn chats(app: &Cagents) -> Vec<CardId> {
    app.durable
        .cards
        .iter()
        .filter(|card| card.existence.is_open() && matches!(card.kind, CardKind::Chat(_)))
        .map(|card| card.id)
        .collect()
}

#[test]
fn the_box_comes_with_a_selection_and_keeps_what_was_typed() {
    let mut app = listing();
    assert!(app.page_box_card(&Candidates).is_none());
    act(&mut app, ListAction::SelectAll);
    let card = app.page_box_card(&Candidates).expect("the box is there");
    assert!(app.is_boxed_draft(card));
    assert!(chats(&app).is_empty(), "no channel holds it");
    fill(&mut app, "Compare these");

    let rows = app.candidates_ui.selected();
    act(&mut app, ListAction::Unselect(rows[0].clone()));
    assert_eq!(text(&app), "Compare these");
    act(&mut app, ListAction::ClearSelection);
    assert!(app.page_box_card(&Candidates).is_none());
    assert_eq!(
        kept(&app),
        Some("Compare these".into()),
        "and the next window has it"
    );
    act(&mut app, ListAction::SelectAll);
    assert_eq!(text(&app), "Compare these");
}

#[test]
fn one_candidate_is_worked_on_in_its_worktree_and_several_in_the_main_checkout() {
    let mut app = listing();
    act(&mut app, ListAction::SelectAll);
    let directory = |app: &Cagents| shown(app).session.launch.recipe.working_directory.clone();
    let first = app.candidates_ui.subjects()[0].clone();
    assert_eq!(directory(&app), first.card.project);
    for row in &app.candidates_ui.selected()[1..] {
        act(&mut app, ListAction::Unselect(row.clone()));
    }
    let lone = app.candidates_ui.subjects();
    assert_eq!(lone.len(), 1);
    assert_eq!(Some(directory(&app)), lone[0].worktree.clone());
}

#[test]
fn choosing_steward_writes_what_it_asks_for() {
    let mut app = listing();
    act(&mut app, ListAction::SelectAll);
    let named: Vec<_> = shown(&app)
        .names_matching("steward", true)
        .into_iter()
        .map(|row| row.name.to_owned())
        .collect();
    assert_eq!(named[..2], ["steward", "steward-merge"]);
    let card = app.page_box_card(&Candidates).unwrap();
    chat_runtime_mut(&mut app, card).name_in_draft("/steward", completion::Kind::Command);
    assert_eq!(text(&app), COMMANDS[0].words);
    assert!(chats(&app).is_empty(), "nothing starts until Send");
}

#[test]
fn a_message_starts_one_chat_about_the_whole_selection() {
    let storage = tempfile::tempdir().unwrap();
    let mut app = listing();
    open_session_at(&mut app, storage.path().join("box.sqlite3"), "box-test");
    act(&mut app, ListAction::SelectAll);
    fill(&mut app, "Compare these");
    send_answered(&mut app, Ok(vec![Left::default(); 3]));

    let started = chats(&app);
    assert_eq!(started.len(), 1);
    let said = &app.selection_chat.handed;
    assert_eq!(said.len(), 1);
    assert_eq!(said[0].rows.len(), 3);
    assert!(
        app.workspace.order().any(|card| card == started[0]),
        "it opens beside the list"
    );
    assert_eq!(app.candidates_ui.selection_len(), 0);
    assert!(app.page_box_card(&Candidates).is_none());
    assert_eq!(kept(&app), None);
}

#[test]
fn a_chat_for_each_goes_in_a_channel_of_its_project() {
    let storage = tempfile::tempdir().unwrap();
    let mut app = listing();
    open_session_at(&mut app, storage.path().join("box.sqlite3"), "box-test");
    act(&mut app, ListAction::SelectAll);
    act(&mut app, ListAction::Separate(true));
    fill(&mut app, "Finish this");
    let before: Vec<_> = app.workspace.order().collect();
    send_answered(&mut app, Ok(vec![Left::default(); 3]));

    let started = chats(&app);
    assert_eq!(started.len(), 3);
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), before);
    let channels: std::collections::HashSet<_> = started
        .iter()
        .filter_map(|card| {
            (app.durable.channels.iter())
                .find(|channel| channel.cards.contains(card))
                .map(|channel| channel.id)
        })
        .collect();
    assert_eq!(channels.len(), 3);
    assert!(!app.candidates_ui.separate(), "the next message starts one");
}

#[test]
fn a_message_that_cant_go_stays_with_its_selection() {
    let mut app = listing();
    act(&mut app, ListAction::SelectAll);
    fill(&mut app, "Compare these");
    send_answered(&mut app, Err("The daemon is restarting.".into()));
    assert!(chats(&app).is_empty());
    assert_eq!(text(&app), "Compare these");
    assert_eq!(app.candidates_ui.selection_len(), 3);
    let note = shown(&app).composer_note().unwrap_or_default();
    assert!(note.contains("The daemon is restarting."), "{note}");
}

#[test]
fn a_message_or_selection_changed_since_send_doesnt_go() {
    let mut app = listing();
    act(&mut app, ListAction::SelectAll);
    fill(&mut app, "Compare these");
    send(&mut app);
    let asked = app.selection_chat.gathered;
    fill(&mut app, "Compare these two");
    let answer = |asked, left| BoxAction::Gathered(asked, Ok(vec![Left::default(); left]));
    drop(app.update(Message::SelectionChat(answer(asked, 3))));
    assert!(chats(&app).is_empty());
    assert_eq!(text(&app), "Compare these two");

    send(&mut app);
    let asked = app.selection_chat.gathered;
    let row = app.candidates_ui.selected()[0].clone();
    act(&mut app, ListAction::Unselect(row));
    drop(app.update(Message::SelectionChat(answer(asked, 3))));
    assert!(chats(&app).is_empty());
    assert_eq!(app.candidates_ui.selection_len(), 2);
    assert_eq!(text(&app), "Compare these two");
}

#[test]
fn a_refused_start_brings_the_message_and_its_selection_back() {
    let storage = tempfile::tempdir().unwrap();
    let mut app = listing();
    let _ = app.account_ui.add_managed_fixture(Provider::Codex, 105);
    open_session_at(&mut app, storage.path().join("box.sqlite3"), "box-test");
    act(&mut app, ListAction::SelectAll);
    assert_eq!(shown(&app).session.launch.provider, Provider::Codex);
    fill(&mut app, "Compare these");
    send_answered(&mut app, Ok(vec![Left::default(); 3]));
    let [card] = chats(&app)[..] else {
        panic!("one chat is on its way")
    };
    let target = chat_runtime(&app, card).target;
    let receipt = app.chat_ui.capacity_routes[&target].receipt.clone();
    drop(app.update(Message::ChatUi(Action::CapacityRouted(
        target,
        receipt,
        CapacityRouteOutcome::Refused {
            refusal: SendRefusal::AccountUnavailable,
            note: "No account has usage left.".into(),
        },
    ))));
    assert_eq!(text(&app), "Compare these");
    assert_eq!(app.candidates_ui.selection_len(), 3);
    assert!(
        app.card_state(card)
            .is_none_or(|closed| !closed.existence.is_open()),
        "and not in two places"
    );
    let note = shown(&app).composer_note().unwrap_or_default();
    assert!(note.contains("No account has usage left."), "{note}");
}

#[test]
fn typing_reaches_the_box_and_escape_leads_back_out() {
    let mut app = listing();
    act(&mut app, ListAction::SelectAll);
    let mut window = Window::new(&mut app);
    window.press_event(KeyPress::character("h").typing_event());
    window.press_event(KeyPress::character("i").typing_event());
    assert_eq!(text(window.app), "hi");
    let card = window.app.page_box_written();
    assert_eq!(card, window.app.page_box_card(&Candidates));
    window.press(Named::Escape);
    assert!(window.app.page_box_written().is_none());
    assert_eq!(window.app.candidates_ui.selection_len(), 3);
    window.press(Named::Escape);
    assert_eq!(window.app.candidates_ui.selection_len(), 0);
}

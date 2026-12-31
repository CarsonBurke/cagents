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
    listing_at(API)
}

/// [`listing`], with the first project's checkout at `api`.
fn listing_at(api: &str) -> Cagents {
    let mut app = context_inspector_test_app(false);
    app.device_ui.devices = vec!["local".into()];
    app.refresh_ui.focused = true;
    add_project(&mut app, "acme-api", api);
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
            at("fix/zoom", api, 1),
            at("fix/scroll", api, 2),
            at("fix/cart", SHOP, 3),
        ],
    );
    board.projects[0].repository = api.into();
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

/// The start of `card`'s chat is refused, as no account has usage.
fn refuse(app: &mut Cagents, card: CardId) {
    let target = chat_runtime(app, card).target;
    let receipt = app.chat_ui.capacity_routes[&target].receipt.clone();
    drop(app.update(Message::ChatUi(Action::CapacityRouted(
        target,
        receipt,
        CapacityRouteOutcome::Refused {
            refusal: SendRefusal::AccountUnavailable,
            note: "No account has usage left.".into(),
        },
    ))));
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

/// Workspace home holds no project's panes, so the window turns to the
/// project's channel for the chat, and the list goes along.
#[test]
fn the_list_stays_beside_a_chat_that_opens_in_its_projects_channel() {
    let storage = tempfile::tempdir().unwrap();
    let checkout = storage.path().join("acme-api");
    std::fs::create_dir(&checkout).unwrap();
    let checkout = checkout.canonicalize().unwrap();
    let mut app = listing_at(checkout.to_str().unwrap());
    app.sidebar_model.projects[0].kind = crate::model::ProjectKind::Folder;
    app.workspace_model.identity = uuid::Uuid::new_v4();
    open_session_at(&mut app, storage.path().join("box.sqlite3"), "box-test");
    assert!(app.durable.active_channel.is_none(), "it starts at home");
    act(&mut app, ListAction::SelectAll);
    fill(&mut app, "Compare these");
    send_answered(&mut app, Ok(vec![Left::default(); 3]));

    let started = chats(&app);
    let list = app.utility_card(&CardKind::Work).unwrap();
    assert!(app.durable.active_channel.is_some(), "in the channel");
    assert_eq!(
        app.workspace.order().collect::<Vec<_>>(),
        [list, started[0]]
    );
    assert_eq!(app.workspace.focused(), Some(started[0]));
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
    refuse(&mut app, card);
    assert_eq!(text(&app), "Compare these");
    assert_eq!(app.candidates_ui.selection_len(), 3);
    // Its pane goes once the keyboard has left it.
    drop(app.update(Message::CommitClose(card)));
    assert!(
        app.card_state(card)
            .is_none_or(|closed| !closed.existence.is_open()),
        "and not in two places"
    );
    let note = shown(&app).composer_note().unwrap_or_default();
    assert!(note.contains("No account has usage left."), "{note}");
}

#[test]
fn a_refused_chat_that_was_written_in_keeps_everything() {
    let storage = tempfile::tempdir().unwrap();
    let mut app = listing();
    let _ = app.account_ui.add_managed_fixture(Provider::Codex, 105);
    open_session_at(&mut app, storage.path().join("box.sqlite3"), "box-test");
    act(&mut app, ListAction::SelectAll);
    fill(&mut app, "Compare these");
    send_answered(&mut app, Ok(vec![Left::default(); 3]));
    let [card] = chats(&app)[..] else {
        panic!("one chat is on its way")
    };
    let given = chat_runtime(&app, card).composer.text();
    chat_runtime_mut(&mut app, card).replace_draft(text_editor::Content::with_text(&format!(
        "{}\nRun the tests too",
        given.trim_end()
    )));
    refuse(&mut app, card);
    assert_eq!(chats(&app), [card], "it stays open");
    let held = chat_runtime(&app, card).composer.text();
    assert!(held.contains("Compare these"), "{held}");
    assert!(held.contains("Run the tests too"), "{held}");
    assert_eq!(app.candidates_ui.selection_len(), 0);
    assert_eq!(kept(&app), None, "and not in two places");

    // Sent from there as it first was, it is still that chat's.
    chat_runtime_mut(&mut app, card).replace_draft(text_editor::Content::with_text(&given));
    let again = chat_runtime(&app, card).submit_action(PromptMode::Send, true);
    drop(app.update(Message::ChatUi(again)));
    refuse(&mut app, card);
    assert_eq!(chats(&app), [card]);
    assert_eq!(kept(&app), None);
}

#[test]
fn chats_refused_together_bring_their_message_back_once() {
    let storage = tempfile::tempdir().unwrap();
    let mut app = listing();
    let _ = app.account_ui.add_managed_fixture(Provider::Codex, 105);
    open_session_at(&mut app, storage.path().join("box.sqlite3"), "box-test");
    act(&mut app, ListAction::SelectAll);
    act(&mut app, ListAction::Separate(true));
    fill(&mut app, "Finish this");
    send_answered(&mut app, Ok(vec![Left::default(); 3]));
    act(&mut app, ListAction::SelectAll);
    fill(&mut app, "And this");
    let started = chats(&app);
    assert_eq!(started.len(), 3);
    refuse(&mut app, started[0]);
    refuse(&mut app, started[1]);
    assert_eq!(text(&app), "Finish this\n\nAnd this");
}

/// Until its agent has the message, a chat may still go back to its draft.
#[test]
fn a_chat_that_only_connects_has_yet_to_take_the_message() {
    let storage = tempfile::tempdir().unwrap();
    let mut app = listing();
    open_session_at(&mut app, storage.path().join("box.sqlite3"), "box-test");
    act(&mut app, ListAction::SelectAll);
    fill(&mut app, "Compare these");
    send_answered(&mut app, Ok(vec![Left::default(); 3]));
    let card = chats(&app)[0];
    let connect = |app: &mut Cagents, items| {
        let runtime = chat_runtime_mut(app, card);
        let snapshot = Snapshot {
            items,
            ..Snapshot::default()
        };
        let handle = ClientHandle::fixture(runtime.session.clone(), snapshot);
        runtime.connection = Connection::Live(Arc::new(handle));
        drop(app.settle_page_boxes());
    };
    connect(&mut app, Vec::new());
    assert_eq!(app.selection_chat.handed.len(), 1);
    assert!(app.page_boxes.awaits_starts());
    connect(
        &mut app,
        vec![Arc::new(chat::Item {
            id: "prompt".into(),
            role: chat::Role::User,
            content: crate::app::chat_ui::tests::text("Compare these"),
            started_at: None,
            at: None,
        })],
    );
    assert!(app.selection_chat.handed.is_empty());
    assert!(!app.page_boxes.awaits_starts());
}

/// What the page adds would go into the command.
#[test]
fn a_message_oh_my_pi_would_run_doesnt_go() {
    let mut app = listing();
    act(&mut app, ListAction::SelectAll);
    let card = app.page_box_card(&Candidates).unwrap();
    chat_runtime_mut(&mut app, card).session.launch.provider = Provider::Omp;
    for command in ["!cargo test", " $ ls"] {
        fill(&mut app, command);
        send(&mut app);
        assert!(app.selection_chat.gathering.is_none(), "{command}");
        let note = shown(&app).composer_note().unwrap_or_default();
        assert!(note.contains("would run this"), "{note}");
    }
    assert_eq!(app.candidates_ui.selection_len(), 3);
}

#[test]
fn a_comment_says_which_lines_it_is_about_and_what_they_said() {
    let about = |place: serde_json::Value| {
        note(
            &serde_json::from_value(serde_json::json!({
                "id": uuid::Uuid::nil(),
                "text": "Why?",
                "at_unix_ms": 1,
                "place": place,
            }))
            .unwrap(),
        )
    };
    let lines = |side: &str, last: u32, quote: Option<&str>| {
        about(serde_json::json!({
            "kind": "file",
            "path": "src/zoom.rs",
            "lines": {"side": side, "first": 4, "last": last, "quote": quote},
        }))
    };
    assert_eq!(lines("new", 4, None), "src/zoom.rs:4: Why?");
    assert_eq!(
        lines("old", 5, Some("let a;\nlet b;\n")),
        "src/zoom.rs:4-5 (before the change):\n> let a;\n> let b;\nWhy?"
    );
    assert_eq!(
        about(serde_json::json!({
            "kind": "picture",
            "address": "https://example.com/a.webp",
            "spot": {"across": 40, "down": 20},
        })),
        "https://example.com/a.webp, 40% from the left and 20% from the top: Why?"
    );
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
    let row = window.app.candidates_ui.keyboard_focus();
    assert!(row.is_some());
    assert_eq!(window.focused(), row, "the list has the keyboard");
    assert_eq!(window.app.candidates_ui.selection_len(), 3);
    window.press(Named::Escape);
    assert_eq!(window.app.candidates_ui.selection_len(), 0);
}

/// Typed fast, a Space reaches the row before the keyboard has left it.
#[test]
fn a_space_typed_on_the_way_to_the_box_is_part_of_the_message() {
    let mut app = listing();
    act(&mut app, ListAction::SelectAll);
    let row = app.candidates_ui.selected()[0].clone();
    act(&mut app, ListAction::Write("a".into()));
    act(&mut app, ListAction::ToggleRow(row.clone()));
    act(&mut app, ListAction::Write("b".into()));
    assert_eq!(text(&app), "a b");
    assert_eq!(app.candidates_ui.selection_len(), 3);

    // Back in the list, the row has its Space again.
    app.leave_page_box(&Candidates);
    act(&mut app, ListAction::ToggleRow(row.clone()));
    assert_eq!(app.candidates_ui.selection_len(), 2);
    act(&mut app, ListAction::ToggleRow(row.clone()));

    // So it has where Tab led to it from the box.
    act(&mut app, ListAction::Write(String::new()));
    drop(app.update(Message::SelectionChat(BoxAction::Arrived)));
    act(&mut app, ListAction::ToggleRow(row));
    assert_eq!(app.candidates_ui.selection_len(), 2);
    assert_eq!(text(&app), "a b");
}

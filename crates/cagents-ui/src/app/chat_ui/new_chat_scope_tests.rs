use super::new_chat_scope::*;
use super::tests::{
    chat_runtime, chat_runtime_mut, draft_chat_in, live_chat_for_provider, permission_key, submit,
};
use super::*;
use crate::account::routing::Hold;
use crate::app::sidebar::{SidebarProject, SidebarWorktree};
use crate::instance::new_chat::{self, Answer, NewChat};
use crate::model::WorktreeId;
use crate::repository::RepositoryId;

const API: &str = "/workspace/acme-api";
const SHOP: &str = "/workspace/web-shop";

pub(super) fn add_project(app: &mut Cagents, name: &str, root: &str) -> ProjectId {
    let id = ProjectId::new();
    let root = PathBuf::from(root);
    app.sidebar_model.projects.push(SidebarProject::new(
        id,
        RepositoryId::new(),
        name.into(),
        root.clone(),
        vec![SidebarWorktree::from_durable(
            WorktreeId::new(),
            root,
            Some("main".into()),
        )],
        Vec::new(),
    ));
    id
}

struct Fixture {
    app: Cagents,
    api: ProjectId,
    shop: ProjectId,
    card: CardId,
    target: Target,
}

/// A new chat in the first of two projects.
fn new_chat() -> Fixture {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    // Not the devices saved on the machine running the test.
    app.device_ui.devices = vec!["local".into()];
    let api = add_project(&mut app, "acme-api", API);
    let shop = add_project(&mut app, "web-shop", SHOP);
    let card = draft_chat_in(&mut app, Provider::Claude, Path::new(API));
    let target = chat_runtime(&app, card).target;
    Fixture {
        app,
        api,
        shop,
        card,
        target,
    }
}

fn write(app: &mut Cagents, card: CardId, text: &str) {
    chat_runtime_mut(app, card).replace_draft(text_editor::Content::with_text(text));
}

fn drafts(app: &Cagents) -> Vec<&Runtime> {
    app.cards
        .values()
        .filter_map(|card| match card {
            CardRuntime::Chat(runtime) if runtime.is_draft() => Some(&**runtime),
            _ => None,
        })
        .collect()
}

/// Marks the chat's project as still to be chosen, as a chat received for a
/// project that isn't here is.
fn leave_project_unchosen(app: &mut Cagents, card: CardId) {
    let mut session = chat_runtime(app, card).session.clone();
    session
        .launch
        .recipe
        .environment
        .insert(PROJECT_UNCHOSEN.into(), "1".into());
    chat_runtime_mut(app, card).session = session.clone();
    app.replace_chat_conversation(card, session);
}

/// Whether what is saved for `card`, and shown to other windows, says so.
fn saved_project_unchosen(app: &Cagents, card: CardId) -> bool {
    let CardKind::Chat(session) = &app.card_state(card).unwrap().kind else {
        panic!("a chat card holds a chat")
    };
    session
        .launch
        .recipe
        .environment
        .contains_key(PROJECT_UNCHOSEN)
}

fn placing(device: &str) -> Placing {
    Placing {
        device: device.into(),
        offered: Some(Arc::default()),
    }
}

/// Offers the chat in `target` to another device's window as it reads now.
fn offer(app: &mut Cagents, target: Target) -> Box<NewChat> {
    chat_runtime_mut(app, target.card).placing = Some(placing("build"));
    Box::new(app.portable_chat(chat_runtime(app, target.card)))
}

fn note(app: &Cagents, card: CardId) -> &str {
    chat_runtime(app, card).composer_note().unwrap_or_default()
}

#[test]
fn a_new_chat_names_its_project_and_device_until_it_starts() {
    let Fixture { mut app, card, .. } = new_chat();
    app.settings.show_status_bar = true;
    let scope = app.new_chat_scope(chat_runtime(&app, card)).unwrap();
    assert_eq!(scope.project.as_deref(), Some("acme-api"));
    assert!(scope.local);
    // This computer is the only one, so there is nothing to choose, and the
    // status bar connects another.
    assert_eq!(scope.device, None);
    assert!(scope.adds);
    app.settings.show_status_bar = false;
    let scope = app.new_chat_scope(chat_runtime(&app, card)).unwrap();
    assert_eq!(scope.device.as_deref(), Some("This computer"));
    app.settings.show_status_bar = true;
    app.device_ui.devices.push("build".into());
    let scope = app.new_chat_scope(chat_runtime(&app, card)).unwrap();
    assert_eq!(scope.device.as_deref(), Some("This computer"));

    // Its first message, which waits here for the daemon to take the
    // channel, settles both.
    write(&mut app, card, "Fix the checkout");
    submit(&mut app, card);
    assert!(chat_runtime(&app, card).queued.is_some());
    assert!(app.new_chat_scope(chat_runtime(&app, card)).is_none());

    let mut app = crate::app::tests::context_inspector_test_app(false);
    let started = live_chat_for_provider(&mut app, Provider::Claude, Some("started"));
    assert!(app.new_chat_scope(chat_runtime(&app, started)).is_none());
}

#[test]
fn choosing_a_project_moves_the_chat_with_what_was_written_and_chosen() {
    let Fixture {
        mut app,
        shop,
        card,
        target,
        ..
    } = new_chat();
    write(&mut app, card, "Fix the checkout");
    let model = Some((Some("haiku".to_owned()), None));
    draft_choice::set(
        &mut chat_runtime_mut(&mut app, card).session,
        model.as_ref().unwrap(),
    );

    drop(app.handle_chat_ui(Action::ChooseProject(target, shop)));

    let drafts = drafts(&app);
    assert_eq!(drafts.len(), 1, "it moved rather than opened another");
    let moved = drafts[0];
    assert_ne!(moved.target.card, card);
    assert_eq!(moved.composer.text().trim_end(), "Fix the checkout");
    assert_eq!(
        moved.session.launch.recipe.working_directory,
        PathBuf::from(SHOP)
    );
    assert_eq!(moved.session.launch.provider, Provider::Claude);
    assert_eq!(draft_choice::get(&moved.session), model);
    let channel = app.durable.active_channel.unwrap();
    assert_eq!(
        app.durable
            .channels
            .iter()
            .find(|it| it.id == channel)
            .unwrap()
            .project_id,
        shop
    );
    let scope = app.new_chat_scope(moved).unwrap();
    assert_eq!(scope.project.as_deref(), Some("web-shop"));
}

/// The chat that opens in the project has the keyboard, with what was written:
/// the key that chose it, pressed twice, doesn't start it there.
#[test]
fn a_key_that_chooses_a_project_twice_starts_no_chat() {
    use crate::app::tests::{KeyPress, Keyboard};
    use keyboard::key::Named;
    for clicked in [false, true] {
        let Fixture {
            mut app,
            shop,
            card,
            target,
            ..
        } = new_chat();
        drop(app.workspace.resize_viewport(1600.0));
        write(&mut app, card, "Fix the checkout");
        let mut window = Keyboard::new(&mut app);
        if clicked {
            window.click(&card_control_id(card, "chat-composer"));
        } else {
            window.press(Named::Shift);
        }
        window.update(Message::ChatUi(Action::ScopePicker(
            target,
            ScopeKind::Project,
            true,
        )));
        window.update(Message::ChatUi(Action::ChooseProject(target, shop)));
        let moved = drafts(window.app)[0];
        let card = moved.target.card;
        assert_ne!(card, target.card, "it moved");
        assert_eq!(moved.composer_keys_rest(), !clicked);
        if clicked {
            continue;
        }

        window.focus(&card_control_id(card, "chat-composer"));
        window.press(Named::Enter);
        let moved = chat_runtime(window.app, card);
        assert!(moved.is_draft() && moved.queued.is_none());
        assert_eq!(moved.composer.text().trim_end(), "Fix the checkout");

        // What is typed there still arrives.
        let mut typed = KeyPress::character("x").event();
        if let keyboard::Event::KeyPressed { text, .. } = &mut typed {
            *text = Some("x".into());
        }
        let (messages, _) = window.deliver_event(typed);
        for message in messages {
            window.update(message);
        }
        let written = chat_runtime(window.app, card).composer.text();
        assert_eq!(written.trim_end().len(), "Fix the checkout".len() + 1);
    }
}

/// The project list opened with a click leaves the keyboard in the message,
/// where the next Enter used to send it from under the list.
#[test]
fn keys_after_a_click_on_the_project_are_the_lists() {
    use crate::app::tests::Keyboard;
    use keyboard::key::Named;
    let Fixture { mut app, card, .. } = new_chat();
    app.settings.chat_enter_sends = true;
    drop(app.workspace.resize_viewport(1600.0));
    write(&mut app, card, "Fix the checkout");
    let composer = card_control_id(card, "chat-composer");
    let project = card_control_id(card, PROJECT_CONTROL);
    let mut window = Keyboard::new(&mut app);
    window.focus(&composer);
    window.click(&project);
    let runtime = chat_runtime(window.app, card);
    assert!(runtime.scope_picker.is_some());
    let ring = window.app.scope_ring(runtime);
    let [first, second, .., last] = ring.as_slice() else {
        panic!("two projects and the row that adds one: {ring:?}");
    };
    let unsent = |window: &Keyboard| {
        let runtime = chat_runtime(window.app, card);
        assert!(runtime.is_draft() && runtime.queued.is_none());
        assert!(!window.app.chat_start_pending(card));
    };

    // Nothing is ringed for the pointer, and a letter is still the draft's.
    assert_eq!(window.focused(), Some(composer.clone()));
    let (messages, heard) = window.deliver_letter("x");
    for message in messages.into_iter().chain([heard]) {
        window.update(message);
    }
    let written = chat_runtime(window.app, card).composer.text();
    assert_eq!(written.trim_end().len(), "Fix the checkout".len() + 1);
    assert!(chat_runtime(window.app, card).scope_picker.is_some());

    // Enter goes to the project in use, and Down on from it.
    window.press(Named::Enter);
    unsent(&window);
    assert!(chat_runtime(window.app, card).scope_picker.is_some());
    assert_eq!(window.focused().as_ref(), Some(first));
    window.press(Named::End);
    assert_eq!(window.focused().as_ref(), Some(last));
    window.press(Named::Home);
    assert_eq!(window.focused().as_ref(), Some(first));

    // Escape closes the list and goes back to the message.
    window.press(Named::Escape);
    assert!(chat_runtime(window.app, card).scope_picker.is_none());
    assert_eq!(window.focused(), Some(composer));
    unsent(&window);

    // Down first, then Enter, chooses the next project.
    chat_runtime(window.app, card).composer_rests.set(None);
    window.click(&project);
    window.press(Named::ArrowDown);
    assert_eq!(window.focused().as_ref(), Some(second));
    unsent(&window);
    window.press(Named::Enter);
    let moved = drafts(window.app)[0];
    assert_ne!(moved.target.card, card, "it moved to the project chosen");
    assert!(moved.queued.is_none());
}

/// A device's window can fail to open, or the chat be kept here after all.
#[test]
fn a_key_that_chooses_a_device_or_keeps_the_chat_here_starts_no_chat() {
    for keeps in [false, true] {
        let Fixture {
            mut app,
            card,
            target,
            ..
        } = new_chat();
        write(&mut app, card, "Fix the checkout");
        if keeps {
            chat_runtime_mut(&mut app, card).placing = Some(placing("build"));
        }
        crate::app::tests::Keyboard::new(&mut app).press(keyboard::key::Named::Shift);
        let chosen = app.handle_chat_ui(if keeps {
            Action::KeepChatHere(target)
        } else {
            Action::ChooseDevice(target, "local".into())
        });
        assert!(chat_runtime(&app, card).composer_keys_rest());
        let composer = card_control_id(card, "chat-composer");
        assert!(crate::app::tests::task_focuses(chosen, &composer).0);
    }
}

/// A mode picked for the chat is still its own after a move, and leaving plan
/// mode still returns to the one it replaced.
#[test]
fn choosing_a_project_keeps_the_permission_mode_picked_before() {
    let Fixture {
        mut app,
        shop,
        card,
        target,
        ..
    } = new_chat();
    for mode in ["acceptEdits", PLAN_MODE] {
        drop(app.handle_chat_ui(Action::PermissionMode(target, mode.into())));
    }
    assert_eq!(chat_runtime(&app, card).plan_toggle(), Some("acceptEdits"));

    drop(app.handle_chat_ui(Action::ChooseProject(target, shop)));

    let drafts = drafts(&app);
    assert_eq!(drafts.len(), 1);
    let moved = drafts[0];
    assert_ne!(moved.target.card, card);
    assert_eq!(moved.chosen_permission_mode(), Some(PLAN_MODE));
    assert_eq!(moved.plan_toggle(), Some("acceptEdits"));
    assert!(moved.draft_mode_chosen);
}

/// Moves the only new chat to `project` and returns the account it is then on
/// and what its launch says of it.
fn account_after_moving(app: &mut Cagents, project: ProjectId) -> (AccountId, Option<Hold>) {
    let target = drafts(app)[0].target;
    drop(app.handle_chat_ui(Action::ChooseProject(target, project)));
    let drafts = drafts(app);
    assert_eq!(drafts.len(), 1);
    assert_ne!(drafts[0].target.card, target.card, "it moved");
    let launch = &drafts[0].session.launch;
    let account = app.chat_account(launch.provider, &launch.recipe).unwrap();
    (account, Hold::recorded(&launch.recipe))
}

/// The project's own account is for the chats nobody chose one for.
#[test]
fn a_chat_with_no_account_chosen_takes_each_projects_own() {
    let Fixture {
        mut app, api, shop, ..
    } = new_chat();
    let docs = add_project(&mut app, "docs", "/workspace/docs");
    let home = tempfile::tempdir().unwrap();
    let usual = app.default_account(Provider::Claude).id();
    let own = app.account_ui.link_project_default_fixture(
        Provider::Claude,
        Path::new(SHOP),
        &home.path().canonicalize().unwrap(),
    );
    assert_ne!(own, usual);

    // Nothing is recorded in a project that chose, which says so itself.
    let preferred = (usual, Some(Hold::Preferred));
    assert_eq!(account_after_moving(&mut app, docs), preferred);
    assert_eq!(account_after_moving(&mut app, shop), (own, None));
    assert_eq!(account_after_moving(&mut app, api), preferred);
}

#[test]
fn a_chat_keeps_the_account_chosen_for_it_in_a_project_with_its_own() {
    let Fixture {
        mut app,
        api,
        shop,
        target,
        ..
    } = new_chat();
    let home = tempfile::tempdir().unwrap();
    app.account_ui.link_project_default_fixture(
        Provider::Claude,
        Path::new(SHOP),
        &home.path().canonicalize().unwrap(),
    );
    // The one it is already on, which only the choice itself tells apart.
    let chosen = app.default_account(Provider::Claude).id();
    drop(app.choose_chat_account(target, chosen.clone()));

    let pinned = (chosen, Some(Hold::Pinned));
    assert_eq!(account_after_moving(&mut app, shop), pinned);
    assert_eq!(account_after_moving(&mut app, api), pinned);
}

#[test]
fn choosing_the_project_in_use_changes_nothing_and_settles_an_unchosen_one() {
    let Fixture {
        mut app,
        api,
        card,
        target,
        ..
    } = new_chat();
    let channels = app.durable.channels.len();
    leave_project_unchosen(&mut app, card);
    assert!(saved_project_unchosen(&app, card));
    assert!(
        app.new_chat_scope(chat_runtime(&app, card))
            .unwrap()
            .project
            .is_none()
    );
    assert!(chat_runtime(&app, card).scope_refusal().is_some());

    drop(app.handle_chat_ui(Action::ChooseProject(target, api)));

    assert_eq!(app.durable.channels.len(), channels);
    assert_eq!(drafts(&app).len(), 1);
    assert!(chat_runtime(&app, card).scope_refusal().is_none());
    assert!(!saved_project_unchosen(&app, card));
}

#[test]
fn a_restored_chat_still_waits_for_its_project() {
    let Fixture {
        mut app,
        card,
        target,
        ..
    } = new_chat();
    write(&mut app, card, "Profile the importer");
    leave_project_unchosen(&mut app, card);
    // A restart, or another window, has only what was saved.
    let CardKind::Chat(saved) = app.card_state(card).unwrap().kind.clone() else {
        panic!("a chat card holds a chat")
    };
    let restored = Runtime::draft(
        target,
        saved,
        Snapshot::default(),
        true,
        crate::settings::SyntaxTheme::default(),
    );
    assert!(restored.scope_refusal().is_some());

    drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
    assert!(!app.chat_start_pending(card));
    assert!(chat_runtime(&app, card).queued.is_none());
    // Another agent is no project.
    drop(app.choose_draft_model(target, Provider::Codex, None));
    assert_eq!(
        chat_runtime(&app, card).session.launch.provider,
        Provider::Codex
    );
    assert!(saved_project_unchosen(&app, card));
    // Nor does it become a terminal there.
    drop(app.return_chat_locally(card));
    assert!(app.cards.contains_key(&card));
    assert!(note(&app, card).contains("Choose a project"));
}

#[test]
fn an_unreadable_project_is_listed_but_takes_no_chat() {
    let Fixture {
        mut app,
        shop,
        card,
        target,
        ..
    } = new_chat();
    app.sidebar_model
        .projects
        .iter_mut()
        .find(|project| project.id == shop)
        .unwrap()
        .unreachable = Some("gone".into());
    let rows = app.scope_rows(chat_runtime(&app, card), ScopeKind::Project);
    assert_eq!(
        rows.iter().map(|row| row.available).collect::<Vec<_>>(),
        [true, false]
    );
    write(&mut app, card, "Keep me");
    drop(app.handle_chat_ui(Action::ChooseProject(target, shop)));
    assert_eq!(
        chat_runtime(&app, card).composer.text().trim_end(),
        "Keep me"
    );
    assert!(note(&app, card).contains("can't be read"));
}

/// A folder named as its project says nothing new. It is written where it
/// tells two projects apart, where it has another name, where the search found
/// the project by it, and in place of a project that can't be read.
#[test]
fn a_projects_folder_is_shown_where_its_name_does_not_say_it() {
    let Fixture {
        mut app,
        shop,
        card,
        ..
    } = new_chat();
    add_project(&mut app, "docs", "/workspace/handbook");
    let shown = |app: &Cagents, query: &str| {
        let rows = app.scope_rows(chat_runtime(app, card), ScopeKind::Project);
        rows.iter()
            .map(|row| row.shown_detail(&rows, query).map(str::to_owned))
            .collect::<Vec<_>>()
    };
    let docs = Some("/workspace/handbook".to_owned());
    assert_eq!(shown(&app, ""), [None, None, docs.clone()]);
    assert_eq!(
        shown(&app, "Web shop"),
        [Some(API.into()), None, docs.clone()]
    );
    assert_eq!(
        shown(&app, "workspace"),
        [Some(API.into()), Some(SHOP.into()), docs.clone()]
    );
    let other = "/elsewhere/acme-api";
    let namesake = add_project(&mut app, "acme-api", other);
    assert_eq!(
        shown(&app, ""),
        [Some(API.into()), None, docs.clone(), Some(other.into())]
    );
    // Names that differ only in case are as hard to tell apart.
    let cased = "/elsewhere/Acme-API";
    app.sidebar_model
        .projects
        .retain(|project| project.id != namesake);
    add_project(&mut app, "Acme-API", cased);
    assert_eq!(
        shown(&app, ""),
        [Some(API.into()), None, docs.clone(), Some(cased.into())]
    );
    app.sidebar_model
        .projects
        .iter_mut()
        .find(|project| project.id == shop)
        .unwrap()
        .unreachable = Some("gone".into());
    assert_eq!(
        shown(&app, "")[1].as_deref(),
        Some("Can't be read right now")
    );
}

#[test]
fn a_long_project_list_is_searched_and_walked_by_keyboard() {
    let Fixture {
        mut app,
        card,
        target,
        ..
    } = new_chat();
    for name in ["billing", "docs", "infra", "mobile", "pipeline"] {
        add_project(&mut app, name, &format!("/workspace/{name}"));
    }
    drop(app.handle_chat_ui(Action::ScopePicker(target, ScopeKind::Project, true)));
    let ring = app.scope_ring(chat_runtime(&app, card));
    assert_eq!(
        ring.first(),
        Some(&card_control_id(card, SCOPE_SEARCH_CONTROL))
    );
    assert_eq!(ring.last(), Some(&card_control_id(card, SCOPE_ADD_CONTROL)));
    assert_eq!(ring.len(), 9);

    drop(app.handle_chat_ui(Action::SearchType(
        target,
        SearchPicker::Scope,
        "shop".into(),
    )));
    assert_eq!(
        app.scope_ring(chat_runtime(&app, card)),
        [
            card_control_id(card, SCOPE_SEARCH_CONTROL),
            scope_row_control(card, 1),
            card_control_id(card, SCOPE_ADD_CONTROL),
        ]
    );
    let down = permission_key(
        keyboard::key::Named::ArrowDown,
        keyboard::Modifiers::empty(),
    );
    assert!(app.chat_picker_key(&down).is_some());
    assert_eq!(chat_runtime(&app, card).picker_focus, 1);

    // Another picker takes its place.
    drop(app.handle_chat_ui(Action::PermissionPicker(target, true)));
    assert!(chat_runtime(&app, card).scope_picker.is_none());
}

#[test]
fn a_folder_opened_for_a_new_chat_takes_it_along() {
    let Fixture {
        mut app,
        card,
        target,
        ..
    } = new_chat();
    write(&mut app, card, "Start here");
    app.chat_ui.awaiting_folder = Some(target);
    drop(app.open_chosen_project(PathBuf::from(SHOP)));
    let drafts = drafts(&app);
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].composer.text().trim_end(), "Start here");
    assert_eq!(
        drafts[0].session.launch.recipe.working_directory,
        PathBuf::from(SHOP)
    );
    assert!(app.chat_ui.awaiting_folder.is_none());
}

/// Leaves the draft in `card` an image and a file its device didn't receive.
fn leave_unsent(app: &mut Cagents, card: CardId) {
    let image =
        clipboard_image::Image::try_from((b"image".to_vec(), "image/png".to_owned())).unwrap();
    chat_runtime_mut(app, card)
        .attachment_inserts
        .leave_unsent_for_test(image, PathBuf::from("/fixture/notes.txt"));
}

/// Attachments a device never received exist only in this window, so a chat
/// holding them doesn't leave it, whenever it got them.
#[test]
fn a_chat_with_attachments_not_received_stays_on_this_device() {
    let Fixture {
        mut app,
        card,
        target,
        ..
    } = new_chat();
    write(&mut app, card, "Look at these");
    let sent = offer(&mut app, target);
    leave_unsent(&mut app, card);
    drop(app.handle_chat_ui(Action::ChatHandedOver(
        target,
        "build".into(),
        sent,
        Ok(Answer::Taken),
    )));
    assert!(note(&app, card).contains("stayed here"));
    assert!(app.workspace.pending_close().is_none());

    chat_runtime_mut(&mut app, card).drop_attempt_note();
    drop(app.place_new_chat_on_device(target, "build".into()));
    let runtime = chat_runtime(&app, card);
    assert!(runtime.placing.is_none());
    assert!(runtime.attachment_inserts.unsent.is_some());
    assert!(note(&app, card).contains(FILES_STAY_HERE));
}

/// Another project is on the same device, so they go along.
#[test]
fn attachments_not_received_go_with_a_chat_to_another_project() {
    let Fixture {
        mut app,
        shop,
        card,
        target,
        ..
    } = new_chat();
    leave_unsent(&mut app, card);
    drop(app.handle_chat_ui(Action::ChooseProject(target, shop)));
    let drafts = drafts(&app);
    assert_eq!(drafts.len(), 1);
    assert_ne!(drafts[0].target.card, card);
    assert!(drafts[0].attachment_inserts.unsent.is_some());
    assert!(app.durable.kept_chat_drafts.is_empty(), "only in one place");
    assert!(
        !app.notices
            .recent()
            .any(|entry| entry.notice.message.contains("Unsent chat work kept"))
    );
}

#[test]
fn a_chat_going_to_another_device_closes_here_only_once_it_is_open_there() {
    let Fixture {
        mut app,
        card,
        target,
        ..
    } = new_chat();
    write(&mut app, card, "Run the build");
    let answer = |app: &mut Cagents, sent: Box<NewChat>, result| {
        drop(app.handle_chat_ui(Action::ChatHandedOver(target, "build".into(), sent, result)));
    };

    // Never taken, or perhaps taken: it stays, and says so.
    for (result, says) in [
        (
            Ok(Answer::Refused("No project is open there.".into())),
            "No project is open there.",
        ),
        (Ok(Answer::Unanswered), "didn't take this chat"),
        (Err("lost".into()), "Couldn't confirm"),
    ] {
        let sent = offer(&mut app, target);
        answer(&mut app, sent, result);
        assert!(note(&app, card).contains(says), "{}", note(&app, card));
        assert_eq!(
            chat_runtime(&app, card).composer.text().trim_end(),
            "Run the build"
        );
        assert!(chat_runtime(&app, card).placing.is_none());
    }

    // Changed meanwhile, in words or only in how it runs: that is only here.
    let sent = offer(&mut app, target);
    write(&mut app, card, "Run the release build");
    answer(&mut app, sent, Ok(Answer::Taken));
    assert!(note(&app, card).contains("stayed here"));
    let sent = offer(&mut app, target);
    draft_choice::set(
        &mut chat_runtime_mut(&mut app, card).session,
        &(Some("haiku".into()), None),
    );
    chat_runtime_mut(&mut app, card).drop_attempt_note();
    answer(&mut app, sent, Ok(Answer::Taken));
    assert!(note(&app, card).contains("stayed here"));

    // A file still loading has nowhere else to land.
    let sent = offer(&mut app, target);
    let runtime = chat_runtime_mut(&mut app, card);
    runtime.drop_attempt_note();
    let insert = runtime.begin_attachment_insert();
    answer(&mut app, sent, Ok(Answer::Taken));
    assert!(note(&app, card).contains("stayed here"));
    assert!(app.workspace.pending_close().is_none());
    chat_runtime_mut(&mut app, card).finish_attachment_insert(&insert, "", Vec::new());

    let sent = offer(&mut app, target);
    answer(&mut app, sent, Ok(Answer::Taken));
    // Its pane gives up the keyboard, then goes.
    assert_eq!(
        app.workspace
            .pending_close()
            .map(|handoff| handoff.unmounting),
        Some(card)
    );
    drop(app.update(Message::CommitClose(card)));
    assert!(!app.cards.contains_key(&card));
    assert!(!app.workspace.order().any(|id| id == card));
}

#[test]
fn a_chat_handed_over_from_a_channel_no_longer_on_screen_goes_quietly() {
    let Fixture {
        mut app,
        shop,
        card,
        target,
        ..
    } = new_chat();
    write(&mut app, card, "Run the build");
    let sent = offer(&mut app, target);
    let channel = app
        .create_channel(shop, String::new(), Default::default(), None)
        .unwrap();
    drop(app.show_channel(channel, DurableChange::Navigation));
    assert!(!app.workspace.order().any(|id| id == card));
    app.status = None;

    drop(app.handle_chat_ui(Action::ChatHandedOver(
        target,
        "build".into(),
        sent,
        Ok(Answer::Taken),
    )));

    assert!(!app.cards.contains_key(&card));
    assert!(
        !app.card_state(card)
            .is_some_and(|state| state.existence.is_open())
    );
    assert!(!app.durable.kept_chat_drafts.contains_key(&card));
    assert!(app.status.is_none(), "{:?}", app.status);
}

#[test]
fn a_chat_on_its_way_to_a_device_can_be_kept_here() {
    let Fixture {
        mut app,
        card,
        target,
        ..
    } = new_chat();
    write(&mut app, card, "Stay");

    // Before its window is up, it is simply kept, and the window that opens
    // after all is offered nothing.
    chat_runtime_mut(&mut app, card).placing = Some(Placing {
        device: "build".into(),
        offered: None,
    });
    drop(app.handle_chat_ui(Action::KeepChatHere(target)));
    assert!(chat_runtime(&app, card).placing.is_none());
    drop(app.handle_chat_ui(Action::DeviceWindowOpened(
        target,
        "build".into(),
        DeviceWindow(Ok("build".into())),
    )));
    assert!(chat_runtime(&app, card).placing.is_none());

    // Once it is offered, the window's answer settles it.
    let sent = offer(&mut app, target);
    drop(app.handle_chat_ui(Action::KeepChatHere(target)));
    assert!(
        chat_runtime(&app, card)
            .placing
            .as_ref()
            .unwrap()
            .cancelled()
    );
    drop(app.handle_chat_ui(Action::ChatHandedOver(
        target,
        "build".into(),
        sent,
        Ok(Answer::Unanswered),
    )));
    assert!(chat_runtime(&app, card).scope_refusal().is_none());
    assert_eq!(note(&app, card), "");
    assert_eq!(chat_runtime(&app, card).composer.text().trim_end(), "Stay");

    // Even when that window had it before it was asked back.
    let sent = offer(&mut app, target);
    drop(app.handle_chat_ui(Action::KeepChatHere(target)));
    drop(app.handle_chat_ui(Action::ChatHandedOver(
        target,
        "build".into(),
        sent,
        Ok(Answer::Taken),
    )));
    assert!(note(&app, card).contains("already opened on build"));
    assert_eq!(chat_runtime(&app, card).composer.text().trim_end(), "Stay");
    assert!(app.workspace.pending_close().is_none());
}

/// A new chat that a device was added for stays in the Connect dialog's care
/// until the device answers, and goes along with the next try.
// ProjectDirs uses the isolated XDG config directory on Linux.
#[cfg(target_os = "linux")]
#[test]
fn a_chat_waits_in_the_connect_dialog_until_its_device_is_reached() {
    const CHILD: &str = "CAGENTS_TEST_CONNECT_FOR_CHAT";
    const TEST: &str = "app::chat_ui::new_chat_scope_tests::a_chat_waits_in_the_connect_dialog_until_its_device_is_reached";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_STATE_HOME", root.path().join("state"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }
    let Fixture {
        mut app,
        card,
        target,
        ..
    } = new_chat();
    write(&mut app, card, "Run the build");
    crate::device::save(crate::device::Device {
        name: "build".into(),
        host: "me@build".into(),
        executable: "cagents".into(),
    })
    .unwrap();
    let dialog =
        |app: &Cagents| super::tests::texts(app.device_dialog(), iced::Size::new(1200.0, 800.0));
    let saved = || Message::Device(device_ui::Action::ConnectionSaved(Ok(None)));
    let placing = |app: &Cagents| chat_runtime(app, card).placing.is_some();
    drop(app.handle_chat_ui(Action::ConnectDevice(target)));
    drop(app.update(Message::Device(device_ui::Action::ConfigHost(
        "me@build".into(),
    ))));
    drop(app.update(Message::Device(device_ui::Action::ConfigName(
        "build".into(),
    ))));

    drop(app.update(saved()));
    assert!(placing(&app));
    drop(app.handle_chat_ui(Action::DeviceWindowOpened(
        target,
        "build".into(),
        DeviceWindow(Err(device_ui::OpenFailure::Other(
            "No answer from build.".into(),
        ))),
    )));
    assert!(!placing(&app));
    let texts = dialog(&app);
    assert!(
        texts.iter().any(|text| text == "No answer from build."),
        "{texts:?}"
    );
    // Said once, where it can be corrected.
    assert_eq!(note(&app, card), "");

    // The next try takes the chat along, and Cancel keeps it.
    drop(app.update(saved()));
    assert!(placing(&app));
    drop(app.update(Message::Device(device_ui::Action::Close)));
    assert!(!placing(&app));
    assert_eq!(
        chat_runtime(&app, card).composer.text().trim_end(),
        "Run the build"
    );

    drop(app.update(saved()));
    drop(app.handle_chat_ui(Action::DeviceWindowOpened(
        target,
        "build".into(),
        DeviceWindow(Ok("build".into())),
    )));
    assert!(
        chat_runtime(&app, card)
            .placing
            .as_ref()
            .is_some_and(|placing| placing.offered.is_some())
    );
}

#[test]
fn a_chat_being_placed_is_not_sent_or_moved_again() {
    let Fixture {
        mut app,
        shop,
        card,
        target,
        ..
    } = new_chat();
    write(&mut app, card, "Wait");
    chat_runtime_mut(&mut app, card).placing = Some(placing("build"));
    drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
    assert!(!app.chat_start_pending(card));
    assert_eq!(chat_runtime(&app, card).composer.text().trim_end(), "Wait");
    drop(app.handle_chat_ui(Action::ChooseProject(target, shop)));
    assert_eq!(drafts(&app).len(), 1);
    assert!(note(&app, card).contains("opening on build"));
}

fn received(project: Option<&str>) -> NewChat {
    NewChat {
        project: project.map(Into::into),
        provider: Provider::Claude,
        model: Some((Some("haiku".into()), None)),
        permission_mode: Some("plan".into()),
        text: "Profile the importer".into(),
    }
}

fn received_draft(app: &Cagents) -> &Runtime {
    drafts(app)
        .into_iter()
        .find(|runtime| runtime.composer.text().trim_end() == "Profile the importer")
        .expect("the chat opened here")
}

#[test]
fn a_received_chat_opens_in_the_project_of_the_same_name() {
    let Fixture { mut app, .. } = new_chat();
    assert!(
        app.open_received_chat(&received(Some("Web-Shop")))
            .is_some()
    );
    let runtime = received_draft(&app);
    assert_eq!(
        runtime.session.launch.recipe.working_directory,
        PathBuf::from(SHOP)
    );
    assert_eq!(
        draft_choice::get(&runtime.session),
        Some((Some("haiku".into()), None))
    );
    assert_eq!(
        app.portable_chat(runtime).permission_mode.as_deref(),
        Some("plan")
    );
    assert!(runtime.scope_refusal().is_none());
}

/// The permissions new chats start with here are no choice made for the chat,
/// so they never replace the ones set on the device it goes to.
#[test]
fn a_handed_over_chat_brings_only_permissions_chosen_for_it() {
    for provider in [Provider::Claude, Provider::Codex, Provider::Muse] {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        add_project(&mut app, "acme-api", API);
        let (loose, strict) = match provider {
            Provider::Codex => ("yolo", "readOnly"),
            _ => ("bypassPermissions", "manual"),
        };
        app.settings.set_chat_permission_mode(provider, loose);
        let card = draft_chat_in(&mut app, provider, Path::new(API));
        let carried = |app: &Cagents| app.portable_chat(chat_runtime(app, card)).permission_mode;
        assert_eq!(carried(&app), None, "{provider:?}");

        // Another chat changing what new ones start with chooses nothing here.
        app.settings.set_chat_permission_mode(provider, strict);
        assert_eq!(carried(&app), None, "{provider:?}");

        let target = chat_runtime(&app, card).target;
        drop(app.handle_chat_ui(Action::PermissionPicker(target, true)));
        drop(app.handle_chat_ui(Action::PermissionMode(target, strict.into())));
        assert_eq!(carried(&app).as_deref(), Some(strict), "{provider:?}");
    }
}

/// A chat whose permissions this device doesn't offer never falls back to a
/// freer default of the device's.
#[test]
fn a_received_chat_never_gains_permissions_it_was_not_given() {
    let Fixture { mut app, .. } = new_chat();
    app.settings.new_agents.start_with = crate::settings::StartWith::Fixed;
    app.settings
        .set_chat_permission_mode(Provider::Claude, "bypassPermissions");
    let mut chat = received(Some("web-shop"));
    chat.permission_mode = Some("futureMode".into());
    assert!(app.open_received_chat(&chat).is_some());
    assert!(received_draft(&app).must_choose_permission_mode());

    let Fixture { mut app, .. } = new_chat();
    chat.permission_mode = Some("manual".into());
    assert!(app.open_received_chat(&chat).is_some());
    let runtime = received_draft(&app);
    assert!(runtime.draft_mode_chosen);
    assert_eq!(
        app.portable_chat(runtime).permission_mode.as_deref(),
        Some("manual")
    );
}

#[test]
fn a_received_chat_whose_project_is_not_here_asks_before_it_is_sent() {
    let Fixture { mut app, shop, .. } = new_chat();
    assert!(
        app.open_received_chat(&received(Some("elsewhere")))
            .is_some()
    );
    let runtime = received_draft(&app);
    let (card, target) = (runtime.target.card, runtime.target);
    assert!(saved_project_unchosen(&app, card));
    assert_eq!(
        runtime.scope_picker.as_ref().map(|picker| picker.kind),
        Some(ScopeKind::Project)
    );
    assert!(note(&app, card).contains("elsewhere isn't open"));
    drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
    assert!(!app.chat_start_pending(card));

    drop(app.handle_chat_ui(Action::ChooseProject(target, shop)));
    let runtime = received_draft(&app);
    assert!(runtime.scope_refusal().is_none());
    assert_eq!(
        runtime.session.launch.recipe.working_directory,
        PathBuf::from(SHOP)
    );
}

#[test]
fn a_received_chat_says_which_of_its_choices_this_device_lacks() {
    let Fixture { mut app, shop, .. } = new_chat();
    let says = |app: &mut Cagents, chat: &NewChat| {
        drop(app.open_received_chat(chat).expect("it opens"));
        let card = received_draft(app).target.card;
        let said = note(app, card).to_owned();
        write(app, card, "");
        said
    };
    app.sidebar_model
        .projects
        .iter_mut()
        .find(|project| project.id == shop)
        .unwrap()
        .unreachable = Some("gone".into());
    assert!(says(&mut app, &received(Some("web-shop"))).contains("can't be read"));
    add_project(&mut app, "web-shop", "/workspace/other-shop");
    assert!(says(&mut app, &received(Some("web-shop"))).contains("More than one project"));
}

/// The files a handoff in `directory` has left there, by how far it is.
fn handoffs(directory: &Path) -> Vec<String> {
    std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            path.extension().unwrap().to_str().unwrap().to_owned()
        })
        .collect()
}

#[test]
fn a_chat_left_for_this_window_is_saved_before_its_source_hears() {
    use cosmic::iced::futures::StreamExt;

    let Fixture { mut app, .. } = new_chat();
    let directory = tempfile::tempdir().unwrap();
    let handoff = tempfile::tempdir().unwrap();
    let (writer, _) = crate::session::SessionRuntime::open(
        directory.path().join("state.sqlite3"),
        crate::model::BootId::new("received-chat"),
    )
    .unwrap();
    app.session = Some(writer);
    app.workspace_model.identity = uuid::Uuid::new_v4();
    let offered = new_chat::offer(handoff.path(), "main", &received(Some("web-shop"))).unwrap();

    let [opened, answered] = app.receive_new_chat_from(handoff.path(), "main");
    // What opens it may start a provider's reads, so only the answer runs.
    drop(opened);
    let card = received_draft(&app).target.card;
    assert_eq!(handoffs(handoff.path()), ["claimed"]);

    let executor = tokio::runtime::Runtime::new().unwrap();
    executor.block_on(async {
        let mut answered = iced::runtime::task::into_stream(answered).expect("an answer");
        while answered.next().await.is_some() {}
    });
    assert_eq!(handoffs(handoff.path()), ["taken"]);
    let answer = offered
        .answer(Duration::ZERO, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(answer, Answer::Taken);
    let saved = app.session.as_ref().unwrap().operation_store();
    assert!(saved.load_card(card, None).unwrap().is_some());
}

/// A device lists its projects before their checkouts, and a chat placed
/// between the two could work in the wrong folder (#9115).
#[test]
fn a_devices_window_takes_no_chat_until_it_has_read_the_checkouts() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let directory = tempfile::tempdir().unwrap();
    let (writer, _) = crate::session::SessionRuntime::open(
        directory.path().join("state.sqlite3"),
        crate::model::BootId::new("device-reception"),
    )
    .unwrap();
    app.session = Some(writer);
    app.workspace_model.identity = uuid::Uuid::new_v4();
    let api = add_project(&mut app, "acme-api", API);
    let shop = add_project(&mut app, "web-shop", "/workspace/web-shop");
    let on_device =
        |app: &Cagents, waited: u64| app.new_chat_reception_in(Duration::from_secs(waited), true);
    let place = |app: &Cagents, id: ProjectId| {
        let mut projects = app.sidebar_model.projects.iter();
        projects.position(|project| project.id == id).unwrap()
    };

    assert_eq!(on_device(&app, 0), Reception::Wait);
    // As long as it waits for the projects themselves, and no longer.
    assert_eq!(on_device(&app, 16), Reception::Open);
    // This computer's windows read their own.
    assert_eq!(
        app.new_chat_reception_in(Duration::ZERO, false),
        Reception::Open
    );

    // By then only an ordinary checkout's key says which folder it is.
    let slow = place(&app, shop);
    let project = &mut app.sidebar_model.projects[slow];
    let rows = std::mem::take(&mut project.worktrees);
    let key = std::mem::replace(&mut project.repository, "/super/.git/modules/shop".into());
    assert!(checkout_unread(project));
    project.repository = "/workspace/web-shop/.git".into();
    assert!(!checkout_unread(project));
    project.repository = key;
    project.worktrees = rows;

    let read = place(&app, api);
    app.sidebar_model.projects[read].primary = Some(API.into());
    assert_eq!(on_device(&app, 0), Reception::Wait);
    // One the device can't read has nothing more to wait for.
    let gone = place(&app, shop);
    app.sidebar_model.projects[gone].unreachable = Some("Its disk isn't mounted.".into());
    assert_eq!(on_device(&app, 0), Reception::Open);
}

#[test]
fn a_window_takes_no_chat_until_it_knows_its_projects() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let directory = tempfile::tempdir().unwrap();
    let (writer, _) = crate::session::SessionRuntime::open(
        directory.path().join("state.sqlite3"),
        crate::model::BootId::new("reception"),
    )
    .unwrap();
    app.session = Some(writer);
    let refusal =
        |app: &Cagents, waited: u64| match app.new_chat_reception(Duration::from_secs(waited)) {
            Reception::Refuse(reason) => reason,
            other => panic!("{other:?}"),
        };

    // Saved projects may be out of date until its device answers.
    let api = add_project(&mut app, "acme-api", API);
    assert_eq!(app.new_chat_reception(Duration::ZERO), Reception::Wait);
    assert!(refusal(&app, 16).contains("isn't connected"));
    app.workspace_model.identity = uuid::Uuid::new_v4();
    assert_eq!(app.new_chat_reception(Duration::ZERO), Reception::Open);

    // It is closing, and may yet stay.
    app.window_exit.update_prepared = true;
    assert_eq!(app.new_chat_reception(Duration::ZERO), Reception::Wait);
    app.window_exit.update_prepared = false;

    app.sidebar_model
        .projects
        .iter_mut()
        .find(|project| project.id == api)
        .unwrap()
        .unreachable = Some("Its disk isn't mounted.".into());
    assert!(refusal(&app, 0).contains("can be read"));
    app.sidebar_model.projects.clear();
    assert!(refusal(&app, 0).contains("No project is open"));

    // The source keeps the chat, and is told why at once.
    let handoff = tempfile::tempdir().unwrap();
    let offered = new_chat::offer(handoff.path(), "main", &received(None)).unwrap();
    drop(app.receive_new_chat_from(handoff.path(), "main"));
    assert!(drafts(&app).is_empty());
    let answer = offered
        .answer(Duration::ZERO, &AtomicBool::new(false))
        .unwrap();
    assert!(matches!(answer, Answer::Refused(reason) if reason.contains("No project is open")));
}

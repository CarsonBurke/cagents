use super::new_chat_scope::*;
use super::tests::{
    chat_runtime, chat_runtime_mut, draft_chat_in, live_chat_for_provider, permission_key, submit,
};
use super::*;
use crate::app::sidebar::{SidebarProject, SidebarWorktree};
use crate::instance::new_chat::NewChat;
use crate::model::WorktreeId;
use crate::repository::RepositoryId;

const API: &str = "/workspace/acme-api";
const SHOP: &str = "/workspace/web-shop";

fn add_project(app: &mut Cagents, name: &str, root: &str) -> ProjectId {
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

fn note(app: &Cagents, card: CardId) -> &str {
    chat_runtime(app, card).composer_note().unwrap_or_default()
}

#[test]
fn a_new_chat_names_its_project_and_device_until_it_starts() {
    let Fixture { mut app, card, .. } = new_chat();
    let scope = app.new_chat_scope(chat_runtime(&app, card)).unwrap();
    assert_eq!(scope.project.as_deref(), Some("acme-api"));
    assert!(scope.local);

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
    chat_runtime_mut(&mut app, card).project_unchosen = true;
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

#[test]
fn a_chat_going_to_another_device_closes_here_only_once_it_is_open_there() {
    let Fixture {
        mut app,
        card,
        target,
        ..
    } = new_chat();
    let hand_over = |app: &mut Cagents, sent: &str, result| {
        chat_runtime_mut(app, card).placing = Some("build".into());
        drop(app.handle_chat_ui(Action::ChatHandedOver(
            target,
            "build".into(),
            sent.into(),
            result,
        )));
    };
    write(&mut app, card, "Run the build");
    let sent = chat_runtime(&app, card).composer.text();

    // Never taken, or perhaps taken: it stays, and says so.
    hand_over(&mut app, &sent, Ok(false));
    assert!(note(&app, card).contains("couldn't open this chat"));
    hand_over(&mut app, &sent, Err("lost".into()));
    assert!(note(&app, card).contains("Couldn't confirm"));
    assert_eq!(chat_runtime(&app, card).composer.text(), sent);
    assert!(chat_runtime(&app, card).placing.is_none());

    // Edited meanwhile: the edit is only here.
    hand_over(&mut app, "Run", Ok(true));
    assert!(note(&app, card).contains("stayed here"));

    hand_over(&mut app, &sent, Ok(true));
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
fn a_chat_being_placed_is_not_sent_or_moved_again() {
    let Fixture {
        mut app,
        shop,
        card,
        target,
        ..
    } = new_chat();
    write(&mut app, card, "Wait");
    chat_runtime_mut(&mut app, card).placing = Some("build".into());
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
    assert!(!runtime.project_unchosen);
    assert!(runtime.scope_refusal().is_none());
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
    assert!(runtime.project_unchosen);
    assert_eq!(
        runtime.scope_picker.as_ref().map(|picker| picker.kind),
        Some(ScopeKind::Project)
    );
    assert!(note(&app, card).contains("elsewhere isn't open"));
    drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
    assert!(!app.chat_start_pending(card));

    drop(app.handle_chat_ui(Action::ChooseProject(target, shop)));
    let runtime = received_draft(&app);
    assert!(!runtime.project_unchosen);
    assert_eq!(
        runtime.session.launch.recipe.working_directory,
        PathBuf::from(SHOP)
    );
}

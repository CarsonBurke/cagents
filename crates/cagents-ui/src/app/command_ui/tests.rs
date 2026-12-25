use super::*;
use crate::commands::Accepts;

fn summary(name: &str) -> Summary {
    Summary {
        id: uuid::Uuid::new_v4(),
        revision: 1,
        name: name.into(),
        description: String::new(),
        accepts: Accepts::Nothing,
        input_label: None,
        providers: vec![crate::agent::Provider::Claude],
        created_by: crate::commands::CreatedBy::User,
        updated_at: 0,
        last_run_at: None,
    }
}

fn app() -> Cagents {
    crate::app::tests::context_inspector_test_app(false)
}

#[test]
fn changes_during_a_read_read_once_more_after_it() {
    let mut app = app();
    let _ = app.update_commands(Action::Changed);
    assert!(app.commands.reading);
    let _ = app.update_commands(Action::Changed);
    let _ = app.update_commands(Action::Changed);
    assert!(app.commands.stale);

    let _ = app.update_commands(Action::Read(Arc::new(Ok(vec![summary("Review")]))));
    assert_eq!(app.commands.catalog, Catalog::Read);
    assert_eq!(app.commands.rows.len(), 1);
    // The changes it missed are read now, once.
    assert!(app.commands.reading);
    assert!(!app.commands.stale);
}

#[test]
fn a_failed_read_keeps_the_commands_last_read() {
    let mut app = app();
    let _ = app.update_commands(Action::Changed);
    let _ = app.update_commands(Action::Read(Arc::new(Err("daemon down".into()))));
    assert_eq!(app.commands.catalog, Catalog::Failed("daemon down".into()));

    let _ = app.update_commands(Action::Changed);
    let _ = app.update_commands(Action::Read(Arc::new(Ok(vec![summary("Review")]))));
    let _ = app.update_commands(Action::Changed);
    let _ = app.update_commands(Action::Read(Arc::new(Err("daemon down".into()))));
    assert_eq!(app.commands.catalog, Catalog::Read);
    assert_eq!(app.commands.rows[0].name, "Review");
}

#[test]
fn proposals_waiting_are_counted_through_the_shared_approval_reader() {
    let mut app = app();
    app.refresh_ui.focused = true;
    let _ = app.command_requests_changed();
    assert!(app.automation_approval.reading());
    let _ = app.update_automation_approval(super::super::automation_approval::Action::Read {
        generation: 1,
        result: Arc::new(Ok(super::super::automation_approval::Pending::default())),
    });
    assert!(!app.automation_approval.reading());
    assert_eq!(app.commands.pane.pending_proposals(), 0);
}

#[test]
fn the_commands_view_shows_until_the_pane_goes_back_to_automations() {
    let mut app = app();
    app.commands.catalog = Catalog::Read;
    let _ = app.show_commands();
    assert!(app.automation_ui.shows_commands());
    assert_eq!(
        app.automation_ui.section(),
        crate::automation_ui::Section::Commands
    );
    let pane = app
        .workspace
        .focused()
        .expect("the Commands view is focused");
    let card = app.card_state(pane).unwrap();
    assert_eq!(app.card_display_title(card), "Commands");
    assert_eq!(
        app.card_labels(Some(&CardKind::Automations)).type_label,
        "Commands"
    );
    let _ = app.update_commands(Action::Pane(crate::command_ui::Action::Show(
        crate::automation_ui::Section::Automations,
    )));
    assert!(!app.automation_ui.shows_commands());
    assert_eq!(
        app.automation_ui.section(),
        crate::automation_ui::Section::Automations
    );
    let card = app.card_state(pane).unwrap();
    assert_eq!(app.card_display_title(card), "Automations");
    assert_eq!(
        app.card_labels(Some(&CardKind::Automations)).type_label,
        "Automations"
    );

    // Switching from Commands to Run history updates the single section state.
    let _ = app.show_commands();
    assert!(app.automation_ui.shows_commands());
    let _ = app.update_commands(Action::Pane(crate::command_ui::Action::Show(
        crate::automation_ui::Section::RunHistory,
    )));
    assert_eq!(
        app.automation_ui.section(),
        crate::automation_ui::Section::RunHistory
    );
    assert!(!app.automation_ui.shows_commands());
}

/// Its chat is found by the session it had, wherever the window keeps it.
#[test]
fn a_past_run_finds_the_chat_of_an_agent_closed_since() {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let state = app.durable.cards[0].clone();
    let session = notification_ui::card_session(&state);
    assert!(session.is_some());
    let agent = AgentId::from_uuid(state.id.as_uuid());
    assert_eq!(app.closed_agent_session(agent), None, "it is still open");

    app.card_state_mut(state.id).unwrap().existence = Existence::Closed {
        tombstone: crate::model::Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: None,
        },
    };
    assert_eq!(app.closed_agent_session(agent), session);

    let mut other = state.clone();
    other.id = CardId::new();
    let agent = AgentId::from_uuid(other.id.as_uuid());
    assert_eq!(app.closed_agent_session(agent), None);
    app.recently_closed.push((other, None));
    assert_eq!(app.closed_agent_session(agent), session);
}

#[test]
fn a_past_run_whose_agent_is_gone_says_so() {
    let mut app = app();
    drop(app.command_pane_effect(Some(Effect::OpenAgent(AgentId::new()))));
    assert!(app.status.is_some());
}

/// New command, chosen while the pane is already in front, leaves the keyboard
/// on the command's name rather than on the pane it is in.
#[test]
fn a_new_commands_name_keeps_the_keyboard_in_a_pane_already_open() {
    let mut app = app();
    app.commands.catalog = Catalog::Read;
    drop(app.show_commands());
    drop(app.workspace.resize_viewport(1600.0));
    let mut window = crate::app::tests::Keyboard::new(&mut app);
    let task = window.app.new_command();
    window.run(task);
    assert_eq!(window.focused(), Some(crate::command_ui::name_id()));
}

/// While the automations that run a command are read again, what was read
/// before isn't said, and an answer to an earlier read doesn't stand in.
#[test]
fn only_the_newest_read_says_which_automations_run_a_command() {
    let mut app = app();
    let command = uuid::Uuid::new_v4();
    let answer = |names: &[&str]| {
        let followers: Vec<_> = names
            .iter()
            .map(|&name| Follower {
                name: name.to_owned(),
                enabled: true,
                wont_start: None,
            })
            .collect();
        Arc::new(Ok(Users::from([(command, followers)])))
    };
    let _ = app.read_command_users();
    let first = app.commands.users_read;
    let _ = app.update_commands(Action::Users(first, answer(&[])));
    assert_eq!(app.commands.users(command), Some(&[][..]));

    let _ = app.read_command_users();
    assert_eq!(app.commands.users(command), None);
    let _ = app.update_commands(Action::Users(first, answer(&[])));
    assert_eq!(app.commands.users(command), None);
    let newest = app.commands.users_read;
    let _ = app.update_commands(Action::Users(newest, answer(&["Nightly"])));
    assert_eq!(app.commands.users(command).unwrap()[0].name, "Nightly");

    let _ = app.read_command_users();
    let _ = app.update_commands(Action::Users(app.commands.users_read, answer(&["Nightly"])));
    // With no command open nobody is about to change one.
    let read = app.commands.users_read;
    let changed = crate::app::notification_ui::Action::AutomationsChanged;
    drop(app.update_notifications(changed.clone()));
    assert_eq!(app.commands.users_read, read);
    // With one open it is read again, and what was read stays until then.
    let _ = app.commands.pane.edit_saved(command);
    drop(app.update_notifications(changed));
    assert_eq!(app.commands.users_read, read + 1);
    assert_eq!(app.commands.users(command).unwrap()[0].name, "Nightly");

    let failed = Arc::new(Err("daemon down".into()));
    let _ = app.update_commands(Action::Users(app.commands.users_read, failed));
    assert_eq!(app.commands.users(command), None);
}

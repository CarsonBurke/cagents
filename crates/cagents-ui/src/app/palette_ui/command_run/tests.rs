use super::*;
use crate::github_identity::GitHubRepoKey;

fn summary(name: &str, accepts: Accepts, input_label: Option<&str>) -> Summary {
    Summary {
        id: Uuid::from_u128(name.len() as u128),
        revision: 1,
        name: name.into(),
        description: String::new(),
        accepts,
        input_label: input_label.map(str::to_owned),
        providers: vec![crate::agent::Provider::Claude],
        created_by: crate::commands::CreatedBy::User,
        updated_at: 0,
        last_run_at: None,
    }
}

fn chosen(name: &str, accepts: Accepts, input_label: Option<&str>) -> Chosen {
    Chosen::from_summary(&summary(name, accepts, input_label))
}

fn app_with(commands: Vec<Summary>) -> Cagents {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.commands.rows = commands;
    app.commands.catalog = crate::command_ui::Catalog::Read;
    app
}

fn flow(app: &Cagents) -> &Flow {
    app.palette
        .command_run
        .as_ref()
        .expect("a run is on screen")
}

fn finish(app: &mut Cagents, response: Response) {
    let key = flow(app).last.as_ref().unwrap().idempotency_key;
    let _ = app.update_command_run(Action::Finished {
        key,
        result: Arc::new(Ok(response)),
    });
}

#[test]
fn a_row_says_what_the_command_runs_on_or_asks_for() {
    let here = Context {
        project: Some("/work/app".into()),
        label: Some("app · main".into()),
        pull_request: Some(42),
    };
    let review = summary("Review", Accepts::PullRequest, None);
    assert_eq!(detail(&review, &here), "PR #42");
    assert_eq!(detail(&review, &Context::default()), "Needs a pull request");
    let triage = summary("Triage", Accepts::Issue, Some("Focus"));
    assert_eq!(
        detail(&triage, &here),
        "Needs an issue · Asks for \u{201c}Focus\u{201d}"
    );
    let tidy = summary("Tidy", Accepts::Nothing, None);
    assert_eq!(detail(&tidy, &here), "app · main");
    let ask = summary("Ask", Accepts::Nothing, Some("Question"));
    assert_eq!(
        detail(&ask, &here),
        "app · main · Asks for \u{201c}Question\u{201d}"
    );
    // With nothing to run on yet, the row says what the command does.
    let mut tidy = tidy;
    tidy.description = "Tidies the workspace".into();
    assert_eq!(detail(&tidy, &Context::default()), "Tidies the workspace");
}

#[test]
fn a_command_on_the_worktrees_pull_request_runs_without_asking() {
    let context = Context {
        project: Some("/work/app".into()),
        label: None,
        pull_request: Some(42),
    };
    let flow = Flow::new(
        chosen("Review", Accepts::PullRequest, None),
        context.clone(),
    );
    assert!(!flow.asks());
    let request = flow.request().unwrap();
    assert_eq!(request.subject.unwrap().number, 42);
    assert_eq!(request.project, context.project);
    assert_eq!(request.account, None);

    let flow = Flow::new(
        chosen("Review", Accepts::PullRequest, None),
        Context::default(),
    );
    assert!(flow.asks());
    assert!(matches!(flow.stage, Stage::Asking(None)));
}

#[test]
fn what_a_command_asks_for_is_checked_before_it_is_sent() {
    let mut flow = Flow::new(
        chosen("Triage", Accepts::Issue, Some("Focus")),
        Context::default(),
    );
    assert_eq!(flow.request().unwrap_err(), "Enter an issue number or link");
    flow.subject = "17".into();
    assert_eq!(flow.request().unwrap_err(), "Enter focus");
    flow.input = "x".repeat(MAX_INPUT_BYTES + 1);
    assert!(flow.request().unwrap_err().starts_with("Keep it under"));
    flow.input = "flaky tests".into();
    let request = flow.request().unwrap();
    assert_eq!(request.input.as_deref(), Some("flaky tests"));
    // Each attempt is a new run; a retry of one resends its key.
    assert_ne!(
        request.idempotency_key,
        flow.request().unwrap().idempotency_key
    );
}

#[test]
fn slash_lists_saved_commands_and_the_ways_to_make_them() {
    let mut app = app_with(vec![
        summary("Review", Accepts::PullRequest, None),
        summary("Tidy up", Accepts::Nothing, None),
    ]);
    let _ = app.update_palette(super::super::Action::OpenCommands);
    assert_eq!(app.palette.query.as_deref(), Some("/"));
    assert!(app.palette_shows_commands());
    let labels: Vec<_> = app
        .palette_entries()
        .into_iter()
        .map(|(label, _, _)| label)
        .collect();
    for label in ["Review", "Tidy up", "New command…", "Manage commands"] {
        assert!(
            labels.iter().any(|candidate| candidate == label),
            "{labels:?}"
        );
    }
    assert!(
        labels.iter().all(|label| label != "Open settings"),
        "`/` lists only commands: {labels:?}"
    );
    let _ = app.update_palette(super::super::Action::Query("/tidy".into()));
    assert_eq!(app.palette_entries()[0].0, "Tidy up");

    // Pressed again, the header control closes it.
    let _ = app.update_palette(super::super::Action::OpenCommands);
    assert!(app.palette.query.is_none());

    // From the palette's actions, it goes to the commands.
    let _ = app.update_palette(super::super::Action::Open);
    let _ = app.update_palette(super::super::Action::Query(">".into()));
    let _ = app.update_palette(super::super::Action::OpenCommands);
    assert_eq!(app.palette.query.as_deref(), Some("/"));
}

#[test]
fn choosing_a_command_that_needs_nothing_starts_it_in_the_palette() {
    let tidy = summary("Tidy up", Accepts::Nothing, None);
    let mut app = app_with(vec![tidy.clone()]);
    let _ = app.update_palette(super::super::Action::OpenCommands);
    let _ = app.update_palette(super::super::Action::Run(MessageBox(Box::new(
        Message::Palette(super::super::Action::SavedCommand(Action::Choose(tidy.id))),
    ))));
    assert!(
        app.palette.query.is_some(),
        "the palette stays to show the run"
    );
    assert!(matches!(flow(&app).stage, Stage::Running));
    assert_eq!(
        app.settings.palette_recents.first().map(String::as_str),
        Some(format!("saved-command:{}", tidy.id).as_str())
    );
}

#[test]
fn a_refusal_offers_its_way_forward_and_escape_steps_back() {
    let tidy = summary("Tidy up", Accepts::Nothing, None);
    let mut app = app_with(vec![tidy.clone()]);
    let _ = app.update_palette(super::super::Action::OpenCommands);
    let _ = app.update_command_run(Action::Choose(tidy.id));
    finish(
        &mut app,
        Response::Refused(RunError::UnknownRepository {
            repository: GitHubRepoKey {
                host: "github.com".into(),
                port: None,
                owner: "acme".into(),
                name: "app".into(),
            },
        }),
    );
    assert!(matches!(flow(&app).stage, Stage::Refused(_)));
    assert!(matches!(
        app.command_run_primary(),
        Some(Action::OpenProject)
    ));
    let escape = keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(keyboard::key::Named::Escape),
        modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    };
    assert!(app.palette_key_event(&escape).is_some());
    assert!(app.palette.command_run.is_none());
    assert!(app.palette.query.is_some(), "back to the list, not closed");
}

#[test]
fn shift_enter_edits_the_selected_command_instead_of_running_it() {
    let tidy = summary("Tidy up", Accepts::Nothing, None);
    let mut app = app_with(vec![tidy.clone()]);
    let _ = app.update_palette(super::super::Action::OpenCommands);
    assert_eq!(app.selected_saved_command(), Some(tidy.id));
    let shift_enter = keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(keyboard::key::Named::Enter),
        modified_key: keyboard::Key::Named(keyboard::key::Named::Enter),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Enter),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::SHIFT,
        text: None,
        repeat: false,
    };
    assert!(app.palette_key_event(&shift_enter).is_some());
    assert!(app.palette.query.is_none(), "the palette closes");
    assert!(app.palette.command_run.is_none(), "nothing ran");
    assert!(app.commands.shown(), "the Commands view opens on it");
}

#[test]
fn no_eligible_account_offers_the_first_to_free_up() {
    let account: AccountId = "claude/system".parse().unwrap();
    let (_, detail, options) = refusal(
        &RunError::NoEligibleAccount {
            earliest: Some(crate::commands::AccountReset {
                provider: crate::agent::Provider::Claude,
                account: account.clone(),
                reset_ms: 0,
            }),
        },
        &[],
    );
    assert!(detail.is_some());
    // Enter takes the first: the accounts, never running past a limit.
    assert!(matches!(&options[0].1, Action::OpenAccounts));
    let (label, _) = options
        .iter()
        .find(|(_, action)| matches!(action, Action::RunAnyway(id) if *id == account))
        .expect("running on the first to free up is offered");
    assert!(!label.contains("claude/system"), "{label}");
}

#[test]
fn a_stale_reread_does_not_start_a_later_run() {
    let tidy = summary("Tidy up", Accepts::Nothing, None);
    let mut app = app_with(vec![tidy.clone()]);
    let _ = app.update_palette(super::super::Action::OpenCommands);
    let _ = app.update_command_run(Action::Choose(tidy.id));
    finish(
        &mut app,
        Response::Refused(RunError::CommandChanged {
            current_revision: 2,
        }),
    );
    // The list still has revision 1, so it reads the command again.
    let _ = app.update_command_run(Action::RunUpdated(2));
    assert!(matches!(flow(&app).stage, Stage::Running));
    let earlier = flow(&app).last.as_ref().unwrap().idempotency_key;

    // The reader goes back and runs it afresh before the read answers.
    let _ = app.update_command_run(Action::Back);
    let _ = app.update_command_run(Action::Choose(tidy.id));
    let current = flow(&app).last.as_ref().unwrap().idempotency_key;
    assert_ne!(earlier, current);
    let _ = app.update_command_run(Action::Reread {
        key: earlier,
        result: Arc::new(Err("late".into())),
    });
    assert!(matches!(flow(&app).stage, Stage::Running), "ignored");
    assert_eq!(flow(&app).last.as_ref().unwrap().idempotency_key, current);

    let _ = app.update_command_run(Action::Reread {
        key: current,
        result: Arc::new(Err("The daemon stopped".into())),
    });
    assert!(matches!(flow(&app).stage, Stage::Failed(_)));
}

#[test]
fn done_closes_the_palette() {
    let tidy = summary("Tidy up", Accepts::Nothing, None);
    let mut app = app_with(vec![tidy.clone()]);
    let _ = app.update_palette(super::super::Action::OpenCommands);
    let _ = app.update_command_run(Action::Choose(tidy.id));
    let _ = app.update_command_run(Action::Done);
    assert!(app.palette.command_run.is_none());
    assert!(app.palette.query.is_none());
}

#[test]
fn a_late_reply_to_an_earlier_run_is_ignored_and_a_closed_palette_hears_it_as_a_notice() {
    let tidy = summary("Tidy up", Accepts::Nothing, None);
    let mut app = app_with(vec![tidy.clone()]);
    let _ = app.update_palette(super::super::Action::OpenCommands);
    let _ = app.update_command_run(Action::Choose(tidy.id));
    let _ = app.update_command_run(Action::Finished {
        key: Uuid::from_u128(99),
        result: Arc::new(Ok(Response::Refused(RunError::NoFocusedProject))),
    });
    assert!(matches!(flow(&app).stage, Stage::Running));

    let key = flow(&app).last.as_ref().unwrap().idempotency_key;
    let _ = app.update_palette(super::super::Action::Close);
    assert!(app.palette.command_run.is_none());
    let _ = app.update_command_run(Action::Finished {
        key,
        result: Arc::new(Err("The daemon stopped".into())),
    });
    assert!(app.status.is_some());
}

#[test]
fn a_failed_start_retries_with_the_same_key() {
    let tidy = summary("Tidy up", Accepts::Nothing, None);
    let mut app = app_with(vec![tidy.clone()]);
    let _ = app.update_palette(super::super::Action::OpenCommands);
    let _ = app.update_command_run(Action::Choose(tidy.id));
    let key = flow(&app).last.as_ref().unwrap().idempotency_key;
    let _ = app.update_command_run(Action::Finished {
        key,
        result: Arc::new(Err("timed out".into())),
    });
    assert!(matches!(flow(&app).stage, Stage::Failed(_)));
    assert!(matches!(app.command_run_primary(), Some(Action::Retry)));
    let _ = app.update_command_run(Action::Retry);
    assert!(matches!(flow(&app).stage, Stage::Running));
    assert_eq!(flow(&app).last.as_ref().unwrap().idempotency_key, key);
}

#[test]
fn a_daemon_refusal_of_what_was_entered_asks_again() {
    let triage = summary("Triage", Accepts::Issue, None);
    let mut app = app_with(vec![triage.clone()]);
    let _ = app.update_palette(super::super::Action::OpenCommands);
    let _ = app.update_command_run(Action::Choose(triage.id));
    assert!(matches!(flow(&app).stage, Stage::Asking(None)));
    let _ = app.update_command_run(Action::Subject("12".into()));
    let _ = app.update_command_run(Action::Submit);
    finish(
        &mut app,
        Response::Refused(RunError::InvalidRequest("No issue #12 in acme/app".into())),
    );
    assert!(matches!(
        &flow(&app).stage,
        Stage::Asking(Some(reason)) if reason.contains("#12")
    ));
}

#[test]
fn a_link_from_another_repository_is_not_sent_with_the_selected_project() {
    let context = Context {
        project: Some("/work/app".into()),
        label: None,
        pull_request: None,
    };
    let mut flow = Flow::new(
        chosen("Review", Accepts::PullRequest, None),
        context.clone(),
    );
    flow.subject = "https://github.com/acme/other/pull/9".into();
    let request = flow.request().unwrap();
    assert!(request.subject.unwrap().repository.is_some());
    assert_eq!(
        request.project, None,
        "the daemon finds the link's own project"
    );

    // A number is in the selected project.
    flow.subject = "9".into();
    assert_eq!(flow.request().unwrap().project, context.project);

    // A project the reader chose goes with a link too.
    flow.subject = "https://github.com/acme/other/pull/9".into();
    flow.project = Some("/work/other".into());
    assert_eq!(flow.request().unwrap().project, flow.project);
}

#[test]
fn enter_held_on_the_list_does_not_answer_the_run_it_chose() {
    let triage = summary("Triage", Accepts::Issue, None);
    let mut app = app_with(vec![triage.clone()]);
    let _ = app.update_palette(super::super::Action::OpenCommands);
    assert_eq!(app.selected_saved_command(), Some(triage.id));
    let enter = |repeat| {
        crate::app::tests::KeyPress::named(keyboard::key::Named::Enter)
            .code(keyboard::key::Code::Enter)
            .repeat(repeat)
            .event()
    };
    assert!(app.palette_key_event(&enter(false)).is_some());
    assert!(matches!(flow(&app).stage, Stage::Asking(None)));
    // The repeats reach the run before its field takes the keyboard.
    for _ in 0..3 {
        assert!(app.palette_key_event(&enter(true)).is_some());
    }
    assert!(
        matches!(flow(&app).stage, Stage::Asking(None)),
        "the held Enter submitted nothing yet: {:?}",
        flow(&app).stage
    );
    // A press made on the run answers it, and so do its own repeats.
    assert!(app.palette_key_event(&enter(false)).is_some());
    assert!(matches!(flow(&app).stage, Stage::Asking(Some(_))));
    assert!(app.palette_key_event(&enter(true)).is_some());
    assert!(matches!(flow(&app).stage, Stage::Asking(Some(_))));
}

#[test]
fn enter_held_on_one_palette_page_chooses_nothing_on_the_next() {
    let tidy = summary("Tidy up", Accepts::Nothing, None);
    let mut app = app_with(vec![tidy.clone()]);
    let _ = app.update_palette(super::super::Action::Open);
    let enter = |repeat| {
        crate::app::tests::KeyPress::named(keyboard::key::Named::Enter)
            .code(keyboard::key::Code::Enter)
            .repeat(repeat)
            .event()
    };
    // The Enter that chose an entry opening the commands, on the page
    // before them.
    assert!(app.held_key.admits(
        &enter(false),
        crate::app::held_key::Surface::Palette(app.palette.page())
    ));
    let _ = app.update_palette(super::super::Action::OpenCommands);
    assert_eq!(app.selected_saved_command(), Some(tidy.id));
    assert!(app.palette_key_event(&enter(true)).is_some());
    assert!(app.palette.command_run.is_none(), "nothing ran");
    assert!(app.palette.query.is_some(), "the commands stay open");
    assert!(app.palette_key_event(&enter(false)).is_some());
    assert!(
        matches!(flow(&app).stage, Stage::Running),
        "a press of its own runs it"
    );
}

/// Presses `event` in the open palette as the window does: the palette's
/// widgets answer it first, with keyboard focus on `focus`, and then the
/// window hears the key, captured or not, after their messages.
fn press_in_palette(app: &mut Cagents, focus: widget::Id, event: keyboard::Event) {
    use iced::{
        Size,
        advanced::{clipboard, widget::operation::Outcome},
        futures::{StreamExt, executor::block_on},
        mouse,
        runtime::user_interface::{Cache, UserInterface},
    };

    let mut renderer = crate::app::tests::headless_renderer();
    let (messages, statuses) = {
        let surface = app.palette_surface().expect("the palette is open");
        let mut ui = UserInterface::build(
            surface,
            Size::new(800.0, 600.0),
            Cache::default(),
            &mut renderer,
        );
        let mut stream =
            iced::runtime::task::into_stream(iced::widget::operation::focus::<Message>(focus))
                .expect("a focus operation");
        while let Some(action) = block_on(stream.next()) {
            if let iced::runtime::Action::Widget(mut operation) = action {
                loop {
                    ui.operate(&renderer, operation.as_mut());
                    match operation.finish() {
                        Outcome::Chain(next) => operation = next,
                        _ => break,
                    }
                }
            }
        }
        let mut messages = Vec::new();
        let (_, statuses) = ui.update(
            &[iced::Event::Keyboard(event.clone())],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        (messages, statuses)
    };
    for message in messages {
        drop(app.update(message));
    }
    drop(app.update(Message::KeyEvent {
        event,
        captured: statuses == [iced::event::Status::Captured],
    }));
}

fn enter_press(modifiers: keyboard::Modifiers) -> keyboard::Event {
    crate::app::tests::KeyPress::named(keyboard::key::Named::Enter)
        .code(keyboard::key::Code::Enter)
        .modifiers(modifiers)
        .event()
}

#[test]
fn enter_on_a_focused_row_takes_that_row_alone() {
    let tidy = summary("Tidy up", Accepts::Nothing, None);
    let mut app = app_with(vec![tidy.clone()]);
    drop(app.update(Message::Palette(super::super::Action::Open)));
    let row = EntryIdentity::Command(workspace_widget::GlobalShortcut::RunSavedCommand);
    assert!(
        app.palette
            .results()
            .any(|entry| entry.identity.as_ref() == Some(&row)),
        "the palette offers the saved commands"
    );
    // The row Tab reached opens the saved commands; the page it opens must
    // not take the same Enter as a choice of its own selection.
    press_in_palette(
        &mut app,
        row.widget_id(),
        enter_press(keyboard::Modifiers::empty()),
    );
    assert!(app.palette_shows_commands(), "the row opened the commands");
    assert_eq!(app.selected_saved_command(), Some(tidy.id));
    assert!(app.palette.command_run.is_none(), "nothing ran");

    // Shift+Enter on a focused row is the row's too, not an edit of the
    // selected command.
    let first = EntryIdentity::SavedCommand(tidy.id);
    press_in_palette(
        &mut app,
        first.widget_id(),
        enter_press(keyboard::Modifiers::SHIFT),
    );
    assert!(!app.commands.shown(), "the selection was not edited");
    assert!(
        matches!(flow(&app).stage, Stage::Running),
        "the row's own command ran"
    );
}

#[test]
fn enter_in_the_search_field_chooses_the_selection() {
    let tidy = summary("Tidy up", Accepts::Nothing, None);
    let mut app = app_with(vec![tidy.clone()]);
    drop(app.update(Message::Palette(super::super::Action::Query(
        "Run a command".into(),
    ))));
    assert_eq!(
        app.palette.selected,
        Some(EntryIdentity::Command(
            workspace_widget::GlobalShortcut::RunSavedCommand
        ))
    );
    let query = || widget::Id::new("palette.query");
    press_in_palette(&mut app, query(), enter_press(keyboard::Modifiers::empty()));
    assert!(
        app.palette_shows_commands(),
        "the selection opened the commands"
    );
    assert!(app.palette.command_run.is_none(), "one press, one choice");
    press_in_palette(&mut app, query(), enter_press(keyboard::Modifiers::empty()));
    assert!(
        matches!(flow(&app).stage, Stage::Running),
        "a second press runs the selected command"
    );
}

#[test]
fn shift_enter_in_the_search_field_edits_the_selected_command() {
    let tidy = summary("Tidy up", Accepts::Nothing, None);
    let mut app = app_with(vec![tidy.clone()]);
    drop(app.update(Message::Palette(super::super::Action::OpenCommands)));
    assert_eq!(app.selected_saved_command(), Some(tidy.id));
    press_in_palette(
        &mut app,
        widget::Id::new("palette.query"),
        enter_press(keyboard::Modifiers::SHIFT),
    );
    assert!(app.palette.command_run.is_none(), "nothing ran");
    assert!(app.commands.shown(), "the Commands view opens on it");
}

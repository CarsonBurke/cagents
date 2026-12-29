use super::super::tests::press_in_palette;
use super::*;
use crate::agent_execution;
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

fn open(kind: SubjectKind, value: &str) -> Subject {
    Subject::parse(kind, value).unwrap()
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
        repository: None,
        label: Some("app · main".into()),
        subject: Some(open(SubjectKind::PullRequest, "42")),
    };
    let review = summary("Review", Accepts::PullRequest, None);
    assert_eq!(detail(&review, &here, &here), "PR #42");
    assert_eq!(
        detail(&review, &Context::default(), &Context::default()),
        "Needs a pull request"
    );
    let linked = Context {
        subject: Some(open(
            SubjectKind::PullRequest,
            "https://github.com/acme/other/pull/9/files",
        )),
        ..here.clone()
    };
    assert_eq!(detail(&review, &linked, &linked), "PR acme/other#9");
    // One of another project than the selected one is named with it.
    let elsewhere = Context {
        project: Some("/work/docs".into()),
        label: Some("docs".into()),
        ..here.clone()
    };
    assert_eq!(detail(&review, &elsewhere, &here), "PR #42 · docs");
    let triage = summary("Triage", Accepts::Issue, Some("Focus"));
    assert_eq!(
        detail(&triage, &here, &here),
        "Needs an issue · Asks for \u{201c}Focus\u{201d}"
    );
    let tidy = summary("Tidy", Accepts::Nothing, None);
    assert_eq!(detail(&tidy, &here, &here), "app · main");
    let ask = summary("Ask", Accepts::Nothing, Some("Question"));
    assert_eq!(
        detail(&ask, &here, &here),
        "app · main · Asks for \u{201c}Question\u{201d}"
    );
    // With no project selected, the row says that it needs one.
    assert_eq!(
        detail(&tidy, &Context::default(), &Context::default()),
        "Needs a project"
    );
    assert_eq!(
        detail(&ask, &Context::default(), &Context::default()),
        "Needs a project · Asks for \u{201c}Question\u{201d}"
    );
    // A project with no name to show yet leaves what the command does.
    let mut tidy = tidy;
    tidy.description = "Tidies the workspace".into();
    let unnamed = Context {
        label: None,
        ..here
    };
    assert_eq!(detail(&tidy, &unnamed, &unnamed), "Tidies the workspace");
}

#[test]
fn a_command_on_the_worktrees_pull_request_runs_without_asking() {
    let context = Context {
        project: Some("/work/app".into()),
        repository: None,
        label: None,
        subject: Some(open(SubjectKind::PullRequest, "42")),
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

/// The pull request open in the focused pane is what a command runs on, and
/// can be changed before it starts.
#[test]
fn a_command_takes_the_pull_request_open_in_the_focused_pane() {
    let review = summary("Review", Accepts::PullRequest, None);
    let mut app = app_with(vec![review.clone()]);
    let repository = PathBuf::from("/work/app/.git");
    *app.sidebar_model.projects = vec![SidebarProject::new(
        ProjectId::new(),
        RepositoryId::new(),
        "app".into(),
        repository.clone(),
        Vec::new(),
        Vec::new(),
    )];
    let (card, task) = app.add_pull_requests_card(repository.clone());
    drop(task);
    assert_eq!(app.workspace.focused(), Some(card));
    assert_eq!(app.command_subject(review.id), None, "none is chosen there");
    if let CardKind::PullRequests(view) = &mut app.card_state_mut(card).unwrap().kind {
        view.selected_number = Some(48);
    }
    let context = app.command_context(Accepts::PullRequest);
    assert_eq!(context.subject, Some(open(SubjectKind::PullRequest, "48")));
    assert_eq!(context.repository, Some(repository));
    assert_eq!(app.command_context(Accepts::Issue).subject, None);
    assert_eq!(
        app.command_subject(review.id),
        Some(SubjectKind::PullRequest)
    );

    // With no workspace selected, whatever needs only a project runs in the
    // pull request's; one that takes something else keeps asking for it.
    app.active_workspace = None;
    assert_eq!(app.active_workspace_destination(), None);
    let anywhere = app.command_context(Accepts::Nothing);
    assert_eq!(anywhere.project, context.project);
    assert_eq!(anywhere.label.as_deref(), Some("app"));
    assert_eq!(anywhere.subject, None);
    let issue = app.command_context(Accepts::Issue);
    assert_eq!(
        (issue.project, issue.subject),
        (context.project.clone(), None)
    );
    let _ = app.update_palette(super::super::Action::OpenCommands);
    let row = app
        .palette_entries()
        .into_iter()
        .find(|(label, _, _)| label == "Review")
        .unwrap();
    assert_eq!(
        row.1, "PR #48 \u{b7} app",
        "with its project, as none is selected"
    );
    let _ = app.update_palette(super::super::Action::Close);
    // The list itself says which project it is of.
    if let CardKind::PullRequests(view) = &mut app.card_state_mut(card).unwrap().kind {
        view.selected_number = None;
    }
    assert_eq!(app.command_context(Accepts::Nothing), anywhere);
    if let CardKind::PullRequests(view) = &mut app.card_state_mut(card).unwrap().kind {
        view.selected_number = Some(48);
    }

    let _ = app.update_command_run(Action::Ask(review.id));
    assert!(matches!(flow(&app).stage, Stage::Asking(None)));
    assert_eq!(flow(&app).subject, "48");
    let _ = app.update_command_run(Action::Subject("51".into()));
    let request = flow(&app).request().unwrap();
    assert_eq!(request.subject.unwrap().number, 51);
    assert_eq!(request.project, context.project);
}

/// A link taken from a browser stays while its project is opened, whatever
/// has the focus then.
#[test]
fn an_open_link_waits_for_its_project() {
    let review = summary("Review", Accepts::PullRequest, None);
    let mut app = app_with(vec![review.clone()]);
    let link = "https://github.com/acme/other/pull/9";
    let context = Context {
        subject: Some(open(SubjectKind::PullRequest, link)),
        ..app.command_context(Accepts::PullRequest)
    };
    let mut refused = Flow::new(Chosen::from_summary(&review), context);
    assert!(!refused.typed());
    refused.stage = Stage::Refused(RunError::UnknownRepository {
        repository: GitHubRepoKey::new("github.com", None, "acme", "other").unwrap(),
    });
    app.palette.command_run = Some(refused);
    let _ = app.update_command_run(Action::OpenProject);
    let _ = app.update_palette(super::super::Action::OpenCommands);
    assert!(matches!(flow(&app).stage, Stage::Asking(None)));
    assert_eq!(flow(&app).subject, link);
}

/// A link kept until its project is opened outlives its window, and never
/// takes the place of the pull request the command's row names.
#[test]
fn a_kept_link_gives_way_to_the_pull_request_open_here() {
    let review = Chosen::from_summary(&summary("Review", Accepts::PullRequest, None));
    let link = "https://github.com/acme/other/pull/9";
    let on = |value: &str| Context {
        project: Some("/work/app".into()),
        subject: Some(open(SubjectKind::PullRequest, value)),
        ..Context::default()
    };
    let nothing_open = Context {
        project: Some("/work/app".into()),
        ..Context::default()
    };
    let mut kept = Flow::new(review.clone(), on(link));
    kept.stage = Stage::Refused(RunError::UnknownRepository {
        repository: GitHubRepoKey::new("github.com", None, "acme", "other").unwrap(),
    });
    let unsent = kept.unsent();
    kept.ask_again();
    assert_eq!(kept.unsent(), unsent);
    assert_eq!(
        unsent.subject,
        Some((SubjectKind::PullRequest, link.into()))
    );
    assert!(kept.goes_on_in(&nothing_open));
    assert!(kept.goes_on_in(&on(link)));
    assert!(!kept.goes_on_in(&on("48")));

    // Gone back to while another is open, it still isn't that row's.
    kept.context = on("48");
    assert!(!kept.goes_on_in(&on("48")));
    assert_eq!(kept.unsent().subject, unsent.subject);

    let mut later = Flow::new(review.clone(), nothing_open);
    assert_eq!(later.take_up(unsent.clone()), None);
    assert_eq!(later.subject, link);

    assert_eq!(later.unsent(), unsent);

    let mut beside = Flow::new(review.clone(), on("48"));
    assert_eq!(beside.take_up(unsent.clone()), Some(unsent.clone()));
    assert_eq!(beside.subject, "48");
    assert!(!beside.typed());
    let mut sent = unsent.clone();
    sent.unconfirmed = Some(Flow::new(review.clone(), on(link)).request().unwrap());
    let mut beside = Flow::new(review.clone(), on("48"));
    assert_eq!(beside.take_up(sent.clone()), Some(sent));
    assert_eq!(beside.unconfirmed, None, "the request stays with its link");
    let number = UnsentRun {
        subject: Some((SubjectKind::PullRequest, "51".into())),
        held: false,
        ..unsent.clone()
    };
    assert_eq!(with_left(unsent.clone(), Some(&number)), number);
    let mut same = Flow::new(review.clone(), on(link));
    assert_eq!(same.take_up(unsent), None, "it runs on it now");

    // One the person typed is what they asked for, whatever is open.
    let mut typed = Flow::new(review.clone(), on("48"));
    typed.subject = link.into();
    let mut again = Flow::new(review, on("48"));
    assert_eq!(again.take_up(typed.unsent()), None);
    assert_eq!(again.subject, link);
    assert!(again.typed());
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

/// Under `/`, Enter runs a command, also right after one was made or edited.
#[test]
fn making_a_command_does_not_put_that_ahead_of_running_one() {
    let review = summary("Review", Accepts::PullRequest, None);
    let mut app = app_with(vec![
        summary("Tidy up", Accepts::Nothing, None),
        review.clone(),
    ]);
    // As settings saved by an earlier version may have it.
    app.settings.palette_recents = vec![
        "command:manage_saved_commands".into(),
        "command:new_saved_command".into(),
        format!("saved-command:{}", review.id),
    ];
    let _ = app.update_palette(super::super::Action::OpenCommands);
    let labels: Vec<_> = app
        .palette_entries()
        .into_iter()
        .map(|(label, _, _)| label)
        .collect();
    assert_eq!(
        labels,
        [
            "Review",
            "Tidy up",
            "New command\u{2026}",
            "Manage commands"
        ]
    );
}

/// "Load commands again" is offered under `/` alone, whatever is typed, and
/// its coming and going never leaves Enter without a result to run.
#[test]
fn commands_that_failed_to_load_are_loaded_again_from_the_palette() {
    use crate::command_ui::Catalog;

    const AGAIN: &str = "Load commands again";
    let labels = |app: &Cagents| -> Vec<String> {
        app.palette
            .results()
            .map(|entry| entry.label.clone())
            .collect()
    };
    let highlighted = |app: &Cagents| {
        app.selected_palette_index()
            .map(|index| labels(app)[index].clone())
    };
    let read = |app: &mut Cagents, result| {
        let _ = app.update_commands(crate::app::command_ui::Action::Read(Arc::new(result)));
    };
    let failure = || Err("The background service stopped".to_owned());
    let tidy = || Ok(vec![summary("Tidy up", Accepts::Nothing, None)]);

    // A read that fails while the palette is open moves no highlight.
    let mut app = app_with(Vec::new());
    app.commands.catalog = Catalog::Reading;
    let _ = app.update_palette(super::super::Action::OpenCommands);
    let first = highlighted(&app);
    assert!(first.is_some());
    assert!(!labels(&app).contains(&AGAIN.to_owned()));
    read(&mut app, failure());
    assert_eq!(highlighted(&app), first);
    assert_eq!(labels(&app).last().map(String::as_str), Some(AGAIN));

    // Opened again, it reads by itself; the highlight outlives the row.
    let _ = app.update_palette(super::super::Action::Close);
    let _ = app.update_palette(super::super::Action::OpenCommands);
    let first = highlighted(&app);
    assert!(first.is_some());
    read(&mut app, tidy());
    assert_eq!(highlighted(&app), first);
    assert!(!labels(&app).contains(&AGAIN.to_owned()));

    // Not among the results of everything.
    app.commands.rows.clear();
    app.commands.catalog = Catalog::Failed("The background service stopped".into());
    let _ = app.update_palette(super::super::Action::Open);
    assert!(!labels(&app).contains(&AGAIN.to_owned()));

    // Typed for by name, the command is what Enter runs once it is loaded.
    let _ = app.update_palette(super::super::Action::OpenCommands);
    app.commands.reading = false;
    let _ = app.update_palette(super::super::Action::Query("/tidy".into()));
    assert_eq!(labels(&app), [AGAIN]);
    let _ = app.update_palette(super::super::Action::Submit);
    assert_eq!(app.palette.query.as_deref(), Some("/tidy"));
    assert_eq!(app.commands.catalog, Catalog::Reading);
    assert!(labels(&app).is_empty());
    let _ = app.update_palette(super::super::Action::Submit);
    assert!(app.palette.refusal.is_none(), "Enter waits for the read");

    // Failed again, Enter tries again.
    app.commands.stale = false;
    read(&mut app, failure());
    assert_eq!(highlighted(&app).as_deref(), Some(AGAIN));
    let enter = |app: &mut Cagents, repeat| {
        let event = crate::app::tests::KeyPress::named(keyboard::key::Named::Enter)
            .repeat(repeat)
            .event();
        let palette = crate::app::held_key::Surface::Palette(app.palette.page());
        app.input_focus.held_key.admits(&event, palette)
    };
    assert!(enter(&mut app, false));
    let _ = app.update_palette(super::super::Action::Submit);
    read(&mut app, tidy());
    assert_eq!(highlighted(&app).as_deref(), Some("Tidy up"));
    assert!(!enter(&mut app, true), "a held Enter runs nothing loaded");

    // Typed for while they load, it is highlighted as they arrive.
    app.commands.rows.clear();
    app.commands.catalog = Catalog::Reading;
    let _ = app.update_palette(super::super::Action::Query("/tid".into()));
    app.refresh_palette();
    let _ = app.update_palette(super::super::Action::Query("/tidy".into()));
    assert_eq!(highlighted(&app), None);
    read(&mut app, tidy());
    assert_eq!(highlighted(&app).as_deref(), Some("Tidy up"));
}

/// The next process of a window lists its saved commands only once they are
/// read. The one that was highlighted is highlighted then, and another one only
/// if it is gone.
#[test]
fn the_command_highlighted_before_waits_until_the_commands_are_read() {
    use crate::command_ui::Catalog;

    let highlighted = |app: &Cagents| {
        app.selected_palette_index()
            .and_then(|index| app.palette.results().nth(index))
            .map(|entry| entry.label.clone())
    };
    let commands = || {
        vec![
            summary("Review", Accepts::Nothing, None),
            summary("Tidy up", Accepts::Nothing, None),
        ]
    };
    let read = |app: &mut Cagents, result| {
        let _ = app.update_commands(crate::app::command_ui::Action::Read(Arc::new(result)));
    };
    let next = || {
        let mut app = app_with(commands());
        let _ = app.update_palette(super::super::Action::OpenCommands);
        for _ in 0..app.palette.results().count() {
            if highlighted(&app).as_deref() != Some("Tidy up") {
                let _ = app.step_palette_selection(crate::interaction::ListStep::Next);
            }
        }
        assert_eq!(highlighted(&app).as_deref(), Some("Tidy up"));
        let kept = app.kept_palette().unwrap();
        let mut next = app_with(Vec::new());
        next.commands.catalog = Catalog::Reading;
        let _ = next.reopen_palette(kept);
        next
    };

    let mut app = next();
    read(&mut app, Err("The background service stopped".to_owned()));
    assert_eq!(highlighted(&app), None);
    read(&mut app, Ok(commands()));
    assert_eq!(highlighted(&app).as_deref(), Some("Tidy up"));

    let mut app = next();
    read(&mut app, Ok(commands()[..1].to_vec()));
    assert!(highlighted(&app).is_some());
}

/// With no project to run in, the refusal leads to opening one.
#[test]
fn a_command_refused_for_want_of_a_project_offers_to_open_one() {
    let (_, _, ways) = refusal(&RunError::NoFocusedProject, &[]);
    assert!(matches!(ways[0], (_, Action::OpenProject)));
    assert!(matches!(ways[1], (_, Action::Back)));
}

/// A Git project's key is its repository's `.git` folder, which nobody opened.
#[test]
fn a_refusal_names_a_project_by_its_folder() {
    let (closed, _, _) = refusal(
        &RunError::ProjectClosed {
            project: "/work/app/.git".into(),
        },
        &[],
    );
    assert_eq!(closed, "/work/app isn't open in cagents.");
    let shared = RunError::AmbiguousRepository {
        repository: GitHubRepoKey {
            host: "github.com".into(),
            port: None,
            owner: "acme".into(),
            name: "app".into(),
        },
        projects: vec!["/work/app/.git".into(), "/work/notes".into()],
    };
    let (_, _, ways) = refusal(&shared, &[]);
    assert_eq!(ways[0].0, "/work/app");
    assert!(
        matches!(&ways[0].1, Action::InProject(project) if project == Path::new("/work/app/.git")),
        "it still runs by the project's key"
    );
    assert_eq!(ways[1].0, "/work/notes");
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
    assert!(
        app.automation_ui.shows_commands(),
        "the Commands view opens on it"
    );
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

/// A provider can turn an account down with no limit to wait for.
#[test]
fn a_denial_with_no_reset_is_not_worded_as_a_usage_limit() {
    let (summary, detail, options) = refusal(&RunError::NoEligibleAccount { earliest: None }, &[]);
    assert_eq!(summary, "None of its accounts can take work right now.");
    assert_eq!(detail, None);
    assert!(
        !options
            .iter()
            .any(|(_, action)| matches!(action, Action::RunAnyway(_)))
    );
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
        result: Arc::new(Err("The background service stopped".into())),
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

/// The daemon answers a run before this window hears of its agent, so Open
/// agent pressed at once waits for it rather than asking for a second press.
#[test]
fn open_agent_opens_the_agent_as_soon_as_the_window_hears_of_it() {
    let tidy = summary("Tidy up", Accepts::Nothing, None);
    let mut app = app_with(vec![tidy.clone()]);
    let _ = app.update_palette(super::super::Action::OpenCommands);
    let _ = app.update_command_run(Action::Choose(tidy.id));
    let agent = crate::agent_execution::Agent::fixture_placed_in(crate::model::ChannelId::new());
    let _ = app.update_command_run(Action::OpenAgent(agent.id));
    assert_eq!(flow(&app).awaited, Some(agent.id));
    assert_eq!(app.open_awaited_agent().units(), 0, "nothing to open yet");

    app.workspace_model.agents.push(agent.clone());
    assert_ne!(app.open_awaited_agent().units(), 0);
    assert_eq!(app.open_awaited_agent().units(), 0, "asked for once");
    let _ = app.update_command_run(Action::OpenAgent(agent.id));
    assert!(app.palette.query.is_none(), "the palette makes way for it");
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
        result: Arc::new(Err("The background service stopped".into())),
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
        repository: None,
        label: None,
        subject: None,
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
    assert!(app.input_focus.held_key.admits(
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

fn enter_press(modifiers: keyboard::Modifiers) -> keyboard::Event {
    crate::app::tests::KeyPress::named(keyboard::key::Named::Enter)
        .code(keyboard::key::Code::Enter)
        .modifiers(modifiers)
        .event()
}

#[test]
fn enter_in_the_search_field_chooses_the_selection_once() {
    let tidy = summary("Tidy up", Accepts::Nothing, None);
    let mut app = app_with(vec![tidy.clone()]);
    drop(app.update(Message::Palette(super::super::Action::Query("Tidy".into()))));
    assert_eq!(
        app.palette.selected,
        Some(EntryIdentity::SavedCommand(tidy.id))
    );
    // The field captures the Enter, as every focused widget does, and the
    // palette still chooses its selection.
    press_in_palette(
        &mut app,
        widget::Id::new("palette.query"),
        enter_press(keyboard::Modifiers::empty()),
    );
    assert!(
        matches!(flow(&app).stage, Stage::Running),
        "the selected command runs"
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
    assert!(
        app.automation_ui.shows_commands(),
        "the Commands view opens on it"
    );
}

#[test]
fn a_captured_enter_the_field_did_not_answer_chooses_nothing() {
    let tidy = summary("Tidy up", Accepts::Nothing, None);
    let mut app = app_with(vec![tidy.clone()]);
    drop(app.update(Message::Palette(super::super::Action::OpenCommands)));
    for modifiers in [keyboard::Modifiers::empty(), keyboard::Modifiers::SHIFT] {
        drop(app.update(Message::KeyEvent {
            event: enter_press(modifiers),
            captured: true,
        }));
        assert!(app.palette.command_run.is_none(), "nothing ran");
        assert!(!app.automation_ui.shows_commands(), "nothing was edited");
        assert!(app.palette_shows_commands(), "the commands stay open");
    }
}

#[test]
fn tab_steps_the_selection_that_enter_answers_instead_of_moving_focus() {
    let tidy = summary("Tidy up", Accepts::Nothing, None);
    let triage = summary("Triage", Accepts::Nothing, None);
    let mut app = app_with(vec![tidy.clone(), triage.clone()]);
    app.core.set_keyboard_nav(true);
    drop(app.update(Message::Palette(super::super::Action::OpenCommands)));
    assert_eq!(app.selected_saved_command(), Some(tidy.id));
    // The shell's traversal would move focus off the field onto a row
    // apart from the selection; the results answer Tab themselves.
    assert!(!app.core.keyboard_nav(), "the results own Tab");
    let tab = |shift| {
        crate::app::tests::KeyPress::named(keyboard::key::Named::Tab)
            .code(keyboard::key::Code::Tab)
            .shift(shift)
            .event()
    };
    let field = || widget::Id::new("palette.query");
    press_in_palette(&mut app, field(), tab(false));
    assert_eq!(app.selected_saved_command(), Some(triage.id), "Tab is Down");
    press_in_palette(&mut app, field(), tab(true));
    assert_eq!(
        app.selected_saved_command(),
        Some(tidy.id),
        "Shift+Tab is Up"
    );
    // Up from the first result wraps to the last, and back.
    press_in_palette(&mut app, field(), tab(true));
    assert_eq!(
        app.selected_palette_index(),
        Some(app.palette.matches.len() - 1),
        "it wraps"
    );
    press_in_palette(&mut app, field(), tab(false));
    assert_eq!(app.selected_saved_command(), Some(tidy.id));
    press_in_palette(&mut app, field(), tab(false));
    assert_eq!(app.selected_saved_command(), Some(triage.id));
    press_in_palette(&mut app, field(), enter_press(keyboard::Modifiers::empty()));
    assert_eq!(flow(&app).command.id, triage.id, "Enter runs the selection");
    assert!(
        app.core.keyboard_nav(),
        "the run page is a form, whose controls Tab moves between"
    );
    drop(app.update(Message::Palette(super::super::Action::Close)));
    assert!(app.core.keyboard_nav(), "the reader's choice is restored");
}

/// The palette's accessibility tree as the window publishes it.
fn palette_accessibility(app: &Cagents) -> iced_accessibility::A11yTree {
    use iced::advanced::{Layout, layout, widget::Tree};
    let renderer = crate::app::tests::headless_renderer();
    let mut element = app.palette_surface().expect("the palette is open");
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(1000.0, 1600.0)),
    );
    element
        .as_widget()
        .a11y_nodes(Layout::new(&node), &tree, iced::mouse::Cursor::Unavailable)
}

/// The search field keeps keyboard focus while the keys move the highlight,
/// so it names the highlighted result to a screen reader: an editable combo
/// box over the results' list box, whose active descendant is that result,
/// the one option marked selected.
#[test]
fn the_field_names_the_highlighted_result_to_assistive_technologies() {
    use iced_accessibility::{
        A11yId, IdEq,
        accesskit::{NodeId, Role},
    };
    let tidy = summary("Tidy up", Accepts::Nothing, None);
    let triage = summary("Triage", Accepts::Nothing, None);
    let mut app = app_with(vec![tidy.clone(), triage.clone()]);
    drop(app.update(Message::Palette(super::super::Action::OpenCommands)));
    let row = |id| NodeId::from(A11yId::from(EntryIdentity::SavedCommand(id).widget_id()));
    let check = |app: &Cagents, highlighted: Uuid, other: Uuid| {
        let tree = palette_accessibility(app);
        let nodes: Vec<_> = tree.root().iter().chain(tree.children()).collect();
        let by_id = |id: NodeId| {
            let id = A11yId::from(id);
            nodes
                .iter()
                .find(|node| IdEq::eq(node.id(), &id))
                .map(|node| node.node())
                .expect("the node is in the tree")
        };
        let field = nodes
            .iter()
            .map(|node| node.node())
            .find(|node| node.role() == Role::EditableComboBox)
            .expect("the search field reads as a combo box");
        assert_eq!(field.active_descendant(), Some(row(highlighted)));
        assert_eq!(field.is_expanded(), Some(true));
        let [list] = field.controls() else {
            panic!("the field controls one list: {:?}", field.controls());
        };
        let list = by_id(*list);
        assert_eq!(list.role(), Role::ListBox);
        assert!(list.children().contains(&row(highlighted)));
        let highlighted = by_id(row(highlighted));
        assert_eq!(highlighted.role(), Role::ListBoxOption);
        assert_eq!(highlighted.is_selected(), Some(true));
        assert_eq!(by_id(row(other)).is_selected(), Some(false));
    };
    assert_eq!(app.selected_saved_command(), Some(tidy.id));
    // The row's ID, asked for apart from the view, names the node the view
    // built: every snapshot names the same one, so a rebuild announces
    // nothing new.
    check(&app, tidy.id, triage.id);
    let tab = crate::app::tests::KeyPress::named(keyboard::key::Named::Tab)
        .code(keyboard::key::Code::Tab)
        .event();
    press_in_palette(&mut app, widget::Id::new("palette.query"), tab);
    assert_eq!(app.selected_saved_command(), Some(triage.id));
    check(&app, triage.id, tidy.id);
}

/// A row an assistive technology focused answers Shift+Enter as the field
/// does: its saved command opens for editing instead of running.
#[test]
fn shift_enter_on_a_focused_row_edits_its_command_instead_of_running_it() {
    let tidy = summary("Tidy up", Accepts::Nothing, None);
    let triage = summary("Triage", Accepts::Nothing, None);
    let mut app = app_with(vec![tidy.clone(), triage.clone()]);
    drop(app.update(Message::Palette(super::super::Action::OpenCommands)));
    press_in_palette(
        &mut app,
        EntryIdentity::SavedCommand(triage.id).widget_id(),
        enter_press(keyboard::Modifiers::SHIFT),
    );
    assert!(app.palette.command_run.is_none(), "nothing ran");
    assert!(
        app.automation_ui.shows_commands(),
        "the Commands view opens"
    );
    assert_eq!(
        app.commands.pane.open_command(),
        Some(triage.id),
        "on the focused row's command, not the highlighted one"
    );

    // Enter alone on the row still runs that row's command.
    let mut app = app_with(vec![tidy.clone(), triage.clone()]);
    drop(app.update(Message::Palette(super::super::Action::OpenCommands)));
    press_in_palette(
        &mut app,
        EntryIdentity::SavedCommand(triage.id).widget_id(),
        enter_press(keyboard::Modifiers::empty()),
    );
    assert_eq!(flow(&app).command.id, triage.id);
}

/// Tab from the run page's last control wraps to its first, and Shift+Tab
/// back, rather than reaching a control in the window behind the palette,
/// which would answer Enter while the page stays open (#7381).
#[test]
fn tab_keeps_to_the_run_page() {
    use iced::{
        Size,
        advanced::{
            clipboard,
            widget::{Operation, operation, operation::Outcome},
        },
        futures::{StreamExt, executor::block_on},
        mouse,
        runtime::user_interface::{Cache, UserInterface},
    };

    /// The run page's focusable controls in order, and the focused one.
    #[derive(Default)]
    struct Controls {
        ids: Vec<widget::Id>,
        focused: Option<widget::Id>,
    }
    impl Operation for Controls {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            _bounds: iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            let Some(id) = id else { return };
            if state.is_focused() {
                self.focused = Some(id.clone());
            }
            if state.is_focus_stop() || state.is_focused() {
                self.ids.push(id.clone());
            }
        }
    }

    let triage = summary("Triage", Accepts::Nothing, Some("Focus"));
    let mut app = app_with(vec![triage.clone()]);
    drop(app.update(Message::Palette(super::super::Action::OpenCommands)));
    let _ = app.update_palette(super::super::Action::Run(MessageBox(Box::new(
        Message::Palette(super::super::Action::SavedCommand(Action::Choose(
            triage.id,
        ))),
    ))));
    assert!(matches!(flow(&app).stage, Stage::Asking(_)));

    let mut renderer = crate::app::tests::headless_renderer();
    let mut ui = UserInterface::build(
        app.palette_surface().expect("the run page is open"),
        Size::new(800.0, 600.0),
        Cache::default(),
        &mut renderer,
    );
    let mut controls = Controls::default();
    ui.operate(&renderer, &mut controls);
    let (first, last) = match controls.ids.as_slice() {
        [first, .., last] => (first.clone(), last.clone()),
        ids => panic!("the run page has a field and a button: {ids:?}"),
    };
    let mut stream =
        iced::runtime::task::into_stream(iced::widget::operation::focus::<Message>(last.clone()))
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
    let mut press = |shift| {
        let tab = crate::app::tests::KeyPress::named(keyboard::key::Named::Tab)
            .code(keyboard::key::Code::Tab)
            .shift(shift)
            .event();
        let (_, statuses) = ui.update(
            &[iced::Event::Keyboard(tab)],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut Vec::new(),
        );
        assert_eq!(
            statuses,
            [iced::event::Status::Captured],
            "the shell's traversal never sees the Tab"
        );
        let mut controls = Controls::default();
        ui.operate(&renderer, &mut controls);
        controls.focused
    };
    assert_eq!(press(false), Some(first), "Tab wraps to the first control");
    assert_eq!(press(true), Some(last), "Shift+Tab wraps to the last");
}

#[test]
fn leaving_the_window_keeps_an_argument_being_typed() {
    let ask = summary("Ask", Accepts::Nothing, Some("Question"));
    let mut app = app_with(vec![ask.clone()]);
    let main = iced::window::Id::RESERVED;
    app.core.set_main_window_id(Some(main));
    let focused =
        |focused| Message::RefreshUi(crate::app::refresh_ui::Action::Focused(main, focused));
    drop(app.update(focused(true)));
    let _ = app.update_palette(super::super::Action::OpenCommands);
    let _ = app.update_command_run(Action::Choose(ask.id));
    let _ = app.update_command_run(Action::Input("why is CI red".into()));
    // Gone to another application, as to copy what to ask, and back.
    drop(app.update(focused(false)));
    drop(app.update(Message::Palette(super::super::Action::KeyboardLeft)));
    assert_eq!(flow(&app).input, "why is CI red", "the argument stays");
    assert!(app.palette.is_open());
    drop(app.update(focused(true)));
    // The list of commands, with nothing typed to lose, still closes.
    let _ = app.update_command_run(Action::Back);
    assert!(app.palette.command_run.is_none() && app.palette.is_open());
    drop(app.update(focused(false)));
    drop(app.update(Message::Palette(super::super::Action::KeyboardLeft)));
    assert!(!app.palette.is_open());
}

/// Ctrl+P on a saved command's argument page closes the palette, as on the
/// commands' page, but what was typed comes back with the next Ctrl+P, as
/// it does from the palette's other page, or after a click away. A command
/// that changed since, or a run from another project, waits to be chosen.
#[test]
fn the_commands_shortcut_keeps_an_argument_being_typed() {
    use super::super::Action as Palette;
    let ask = summary("Ask", Accepts::Nothing, Some("Question"));
    let mut app = app_with(vec![ask.clone()]);
    let open_typed = |app: &mut Cagents| {
        let _ = app.update_palette(Palette::OpenCommands);
        let _ = app.update_command_run(Action::Choose(ask.id));
        let _ = app.update_command_run(Action::Input("why is CI red".into()));
    };
    open_typed(&mut app);
    // Ctrl+P, as the palette's keys take it on the argument page.
    let _ = app.toggle_palette(super::super::Command::RunSavedCommand);
    assert!(!app.palette.is_open(), "the shortcut still closes it");
    let _ = app.update_palette(Palette::OpenCommands);
    assert_eq!(flow(&app).input, "why is CI red", "the argument came back");
    // Ctrl+Shift+P goes to everything, and Ctrl+P back to the argument.
    let _ = app.toggle_palette(super::super::Command::CommandPalette);
    assert!(app.palette.command_run.is_none() && app.palette.is_open());
    let _ = app.toggle_palette(super::super::Command::RunSavedCommand);
    assert_eq!(flow(&app).input, "why is CI red");
    // A click away keeps it too, and choosing the command again finds it.
    drop(app.update(Message::Palette(Palette::Dismiss)));
    assert!(!app.palette.is_open());
    let _ = app.update_palette(Palette::Open);
    let _ = app.update_command_run(Action::Choose(ask.id));
    assert_eq!(flow(&app).input, "why is CI red");
    // Escape goes back to the list, choosing to drop it.
    let _ = app.update_command_run(Action::Back);
    let _ = app.update_palette(Palette::Close);
    let _ = app.update_palette(Palette::OpenCommands);
    assert!(app.palette.command_run.is_none(), "nothing was set aside");
    // A command changed since it was set aside waits in the list.
    let _ = app.update_palette(Palette::Close);
    open_typed(&mut app);
    let _ = app.update_palette(Palette::Close);
    app.commands.rows[0].revision += 1;
    let _ = app.update_palette(Palette::OpenCommands);
    assert!(
        app.palette.command_run.is_none(),
        "the list, not a stale run"
    );
    // A pull request opened for the worktree meanwhile keeps a question
    // that doesn't take one; another project does not.
    let _ = app.update_command_run(Action::Choose(ask.id));
    assert_eq!(flow(&app).input, "why is CI red", "chosen, it has the text");
    assert_eq!(flow(&app).command.revision, 2, "and runs as it is now");
    let _ = app.update_palette(Palette::Close);
    let aside = app.palette.runs_aside.last().expect("set aside");
    let mut moved = aside.context.clone();
    moved.subject = Some(open(SubjectKind::PullRequest, "7"));
    assert!(aside.still_applies(&moved), "a new pull request keeps it");
    moved.project = Some("/elsewhere".into());
    assert!(!aside.still_applies(&moved), "another project does not");
    let _ = app.update_palette(Palette::OpenCommands);
    assert_eq!(flow(&app).input, "why is CI red");
    let _ = app.update_palette(Palette::Close);
    let _ = app.update_palette(Palette::OpenCommands);
    let _ = app.update_command_run(Action::Back);
    // Nothing typed, there is nothing to keep: the list opens.
    let _ = app.update_command_run(Action::Choose(ask.id));
    let _ = app.update_palette(Palette::Close);
    let _ = app.update_palette(Palette::OpenCommands);
    assert!(app.palette.command_run.is_none());
}

/// What was typed for a command waits for it while others are run, in other
/// projects too, and comes back in the window opened after this one.
#[test]
fn what_was_typed_for_a_command_waits_until_it_is_chosen_again() {
    use super::super::Action as Palette;
    let ask = summary("Ask", Accepts::Nothing, Some("Question"));
    let mut fix = summary("Fix", Accepts::Issue, Some("Focus"));
    fix.id = Uuid::from_u128(50);
    let mut tidy = summary("Tidy up", Accepts::Nothing, None);
    tidy.id = Uuid::from_u128(51);
    let commands = vec![ask.clone(), fix.clone(), tidy.clone()];
    let mut app = app_with(commands.clone());
    let _ = app.update_palette(Palette::OpenCommands);
    let _ = app.update_command_run(Action::Choose(ask.id));
    let _ = app.update_command_run(Action::Input("why is CI red".into()));
    let _ = app.update_palette(Palette::Close);
    let _ = app.update_palette(Palette::Open);
    let _ = app.update_command_run(Action::Choose(fix.id));
    let _ = app.update_command_run(Action::Subject("42".into()));
    let _ = app.update_command_run(Action::Input("the parser".into()));
    let _ = app.update_palette(Palette::Close);
    let _ = app.update_palette(Palette::Open);
    let _ = app.update_command_run(Action::Choose(tidy.id));
    let _ = app.update_palette(Palette::Close);
    let saved = app.persistent_workspace().unsent_text.clone();
    assert_eq!(saved.runs.len(), 2, "{saved:?}");
    assert_eq!(app.window_update_blocker(), None);

    let _ = app.update_palette(Palette::Open);
    let _ = app.update_command_run(Action::Choose(ask.id));
    assert_eq!(flow(&app).input, "why is CI red");

    let restored = || {
        let mut app = app_with(commands.clone());
        app.restore_unsent_text(saved.clone());
        app
    };
    let mut app = restored();
    let _ = app.update_palette(Palette::Open);
    let _ = app.update_command_run(Action::Choose(fix.id));
    assert!(matches!(flow(&app).stage, Stage::Asking(None)), "not sent");
    assert_eq!(flow(&app).subject, "42");
    assert_eq!(flow(&app).input, "the parser");

    // The number is another issue in another project; the words still hold.
    let mut app = restored();
    app.palette.unsent_runs.get_mut(&fix.id).unwrap().project = Some("/elsewhere".into());
    let _ = app.update_palette(Palette::Open);
    let _ = app.update_command_run(Action::Choose(fix.id));
    assert_eq!(flow(&app).subject, "");
    assert_eq!(flow(&app).input, "the parser");
    // It waits for that project, whatever becomes of the words here.
    let _ = app.update_command_run(Action::Input("the lexer".into()));
    let kept = &app.persistent_workspace().unsent_text.runs[&fix.id];
    assert_eq!(kept.subject, Some((SubjectKind::Issue, "42".into())));
    assert_eq!(kept.project, Some("/elsewhere".into()));
    assert_eq!(kept.input, "the lexer");
}

/// A bare number means the same in every worktree of a project.
#[test]
fn a_number_typed_in_one_worktree_is_there_in_another_of_its_project() {
    let on = |project: &str, repository: &str| {
        Flow::new(
            chosen("Fix", Accepts::Issue, Some("Focus")),
            Context {
                project: Some(project.into()),
                repository: Some(repository.into()),
                label: None,
                subject: None,
            },
        )
    };
    let mut typed = on("/work/app", "/work/app/.git");
    typed.subject = "42".into();
    let unsent = typed.unsent();

    let mut beside = on("/work/app-2", "/work/app/.git");
    assert_eq!(beside.take_up(unsent.clone()), None);
    assert_eq!(beside.subject, "42");

    typed.subject = "#42".into();
    for unsent in [unsent, typed.unsent()] {
        let mut elsewhere = on("/work/other", "/work/other/.git");
        assert_eq!(elsewhere.take_up(unsent.clone()), Some(unsent));
        assert_eq!(elsewhere.subject, "");
    }
}

/// A run nobody had confirmed when its window went is sent again as the same
/// request, so it runs at most once.
#[test]
fn an_unconfirmed_run_is_sent_again_as_the_same_request_after_a_restart() {
    use super::super::Action as Palette;
    let ask = summary("Ask", Accepts::Nothing, Some("Question"));
    let mut app = app_with(vec![ask.clone()]);
    let _ = app.update_palette(Palette::OpenCommands);
    let _ = app.update_command_run(Action::Choose(ask.id));
    let _ = app.update_command_run(Action::Input("why is CI red".into()));
    let _ = app.update_command_run(Action::Submit);
    let sent = flow(&app).last.clone();
    let saved = app.persistent_workspace().unsent_text.clone();

    let mut app = app_with(vec![ask.clone()]);
    app.restore_unsent_text(saved);
    let _ = app.update_palette(Palette::OpenCommands);
    let _ = app.update_command_run(Action::Choose(ask.id));
    assert!(matches!(flow(&app).stage, Stage::Asking(None)));
    let _ = app.update_command_run(Action::Submit);
    assert_eq!(flow(&app).last, sent);
}

/// Sent again unchanged, a request whose run can't be read finds that run
/// again. Only someone who was told so, and goes back, sends a new one: a
/// notice may go unseen.
#[test]
fn a_request_whose_run_cannot_be_read_is_let_go_only_once_the_person_read_so() {
    use super::super::Action as Palette;
    let ask = summary("Ask", Accepts::Nothing, Some("Question"));
    let mut app = app_with(vec![ask.clone()]);
    let unreadable = || Response::Refused(RunError::RunUnreadable("missing field".into()));
    let _ = app.update_palette(Palette::OpenCommands);
    let _ = app.update_command_run(Action::Choose(ask.id));
    let _ = app.update_command_run(Action::Input("why is CI red".into()));
    let _ = app.update_command_run(Action::Submit);
    let key = flow(&app).last.as_ref().unwrap().idempotency_key;
    let _ = app.update_command_run(Action::Finished {
        key,
        result: Arc::new(Err("the service is away".into())),
    });
    let _ = app.update_command_run(Action::Back);
    let _ = app.update_command_run(Action::Submit);
    assert_eq!(flow(&app).last.as_ref().unwrap().idempotency_key, key);

    // The answer comes to a closed palette.
    let _ = app.update_palette(Palette::Close);
    let _ = app.update_command_run(Action::Finished {
        key,
        result: Arc::new(Ok(unreadable())),
    });
    let notice = &app.status.as_ref().unwrap().message;
    assert!(notice.contains("already sent"), "{notice}");
    let _ = app.update_palette(Palette::OpenCommands);
    let _ = app.update_command_run(Action::Choose(ask.id));
    let _ = app.update_command_run(Action::Submit);
    assert_eq!(flow(&app).last.as_ref().unwrap().idempotency_key, key);

    finish(&mut app, unreadable());
    let _ = app.update_command_run(Action::Back);
    let _ = app.update_command_run(Action::Submit);
    assert_ne!(flow(&app).last.as_ref().unwrap().idempotency_key, key);
}

/// What was typed for a run comes back until the run starts: after a refusal,
/// after leaving to settle it, and when the answer comes to a closed palette.
#[test]
fn an_argument_is_kept_until_its_run_starts() {
    use super::super::Action as Palette;
    let ask = summary("Ask", Accepts::Nothing, Some("Question"));
    let refused = || Response::Refused(RunError::NoEligibleAccount { earliest: None });
    let started = || {
        Response::Run(Box::new(RunOutcome::Started(crate::commands::RunSummary {
            id: crate::model::RunId::new(),
            agent: AgentId::new(),
            provenance: crate::commands::CommandRun {
                command: ask.id,
                revision: 1,
                hook: None,
                cause_chain: Default::default(),
            },
            origin: crate::agent_execution::Origin::User,
            subject: None,
            input: None,
            project: "/work/app".into(),
            session: Session::Foreground,
            routing: None,
            accepted_ms: 1,
            state: crate::agent_execution::State::Accepted,
            waits: None,
            slots: None,
            unlisted: None,
        })))
    };
    let mut app = app_with(vec![ask.clone()]);
    let _ = app.update_palette(Palette::OpenCommands);
    let _ = app.update_command_run(Action::Choose(ask.id));
    let _ = app.update_command_run(Action::Input("why is CI red".into()));

    // Back from the refusal is the question; only back from there drops it.
    let _ = app.update_command_run(Action::Submit);
    finish(&mut app, refused());
    let account: AccountId = "claude/system".parse().unwrap();
    let _ = app.update_command_run(Action::RunAnyway(account));
    finish(&mut app, refused());
    let _ = app.update_command_run(Action::Back);
    assert!(matches!(flow(&app).stage, Stage::Asking(None)));
    assert_eq!(flow(&app).input, "why is CI red");
    assert_eq!(flow(&app).account, None, "chosen for the refused run");

    // Looking at the accounts, as the refusal offers, keeps it.
    let _ = app.update_command_run(Action::Submit);
    finish(&mut app, refused());
    let _ = app.update_command_run(Action::OpenAccounts);
    assert!(!app.palette.is_open());
    let _ = app.update_palette(Palette::OpenCommands);
    assert!(matches!(flow(&app).stage, Stage::Asking(None)));
    assert_eq!(flow(&app).input, "why is CI red");

    // Closed while it starts, the answer decides whether it is kept.
    let answer = |app: &mut Cagents, response| {
        let _ = app.update_command_run(Action::Submit);
        let key = flow(app).last.as_ref().unwrap().idempotency_key;
        let _ = app.update_palette(Palette::Close);
        let _ = app.update_command_run(Action::Finished {
            key,
            result: Arc::new(response),
        });
    };
    answer(&mut app, Ok(refused()));
    let _ = app.update_palette(Palette::OpenCommands);
    assert!(matches!(flow(&app).stage, Stage::Asking(None)));
    assert_eq!(flow(&app).input, "why is CI red");

    // So does one closed while the changed command is read again.
    let _ = app.update_command_run(Action::Submit);
    finish(
        &mut app,
        Response::Refused(RunError::CommandChanged {
            current_revision: 2,
        }),
    );
    let _ = app.update_command_run(Action::RunUpdated(2));
    let key = flow(&app).last.as_ref().unwrap().idempotency_key;
    let _ = app.update_palette(Palette::Close);
    let _ = app.update_command_run(Action::Reread {
        key,
        result: Arc::new(Err("late".into())),
    });
    let _ = app.update_palette(Palette::OpenCommands);
    assert!(matches!(flow(&app).stage, Stage::Asking(None)));

    // Refused for want of a project, it runs in the one opened for it.
    let _ = app.update_command_run(Action::Submit);
    finish(&mut app, Response::Refused(RunError::NoFocusedProject));
    let _ = app.update_command_run(Action::OpenProject);
    let aside = app.palette.runs_aside.last_mut().expect("set aside");
    aside.context.project = Some("/elsewhere".into());
    let here = app.command_context(Accepts::Nothing);
    let _ = app.update_palette(Palette::OpenCommands);
    assert_eq!(flow(&app).input, "why is CI red");
    assert_eq!(flow(&app).context, here);

    // Nobody knows whether this one was recorded: run again as it is, it is
    // the same request, and changed, it is another.
    answer(&mut app, Err("the connection closed".into()));
    let _ = app.update_palette(Palette::OpenCommands);
    let sent = flow(&app).last.clone();
    let _ = app.update_command_run(Action::Back);
    let _ = app.update_command_run(Action::Submit);
    assert_eq!(flow(&app).last, sent);
    let key = sent.unwrap().idempotency_key;
    let _ = app.update_command_run(Action::Finished {
        key,
        result: Arc::new(Err("the connection closed".into())),
    });
    let _ = app.update_command_run(Action::Back);
    let _ = app.update_command_run(Action::Input("why is main red".into()));
    let _ = app.update_command_run(Action::Submit);
    assert_ne!(flow(&app).last.as_ref().unwrap().idempotency_key, key);
    finish(&mut app, refused());
    let _ = app.update_command_run(Action::Back);

    // The answer settles it while an update is being prepared.
    let _ = app.update_command_run(Action::Submit);
    let key = flow(&app).last.as_ref().unwrap().idempotency_key;
    app.window_exit.update_prepared = true;
    let _ = app.update_palette(Palette::SavedCommand(Action::Finished {
        key,
        result: Arc::new(Ok(refused())),
    }));
    app.window_exit.update_prepared = false;
    assert!(matches!(flow(&app).stage, Stage::Refused(_)));
    let _ = app.update_command_run(Action::Back);

    answer(&mut app, Err("the connection closed".into()));
    let sent = app
        .palette
        .runs_aside
        .last()
        .and_then(|flow| flow.last.clone());
    let _ = app.update_palette(Palette::OpenCommands);
    let _ = app.update_command_run(Action::Retry);
    assert_eq!(flow(&app).last, sent, "the same request, so it runs once");
    finish(&mut app, started());
    let _ = app.update_palette(Palette::Close);
    let _ = app.update_palette(Palette::OpenCommands);
    assert!(app.palette.command_run.is_none(), "it started");
}

/// A pull request filled in from one project is not carried to the project
/// chosen after a refusal.
#[test]
fn a_filled_in_pull_request_stays_with_its_project() {
    use super::super::Action as Palette;
    let review = summary("Review", Accepts::PullRequest, Some("Focus"));
    let mut app = app_with(vec![review.clone()]);
    let mut flow_there = Flow::new(
        Chosen::from_summary(&review),
        Context {
            project: Some("/work/closed".into()),
            repository: None,
            label: None,
            subject: Some(open(SubjectKind::PullRequest, "42")),
        },
    );
    flow_there.input = "the parser".into();
    flow_there.stage = Stage::Refused(RunError::ProjectClosed {
        project: "/work/closed".into(),
    });
    flow_there.ask_again();
    app.palette.runs_aside.push(flow_there);
    let now = app.command_context(Accepts::PullRequest);
    let _ = app.update_palette(Palette::OpenCommands);
    assert_eq!(flow(&app).input, "the parser");
    assert_eq!(
        flow(&app).subject,
        Flow::first_subject(&Chosen::from_summary(&review), &now)
    );
    assert_ne!(flow(&app).subject, "42");
}

/// Opening `/` commands with a loaded but empty catalog says "No saved
/// commands yet." above "New command…" and "Manage commands", rather than
/// looking as if commands failed to load.
#[test]
fn empty_loaded_command_catalog_says_so_above_new_command() {
    use super::super::Action as Palette;
    let mut app = app_with(Vec::new());
    let _ = app.update_palette(Palette::OpenCommands);

    let mut surface = app.palette_surface().expect("open commands palette");
    let texts =
        crate::app::chat_ui::test_support::texts(&mut surface, iced::Size::new(600.0, 480.0));
    assert!(
        texts.iter().any(|text| text == "No saved commands yet."),
        "{texts:?}"
    );
    assert!(texts.iter().any(|text| text == "New command…"), "{texts:?}");
    assert!(
        texts.iter().any(|text| text == "Manage commands"),
        "{texts:?}"
    );

    drop(surface);
    let _ = app.update_palette(Palette::Query("/review".into()));
    let mut filtered = app.palette_surface().expect("filtered commands palette");
    let filtered_texts =
        crate::app::chat_ui::test_support::texts(&mut filtered, iced::Size::new(600.0, 480.0));
    assert!(
        !filtered_texts
            .iter()
            .any(|text| text == "No saved commands yet."),
        "{filtered_texts:?}"
    );

    drop(filtered);
    app.commands.catalog = crate::command_ui::Catalog::Reading;
    let _ = app.update_palette(Palette::Query("/".into()));
    let mut loading = app.palette_surface().expect("loading commands palette");
    let loading_texts =
        crate::app::chat_ui::test_support::texts(&mut loading, iced::Size::new(600.0, 480.0));
    assert!(
        loading_texts.iter().any(|text| text == "Loading commands…"),
        "{loading_texts:?}"
    );
    assert!(
        !loading_texts
            .iter()
            .any(|text| text == "No saved commands yet."),
        "{loading_texts:?}"
    );
}

#[test]
fn palette_run_reports_waiting_for_slot_busy_agent_or_immediate_start() {
    use crate::agent_execution::concurrency::SlotOccupancy;
    let command = Uuid::new_v4();
    let base = |session, waits, slots| crate::commands::RunSummary {
        id: crate::model::RunId::new(),
        agent: AgentId::new(),
        provenance: crate::commands::CommandRun {
            command,
            revision: 1,
            hook: None,
            cause_chain: Default::default(),
        },
        origin: crate::agent_execution::Origin::User,
        subject: None,
        input: None,
        project: "/work/app".into(),
        session,
        routing: None,
        accepted_ms: 1,
        state: crate::agent_execution::State::Accepted,
        waits,
        slots,
        unlisted: None,
    };

    // Immediate start when a slot is free keeps the existing copy.
    let immediate = RunOutcome::Started(base(Session::Foreground, None, None));
    assert_eq!(done_headline(&immediate, None), "Started.");
    assert_eq!(
        done_headline(&immediate, Some("pull request #42")),
        "Started on pull request #42."
    );
    assert_eq!(slot_caption(&immediate), None);
    assert_eq!(
        closed_palette_notice(&immediate).message,
        "Command started."
    );

    let bg_immediate = RunOutcome::Started(base(Session::Background, None, None));
    assert_eq!(
        done_headline(&bg_immediate, None),
        "Started in the background. You'll be notified when it finishes."
    );

    // Waiting for an agent slot with interrupted runs holding slots.
    let occupancy = SlotOccupancy {
        running: 4,
        limit: 4,
        interrupted: 3,
        your_interrupted: 0,
    };
    let slot_wait = RunOutcome::Started(base(
        Session::Foreground,
        Some(RunWait::Slot),
        Some(occupancy),
    ));
    assert_eq!(
        done_headline(&slot_wait, None),
        "Waiting for an agent slot. It starts once one is free."
    );
    assert_eq!(
        done_headline(&slot_wait, Some("pull request #42")),
        "Waiting for an agent slot. It starts on pull request #42 once one is free."
    );
    let caption = slot_caption(&slot_wait).expect("names interrupted slot holders");
    assert!(
        caption.contains("3 of 4 agent slots are held by interrupted runs"),
        "{caption}"
    );
    let closed_notice = closed_palette_notice(&slot_wait);
    assert_eq!(closed_notice.message, "Command waiting for an agent slot.");
    assert!(
        closed_notice.details.as_deref().is_some_and(
            |detail| detail.contains("3 of 4 agent slots are held by interrupted runs")
        )
    );

    let bg_slot_wait =
        RunOutcome::ContinuedInBackground(base(Session::Background, Some(RunWait::Slot), None));
    assert_eq!(
        done_headline(&bg_slot_wait, None),
        "Waiting for an agent slot. It runs in the background once one is free, and you'll be notified when it finishes."
    );

    // Waiting for a busy agent's current turn.
    let agent_wait = RunOutcome::Started(base(Session::Foreground, Some(RunWait::Agent), None));
    assert_eq!(
        done_headline(&agent_wait, None),
        "Waiting for the agent to finish its current turn."
    );
    assert_eq!(slot_caption(&agent_wait), None);
    assert_eq!(
        closed_palette_notice(&agent_wait).message,
        "Command waiting for the agent to finish its current turn."
    );

    // Already running / queued reports when it is still waiting for a slot.
    let already_waiting =
        RunOutcome::AlreadyRunning(base(Session::Foreground, Some(RunWait::Slot), None));
    assert_eq!(
        done_headline(&already_waiting, None),
        "Already queued, waiting for an agent slot."
    );
}

/// A run that waits is asked about until it has its slot, and only while the
/// palette shows it waiting.
#[test]
fn a_run_that_waited_for_a_slot_stops_saying_so_once_it_starts() {
    use crate::app::terminal_output_tests::projections;
    let tidy = summary("Tidy up", Accepts::Nothing, None);
    let waiting = RunSummary {
        id: RunId::new(),
        agent: AgentId::new(),
        provenance: crate::commands::CommandRun {
            command: tidy.id,
            revision: 1,
            hook: None,
            cause_chain: Default::default(),
        },
        origin: agent_execution::Origin::User,
        subject: None,
        input: None,
        project: "/work/app".into(),
        session: Session::Foreground,
        routing: None,
        accepted_ms: 1,
        state: RunState::Accepted,
        waits: Some(RunWait::Slot),
        slots: None,
        unlisted: None,
    };
    let run = waiting.id;
    let now = |state, waits| RunSummary {
        state,
        waits,
        ..waiting.clone()
    };
    let read = |summary: RunSummary| {
        let execution = agent_execution::Run {
            id: summary.id,
            agent: summary.agent,
            state: summary.state,
            revision: 1,
            accepted_ms: 1,
            started_ms: None,
            finished_ms: None,
            provider_key: None,
            result: Default::default(),
        };
        Ok(Response::RunStatus(Box::new(crate::commands::Run {
            summary,
            execution,
        })))
    };
    let answer = |app: &mut Cagents, result| {
        app.update_command_run(Action::WaitRead {
            run,
            result: Arc::new(result),
        })
        .units()
    };
    let headline = |app: &Cagents| match &flow(app).stage {
        Stage::Done(outcome, _) => done_headline(outcome, None),
        stage => panic!("{stage:?}"),
    };
    let start = || {
        let mut app = app_with(vec![tidy.clone()]);
        let _ = app.update_palette(super::super::Action::OpenCommands);
        let _ = app.update_command_run(Action::Choose(tidy.id));
        finish(
            &mut app,
            Response::Run(Box::new(RunOutcome::Started(waiting.clone()))),
        );
        app
    };
    const WAITING: &str = "Waiting for an agent slot. It starts once one is free.";

    let mut app = start();
    assert_eq!(headline(&app), WAITING);
    assert!(flow(&app).wait_read.is_some());
    assert_ne!(app.update_command_run(Action::WaitDue(run)).units(), 0);

    // Still waiting, or nobody could say: it asks again.
    assert_ne!(
        answer(&mut app, read(now(RunState::Accepted, Some(RunWait::Slot)))),
        0
    );
    assert_ne!(answer(&mut app, Err("the service is away".into())), 0);
    let unread = || RunError::Unavailable("the store is busy".into());
    assert_ne!(answer(&mut app, Ok(Response::Refused(unread()))), 0);
    assert_eq!(headline(&app), WAITING);

    // It has its slot. Following it moves nothing but the palette.
    let before = projections();
    drop(
        app.update(Message::Palette(super::super::Action::SavedCommand(
            Action::WaitRead {
                run,
                result: Arc::new(read(now(RunState::Running, None))),
            },
        ))),
    );
    assert_eq!(projections(), before);
    assert_eq!(headline(&app), "Started.");
    assert!(flow(&app).wait_read.is_none(), "nothing left to ask");
    let _ = app.update_command_run(Action::WaitDue(run));
    assert!(flow(&app).wait_read.is_none());

    // One cancelled while it waited never started.
    let mut app = start();
    let _ = answer(&mut app, read(now(RunState::Cancelled, None)));
    assert_eq!(headline(&app), "The run was cancelled.");

    // One that can't be read, now or later, is not asked about again, and is
    // no longer said to wait. Its agent is offered only while there is one.
    for (refused, why) in [
        (RunError::PermissionDenied("not yours".into()), "not yours"),
        (
            RunError::RunUnreadable("missing field `project` at line 1 column 2".into()),
            DAMAGED,
        ),
    ] {
        let mut app = start();
        let _ = app.update_command_run(Action::OpenAgent(waiting.agent));
        assert!(flow(&app).awaited.is_some());
        assert_eq!(answer(&mut app, Ok(Response::Refused(refused))), 0);
        assert!(flow(&app).wait_read.is_none());
        assert_eq!(flow(&app).lost.as_deref(), Some(why));
        assert!(flow(&app).awaited.is_none(), "no tab of it will open");
        assert_eq!(app.update_command_run(Action::WaitDue(run)).units(), 0);
        assert!(!flow(&app).typed(), "it was sent, so nothing is kept of it");
        assert!(app.command_run_primary().is_none());
    }

    // Another run's reply is not about this one.
    let mut app = start();
    let _ = app.update_command_run(Action::WaitRead {
        run: RunId::new(),
        result: Arc::new(read(now(RunState::Running, None))),
    });
    assert_eq!(headline(&app), WAITING);

    // While an update is prepared, it waits without asking the service.
    app.window_exit.update_prepared = true;
    let _ = app.update_palette(super::super::Action::SavedCommand(Action::WaitDue(run)));
    assert!(flow(&app).wait_read.is_some());
    app.window_exit.update_prepared = false;

    // Closing the palette ends it, whatever was still on its way.
    let _ = app.update_command_run(Action::Done);
    assert!(app.palette.command_run.is_none());
    let _ = app.update_command_run(Action::WaitDue(run));
    let _ = answer(&mut app, read(now(RunState::Accepted, Some(RunWait::Slot))));
    assert!(app.palette.command_run.is_none());
}

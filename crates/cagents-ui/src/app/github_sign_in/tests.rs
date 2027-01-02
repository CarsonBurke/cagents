use super::*;

fn signed_out_app() -> (Cagents, ProjectId) {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let project = ProjectId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "repo".into(),
        PathBuf::from("/unaccessed"),
        Vec::new(),
        Vec::new(),
    ));
    app.repository_load
        .github_availability
        .insert(project, GitHubAvailability::Unauthenticated);
    (app, project)
}

/// Presses what signs in, and answers the terminal it runs in, once started.
fn press_sign_in(app: &mut Cagents, project: ProjectId) -> CardId {
    drop(app.update(Message::SetUpGitHub(project)));
    let card = app.workspace.focused().expect("the sign-in's terminal");
    assert!(app.card_signs_in_to_github(card));
    drop(app.finish_terminal_start(card));
    card
}

#[test]
fn a_sign_in_runs_once_and_asks_github_again_when_it_ends() {
    let (mut app, project) = signed_out_app();
    let card = press_sign_in(&mut app, project);
    assert_eq!(app.card_state(card).unwrap().title, "Sign in to GitHub");
    let panes = app.workspace.order().count();
    drop(app.update(Message::SetUpGitHub(project)));
    assert_eq!(app.workspace.order().count(), panes, "one is enough");

    assert!(!app.repository_load.generations.contains_key(&project));
    app.status = None;
    app.retire_ended_terminal(card, 0, None, false);
    assert!(app.status.is_none(), "its tab says that it worked");
    drop(app.sync_github_sign_in());
    assert!(
        app.repository_load.generations.contains_key(&project),
        "GitHub is asked again at once"
    );
    let session = app.ended_terminal(card).cloned().unwrap();
    let footer = app.ended_terminal_footer_props(card, &session, false);
    assert_eq!(footer.report.headline, "Signed in to GitHub");
    assert_eq!(
        app.terminal_relaunch(card, &session),
        super::super::terminal_end_ui::TerminalRelaunch::Done
    );
}

#[test]
fn a_sign_in_that_did_not_finish_can_be_started_over() {
    let (mut app, project) = signed_out_app();
    let card = press_sign_in(&mut app, project);
    app.retire_ended_terminal(card, 1, None, false);
    let session = app.ended_terminal(card).cloned().unwrap();
    let footer = app.ended_terminal_footer_props(card, &session, false);
    assert_eq!(footer.report.headline, "Signing in to GitHub didn't finish");
    assert_eq!(footer.report.status, "Not finished");
    assert_eq!(
        app.terminal_relaunch(card, &session),
        super::super::terminal_end_ui::TerminalRelaunch::SignInAgain
    );
}

/// The message about a signed-out GitHub offers to sign in, and goes by
/// itself once GitHub answers.
#[test]
fn a_message_about_github_goes_once_it_answers() {
    let (mut app, project) = signed_out_app();
    let notice = app.github_missing_notice(project);
    assert_eq!(notice.message, "Not signed in to GitHub.");
    app.status = Some(notice);
    drop(app.update(Message::CancelDialog));
    let filed = |app: &Cagents| {
        app.notices
            .entries
            .iter()
            .any(|entry| entry.notice.key == Some(NoticeKey::GitHubMissing(project)))
    };
    assert!(filed(&app));
    assert_eq!(app.github_remedy(project), Some("Sign in"));

    app.repository_load.github_availability.insert(
        project,
        GitHubAvailability::Ready {
            repository_key: GitHubRepoKey::new("github.com", None, "o", "r").unwrap(),
            pull_requests: Vec::new(),
            read: None,
        },
    );
    drop(app.update(Message::CancelDialog));
    assert!(!filed(&app));
    assert_eq!(app.github_remedy(project), None);
}

/// A pull request form that can't create for want of a sign-in gives way to
/// one, and keeps what is typed in it.
#[test]
fn a_pull_request_form_leads_to_the_sign_in() {
    let (mut app, project) = signed_out_app();
    let mut dialog = super::super::tests::pull_request_test_dialog();
    dialog.project_id = project;
    dialog.title = "Authored title".into();
    app.dialogs.pull_request = Some(dialog);
    drop(app.pull_request_edited());
    let words = chat_ui::tests::texts(app.dialog().unwrap(), iced::Size::new(900.0, 900.0));
    for text in ["Not signed in to GitHub.", "Sign in"] {
        assert!(words.iter().any(|word| word == text), "{text}: {words:?}");
    }
    assert!(!words.iter().any(|word| word == "Try again"), "{words:?}");
    press_sign_in(&mut app, project);
    assert!(app.dialogs.pull_request.is_none());
    assert!(
        app.dialogs
            .unsent_pull_requests
            .iter()
            .any(|unsent| unsent.title == "Authored title")
    );
}

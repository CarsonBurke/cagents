use super::*;
use crate::account::UsageStatus;
use crate::app::tests::{
    accessible_nodes, context_inspector_test_app, current_thread_runtime, headless_renderer,
};
use iced_accessibility::accesskit::Role;

/// A window that found every agent it looked for, and asked each who is
/// signed in.
fn app_with(agents: &[(Provider, UsageStatus)]) -> Cagents {
    let mut app = context_inspector_test_app(false);
    app.sidebar_model.data_state = sidebar::SidebarDataState::Ready;
    for provider in Account::REPORTED {
        let answer = agents.iter().find(|(agent, _)| *agent == provider);
        app.account_ui.set_cli_for_test(provider, answer.is_some());
        if let Some((_, status)) = answer {
            answer_with(&mut app, provider, *status);
        }
    }
    app
}

fn answer_with(app: &mut Cagents, provider: Provider, status: UsageStatus) {
    let email = (status == UsageStatus::Ok).then_some("me@example.com");
    app.account_ui.set_answer_for_test(provider, status, email);
}

/// The names of the page's buttons, as a screen reader hears them, and the
/// text it draws, each top to bottom.
fn page(app: &Cagents) -> (Vec<String>, Vec<String>) {
    let page = app.start_page().expect("the start page");
    let mut view = app.start_page_view(page);
    let size = iced::Size::new(900.0, 1_600.0);
    let buttons = accessible_nodes(&mut view, &headless_renderer(), size)
        .iter()
        .filter(|node| node.node().role() == Role::Button)
        .filter_map(|node| node.node().label().or(node.node().value()))
        .map(str::to_owned)
        .collect();
    (buttons, chat_ui::test_support::texts(&mut view, size))
}

/// What the page has for a screen reader to say of itself, one for each place
/// that says something.
fn said(app: &Cagents) -> Vec<Option<String>> {
    let mut view = app.start_page_view(app.start_page().expect("the start page"));
    let size = iced::Size::new(900.0, 1_600.0);
    accessible_nodes(&mut view, &headless_renderer(), size)
        .iter()
        .filter(|node| node.node().role() == Role::Status)
        .map(|node| node.node().label().map(str::to_owned))
        .collect()
}

/// The messages `task` ends with.
fn messages(task: Task<Message>) -> Vec<Message> {
    use cosmic::iced::futures::StreamExt;
    current_thread_runtime().block_on(async {
        let Some(stream) = iced::runtime::task::into_stream(task) else {
            return Vec::new();
        };
        stream
            .filter_map(|action| async move {
                match action {
                    iced::runtime::Action::Output(cosmic::Action::App(message)) => Some(message),
                    _ => None,
                }
            })
            .collect()
            .await
    })
}

#[test]
fn a_first_run_offers_one_folder_button_and_a_fix_for_every_agent() {
    let app = app_with(&[
        (Provider::Claude, UsageStatus::NeedsLogin),
        (Provider::Muse, UsageStatus::Ok),
    ]);
    assert_eq!(app.start_page(), Some(Page::First));
    // Those installed come before those that aren't, and none is left out.
    let agents: Vec<_> = app
        .start_page_agents()
        .into_iter()
        .map(|(provider, _)| provider)
        .collect();
    assert_eq!(agents.len(), Account::REPORTED.len());
    assert!(
        agents[..2].contains(&Provider::Claude) && agents[..2].contains(&Provider::Muse),
        "{agents:?}"
    );

    let (buttons, _) = page(&app);
    assert_eq!(
        buttons
            .iter()
            .filter(|name| name.contains("folder"))
            .count(),
        1
    );
    assert!(
        buttons.contains(&"Clone a repository".to_owned()),
        "{buttons:?}"
    );
    assert!(
        buttons.contains(&"Sign in to Claude Code".to_owned()),
        "{buttons:?}"
    );
    for missing in agents[2..].iter().copied() {
        let install = format!("Install {}", install::name(missing));
        assert!(buttons.contains(&install), "{install}: {buttons:?}");
    }
    // What nothing can be done with yet stays away.
    for absent in ["New chat", "New terminal", "New browser"] {
        assert!(
            !buttons.iter().any(|name| name.contains(absent)),
            "{absent}"
        );
    }
}

#[test]
fn an_agent_is_never_called_ready_before_it_answered() {
    let mut app = app_with(&[]);
    app.account_ui.set_cli_for_test(Provider::Codex, true);
    assert_eq!(
        app.account_ui.readiness(Provider::Codex),
        Readiness::Checking
    );
    assert!(app.start_page_checking());
    assert!(!app.agent_ready());
}

/// Codex deletes a stored API key as its sign-in starts, so the page never
/// offers that to someone whose agent may be working on one. After a check
/// that failed, every other agent keeps its sign-in.
#[test]
fn a_codex_that_may_have_a_key_is_not_offered_a_sign_in() {
    let app = app_with(&[(Provider::Codex, UsageStatus::Unavailable)]);
    for provider in [Provider::Codex, Provider::Claude] {
        for (readiness, offered) in [
            (Readiness::SignedOut { again: false }, true),
            (
                Readiness::Unconfirmed { signed_in_at: None },
                provider != Provider::Codex,
            ),
        ] {
            let mut button = app
                .agent_remedy(provider, readiness, false)
                .expect("a way on");
            let size = iced::Size::new(400.0, 100.0);
            let labels: Vec<_> = accessible_nodes(&mut button, &headless_renderer(), size)
                .iter()
                .filter_map(|node| node.node().label().map(str::to_owned))
                .collect();
            assert_eq!(
                labels.iter().any(|label| label.starts_with("Sign in to")),
                offered,
                "{provider:?} {readiness:?}: {labels:?}"
            );
        }
    }
    let (buttons, texts) = page(&app);
    assert!(
        !buttons.contains(&"Sign in to Codex".to_owned()),
        "{buttons:?}"
    );
    assert!(
        texts.contains(&"Ready (doesn't report sign-in)".to_owned()),
        "{texts:?}"
    );
}

/// Presses Install for `provider` and answers the pane it opened.
fn press_install(app: &mut Cagents, provider: Provider) -> CardId {
    let _ = app.update(Message::AccountUi(account_ui::Action::Install(provider)));
    app.workspace.focused().expect("the install's terminal")
}

/// Lets the look that follows an install answer.
fn look(app: &mut Cagents, provider: Provider, found: bool) {
    let _ = app.sync_installs();
    assert!(app.account_ui.looking_for_test());
    app.account_ui.found_for_test(provider, found);
}

/// An installer's word that it worked isn't enough, and its failing isn't the
/// end: the agent being there is what counts.
#[test]
fn an_install_ends_as_the_agent_is_found_or_not() {
    for (code, found) in [(0, true), (0, false), (1, true), (1, false)] {
        let mut app = app_with(&[(Provider::Codex, UsageStatus::NeedsLogin)]);
        // No other window shows a pane, which closing one waits to know.
        app.shared_views.registry_unavailable = true;
        app.active_workspace = Some("/fixture".into());
        app.account_ui.set_cli_for_test(Provider::Claude, false);
        app.account_ui.set_cli_for_test(Provider::Codex, false);
        let _ = app.sync_start_page();
        let card = press_install(&mut app, Provider::Claude);
        assert!(app.account_ui.installing(Provider::Claude));
        // Pressed twice, it still runs once.
        let _ = app.update(Message::AccountUi(account_ui::Action::Install(
            Provider::Claude,
        )));
        assert_eq!(app.workspace.focused(), Some(card));

        // It started before it ended.
        drop(app.finish_terminal_start(card));
        app.retire_ended_terminal(card, code, None, false);
        look(&mut app, Provider::Claude, found);
        let ended = messages(app.sync_installs());
        let _ = app.sync_start_page();
        assert_eq!(app.start_ui.waiting_in, app.active_workspace);
        let Some(CardKind::Terminal(session)) = app.card_state(card).map(|state| &state.kind)
        else {
            panic!("the install's terminal");
        };
        let session = session.clone();
        let (end, relaunch) = if found {
            (
                account_ui::InstallEnd::Installed,
                terminal_end_ui::TerminalRelaunch::Done,
            )
        } else {
            (
                account_ui::InstallEnd::Missing,
                terminal_end_ui::TerminalRelaunch::InstallAgain,
            )
        };
        assert_eq!(
            app.install_end(card, &session),
            Some((Provider::Claude, end)),
            "exit {code}, found {found}"
        );
        assert_eq!(app.terminal_relaunch(card, &session), relaunch);
        for message in ended {
            let _ = app.update(message);
        }
        assert_eq!(
            app.terminal_close_state.completed_release == Some(card),
            found,
            "exit {code}, found {found}"
        );
    }
}

/// An install that ended is judged only by an answer: not by one from before a
/// restart, nor by a look that failed. Neither runs the installer again.
#[test]
fn an_install_nobody_looked_for_is_not_called_missing() {
    let mut app = app_with(&[(Provider::Codex, UsageStatus::NeedsLogin)]);
    app.account_ui.set_cli_for_test(Provider::Claude, false);
    let card = press_install(&mut app, Provider::Claude);
    // It started before it ended.
    drop(app.finish_terminal_start(card));
    app.retire_ended_terminal(card, 0, None, false);
    app.account_ui.forget_installs_for_test();
    let end = |app: &Cagents| {
        let session = app.ended_terminal(card).expect("the ended install");
        let (_, end) = app.install_end(card, session).expect("an install");
        (end, app.terminal_relaunch(card, session))
    };
    let looking = (
        account_ui::InstallEnd::Looking,
        terminal_end_ui::TerminalRelaunch::LookAgain,
    );

    let _ = app.sync_installs();
    assert!(app.account_ui.looking_for_test());
    assert_eq!(end(&app), looking);

    app.account_ui.look_failed_for_test();
    let _ = app.sync_installs();
    assert_eq!(
        end(&app),
        (
            account_ui::InstallEnd::Unknown,
            terminal_end_ui::TerminalRelaunch::LookAgain
        )
    );
    assert!(!app.account_ui.installing(Provider::Claude));

    let _ = app.update(Message::Start(Action::CheckAgain {
        provider: None,
        account: None,
    }));
    assert_eq!(end(&app), looking);
    app.account_ui.found_for_test(Provider::Claude, true);
    let _ = app.sync_installs();
    assert_eq!(end(&app).0, account_ui::InstallEnd::Installed);
}

/// A copy of an install's tab would run the installer again.
#[test]
fn an_install_is_not_duplicated() {
    let mut app = app_with(&[]);
    let card = press_install(&mut app, Provider::Claude);
    let panes = app.workspace.order().count();
    let source = app.card_state(card).cloned().expect("the install's card");
    let _ = app.duplicate_pane(source);
    assert_eq!(app.workspace.order().count(), panes);
}

fn clone_action(app: &mut Cagents, action: clone::Action) {
    let _ = app.update(Message::Start(Action::Clone(action)));
}

/// Fills in the clone form and presses Clone.
fn submit_clone(app: &mut Cagents, address: &str) {
    clone_action(app, clone::Action::Open);
    clone_action(app, clone::Action::Address(clone::Typed(address.into())));
    clone_action(
        app,
        clone::Action::FolderChosen(Ok(Some("/srv/code".into()))),
    );
    clone_action(app, clone::Action::Submit);
}

/// Clones a repository and answers the pane it runs in, once it started.
fn press_clone(app: &mut Cagents) -> CardId {
    submit_clone(app, "owner/repository");
    let card = app.workspace.focused().expect("the clone's terminal");
    drop(app.finish_terminal_start(card));
    card
}

/// Ends the clone in `card`, and answers whether that opens its project.
fn end_clone(app: &mut Cagents, card: CardId, code: u32, signal: Option<&str>) -> bool {
    app.status = None;
    app.retire_ended_terminal(card, code, signal, false);
    let worked = messages(app.sync_start_page())
        .into_iter()
        .filter(|message| matches!(message, Message::Start(Action::Clone(_))))
        .collect::<Vec<_>>();
    for message in worked {
        let _ = app.update(message);
    }
    app.start_ui.opened_clone == Some(card)
}

#[test]
fn a_repository_can_be_cloned_beside_the_projects_there_are() {
    let app = app_with(&[(Provider::Codex, UsageStatus::Ok)]);
    let mut view = app.start_page_view(Page::Choose);
    let size = iced::Size::new(900.0, 1_600.0);
    let nodes = accessible_nodes(&mut view, &headless_renderer(), size);
    for button in ["Open another folder", "Clone a repository"] {
        assert!(
            nodes.iter().any(|node| node.node().label() == Some(button)),
            "{button}"
        );
    }
}

/// A password in an address stops the clone, and is never said again.
#[test]
fn a_refused_address_opens_nothing_and_is_not_repeated() {
    let mut app = app_with(&[(Provider::Codex, UsageStatus::Ok)]);
    submit_clone(&mut app, "https://me:hunter2@example.com/o/r");
    assert_eq!(app.start_page(), Some(Page::First));
    assert!(app.status.is_none());
    let (buttons, texts) = page(&app);
    assert!(buttons.contains(&"Clone".to_owned()), "{buttons:?}");
    assert!(
        texts.contains(&"Remove what comes before the @ in the address.".to_owned()),
        "{texts:?}"
    );
    assert!(!format!("{:?}", app.start_ui).contains("hunter2"));
    let typed = clone::Action::Address(clone::Typed("hunter2".into()));
    assert!(!format!("{typed:?}").contains("hunter2"));

    clone_action(&mut app, clone::Action::Cancel);
    let (buttons, _) = page(&app);
    assert!(!buttons.contains(&"Clone".to_owned()), "{buttons:?}");
}

/// What may be a password isn't kept for the window's next process, not even
/// while it is typed, nor what is left of it as it is taken out.
#[test]
fn a_login_typed_into_an_address_is_not_kept() {
    let mut app = app_with(&[]);
    clone_action(&mut app, clone::Action::Open);
    for (typed, kept) in [
        ("https://", "https://"),
        ("https://hunter2@host/o/r", ""),
        ("https://hunter2host/o/r", ""),
        ("", ""),
        ("GIT_TOKEN", "GIT_TOKEN"),
        ("GIT_TOKEN=", ""),
        ("GIT_TOKEN=hunter2", ""),
        ("GIT_TOKEN", ""),
        ("", ""),
        ("-chttp.extraHeader", "-chttp.extraHeader"),
        ("-chttp.extraHeader=", ""),
        ("-chttp.extraHeader=hunter2", ""),
        ("", ""),
        ("https://host/o/r", "https://host/o/r"),
    ] {
        clone_action(&mut app, clone::Action::Address(clone::Typed(typed.into())));
        let form = serde_json::to_value(app.kept_clone()).unwrap();
        assert_eq!(form["address"], kept, "{typed}");
    }
}

#[test]
fn a_clone_runs_in_its_own_terminal() {
    let mut app = app_with(&[(Provider::Codex, UsageStatus::Ok)]);
    let card = press_clone(&mut app);
    let source = app.card_state(card).cloned().expect("the clone's card");
    assert_eq!(source.title, "Clone repository");
    let CardKind::Terminal(session) = &source.kind else {
        panic!("a terminal");
    };
    assert_eq!(
        crate::clone_recipe::folder(&session.launch),
        Some(Path::new("/srv/code/repository"))
    );
    // What was typed at Git's own question stays out of any file.
    assert_eq!(session.transcript_path, None);
    // A copy of its tab would clone over the first.
    let panes = app.workspace.order().count();
    let _ = app.duplicate_pane(source);
    assert_eq!(app.workspace.order().count(), panes);
}

/// The login shell names itself and its folder, before and after the end,
/// which isn't what either tab is for.
#[test]
fn an_install_and_a_clone_keep_their_names() {
    let mut app = app_with(&[(Provider::Codex, UsageStatus::Ok)]);
    let clone = press_clone(&mut app);
    let _ = app.update(Message::AccountUi(account_ui::Action::Install(
        Provider::Claude,
    )));
    let install = app.workspace.focused().expect("the install's terminal");
    drop(app.finish_terminal_start(install));
    for (card, title) in [
        (clone, "Clone repository".to_owned()),
        (
            install,
            format!("Install {}", install::name(Provider::Claude)),
        ),
    ] {
        assert!(!app.apply_reported_title(card, "fish · home".into()));
        app.retire_ended_terminal(card, 1, None, false);
        assert!(!app.apply_reported_title(card, "bash · home".into()));
        let state = app.card_state(card).expect("its card");
        assert_eq!(app.card_automatic_title(state), title);
    }

    // An ordinary terminal still goes by what it reports.
    let mut app = context_inspector_test_app(true);
    let terminal = app.workspace.focused().expect("a terminal");
    assert!(app.apply_reported_title(terminal, "fish · src".into()));
}

/// Only one that worked opens by itself. One to look at first offers it, and
/// one that failed offers another try. None is announced beside its own tab.
#[test]
fn a_clone_ends_as_its_terminal_did() {
    use terminal_end_ui::TerminalRelaunch::{CloneAgain, OpenProject};
    for (code, signal, end, relaunch) in [
        (0, None, clone::CloneEnd::Cloned, OpenProject),
        (3, None, clone::CloneEnd::LookFirst, OpenProject),
        (1, None, clone::CloneEnd::Failed, CloneAgain),
        (0, Some("Killed"), clone::CloneEnd::Failed, CloneAgain),
    ] {
        let mut app = app_with(&[(Provider::Codex, UsageStatus::Ok)]);
        let card = press_clone(&mut app);
        let _ = app.workspace.resize_viewport(900.0);
        assert_eq!(
            app.workspace.visibility(card),
            Some(VisibilityClass::Visible)
        );
        let opened = end_clone(&mut app, card, code, signal);
        assert_eq!(opened, end == clone::CloneEnd::Cloned, "{end:?}");
        assert!(app.status.is_none(), "{end:?}");
        let session = app.ended_terminal(card).expect("the ended clone");
        assert_eq!(
            clone::clone_end(session),
            Some((Path::new("/srv/code/repository"), end))
        );
        assert_eq!(app.terminal_relaunch(card, session), relaunch);

        // Pressed, it opens unless there is nothing to open.
        app.start_ui.clone = None;
        clone_action(&mut app, clone::Action::Open);
        clone_action(&mut app, clone::Action::OpenProject(card));
        assert_eq!(
            app.start_ui.clone.is_none(),
            end != clone::CloneEnd::Failed,
            "{end:?}"
        );
    }
}

/// The background service forgets a final screen when it restarts, and a
/// clone's is saved nowhere, so there is nothing above the footer to look at.
#[test]
fn a_clone_to_look_at_first_is_checked_again_once_its_screen_is_gone() {
    use terminal_end_ui::{RetainedOutput, TerminalRelaunch};
    let mut app = app_with(&[(Provider::Codex, UsageStatus::Ok)]);
    let card = press_clone(&mut app);
    end_clone(&mut app, card, 3, None);
    let session = app.ended_terminal(card).expect("the ended clone").clone();
    let footer = app.ended_terminal_footer_props(card, &session, false);
    assert_eq!(footer.report.status, "Look above");

    app.terminal_recovery
        .retained_outputs
        .insert(session.id, RetainedOutput::Discarded);
    let footer = app.ended_terminal_footer_props(card, &session, false);
    assert_eq!(footer.report.status, "May be incomplete");
    assert_eq!(
        footer.report.headline,
        "repository is in its folder. Try again to check it"
    );
    assert_eq!(
        app.terminal_relaunch(card, &session),
        TerminalRelaunch::CloneAgain
    );
}

/// A second report of the same end is no news.
#[test]
fn a_clone_opens_once() {
    let mut app = app_with(&[(Provider::Codex, UsageStatus::Ok)]);
    let card = press_clone(&mut app);
    assert!(end_clone(&mut app, card, 0, None));
    app.start_ui.opened_clone = None;
    assert!(!end_clone(&mut app, card, 0, None));
}

/// Someone who has gone elsewhere stays there, and hears how it went.
#[test]
fn a_clone_does_not_take_a_reader_who_left_it() {
    for (code, notice) in [
        (0, "Cloned repository. Open it from its tab."),
        (1, "repository wasn't cloned. Try again from its tab."),
        (
            3,
            "repository is in its folder. Look at its tab before you open it.",
        ),
    ] {
        let mut app = app_with(&[(Provider::Codex, UsageStatus::Ok)]);
        let card = press_clone(&mut app);
        let _ = app.workspace.remove_cards(&HashSet::from([card]));
        assert!(!end_clone(&mut app, card, code, None));
        app.report_status_notice();
        let key = NoticeKey::Terminal(card, TerminalTopic::Runtime);
        assert_eq!(
            app.notices
                .entries
                .iter()
                .filter(|entry| entry.notice.key.as_ref() == Some(&key))
                .map(|entry| entry.notice.message.as_str())
                .collect::<Vec<_>>(),
            [notice]
        );
        // Opened from its tab, it no longer asks for that.
        let _ = app.open_clone(card);
        assert_eq!(app.notices.has(key), code == 1);
    }
}

/// Enter on the final screen does what the footer's button does, rather than
/// running a finished clone again.
#[test]
fn enter_on_a_finished_clone_opens_it() {
    let mut app = app_with(&[(Provider::Codex, UsageStatus::Ok)]);
    let card = press_clone(&mut app);
    assert!(end_clone(&mut app, card, 0, None));
    app.start_ui.opened_clone = None;
    // Seen long enough ago that Enter wasn't meant for Git.
    app.terminal_recovery.ends_seen.clear();
    let _ = app.relaunch_from_ended_screen(card);
    assert_eq!(app.start_ui.opened_clone, Some(card));
    assert!(app.ended_terminal(card).is_some());
}

/// The pane is the only thing on screen until the project is there, and the
/// only account of a project that didn't open.
#[test]
fn a_clones_pane_closes_once_its_project_shows() {
    let mut app = app_with(&[(Provider::Codex, UsageStatus::Ok)]);
    // No other window shows a pane, which closing one waits to know.
    app.shared_views.registry_unavailable = true;
    let card = press_clone(&mut app);
    assert!(end_clone(&mut app, card, 0, None));
    assert!(app.tidy_opened_clone().is_none());
    assert_eq!(app.start_ui.opened_clone, Some(card));

    let _ = app.workspace.remove_cards(&HashSet::from([card]));
    assert!(app.tidy_opened_clone().is_none(), "no project shows yet");
    app.active_workspace = Some("/srv/code/repository".into());
    assert!(app.tidy_opened_clone().is_some());
    assert_eq!(app.start_ui.opened_clone, None);
    assert_eq!(app.terminal_close_state.completed_release, Some(card));
}

/// Every agent the page can list has a command to run and a page to read.
#[test]
fn every_agent_can_be_installed_as_its_maker_says() {
    for provider in Account::REPORTED {
        assert!(install::command(provider).contains("https://"));
        assert!(install::page(provider).starts_with("https://"));
    }
}

#[test]
fn the_sidebar_leaves_the_folder_button_to_the_page() {
    let mut app = app_with(&[(Provider::Codex, UsageStatus::Ok)]);
    let _ = app.sync_start_page();
    assert!(app.sidebar_model.beside_start_page);
    app.active_workspace = Some("/fixture".into());
    let _ = app.sync_start_page();
    assert!(!app.sidebar_model.beside_start_page);
}

/// Opening the first folder reads the projects again. The page does not
/// blink away for it.
#[test]
fn reading_the_projects_again_keeps_the_page() {
    let mut app = app_with(&[(Provider::Codex, UsageStatus::Ok)]);
    app.sidebar_model.data_state = sidebar::SidebarDataState::Loading;
    assert_eq!(app.start_page(), Some(Page::Loading));
    app.sidebar_model.data_state = sidebar::SidebarDataState::Ready;
    let _ = app.sync_start_page();
    app.sidebar_model.data_state = sidebar::SidebarDataState::Loading;
    assert_eq!(app.start_page(), Some(Page::First));
}

#[test]
fn a_project_opens_a_conversation_only_where_an_agent_could_answer() {
    let mut app = app_with(&[(Provider::Codex, UsageStatus::Ok)]);
    app.active_workspace = Some("/fixture".into());
    let _ = app.ensure_default_pane();
    let card = app.workspace.focused().expect("a new conversation");
    assert!(matches!(
        app.card_state(card).unwrap().kind,
        CardKind::Chat(_)
    ));

    let mut app = app_with(&[(Provider::Codex, UsageStatus::NeedsLogin)]);
    app.active_workspace = Some("/fixture".into());
    let _ = app.ensure_default_pane();
    assert_eq!(app.start_page(), Some(Page::Scoped));
    assert!(app.start_page_needs_agent());
    let (buttons, text) = page(&app);
    assert!(
        buttons.contains(&"Sign in to Codex".to_owned()),
        "{buttons:?}"
    );
    assert!(
        buttons.contains(&"New chat".to_owned()),
        "it can still be tried: {buttons:?}"
    );
    assert!(
        text.contains(&"No agent is ready yet".to_owned()),
        "{text:?}"
    );
}

#[test]
fn the_page_leads_with_the_agent_nearest_to_ready() {
    // Installed and never signed in to comes before one not installed.
    let app = app_with(&[(Provider::Claude, UsageStatus::NeedsLogin)]);
    assert_eq!(app.agent_to_fix(), Some(Provider::Claude));
    // One that was signed in here before comes before one that never was.
    let mut app = app_with(&[
        (Provider::Codex, UsageStatus::NeedsLogin),
        (Provider::Claude, UsageStatus::NeedsLogin),
    ]);
    assert_eq!(app.agent_to_fix(), Some(Provider::Codex));
    app.account_ui.set_answer_for_test(
        Provider::Claude,
        UsageStatus::NeedsLogin,
        Some("me@example.com"),
    );
    assert_eq!(app.agent_to_fix(), Some(Provider::Claude));
    let app = app_with(&[]);
    assert_eq!(app.agent_to_fix(), Some(Provider::Codex));
}

#[test]
fn a_project_that_waited_opens_its_conversation_once_an_agent_is_ready() {
    let mut app = app_with(&[(Provider::Codex, UsageStatus::NeedsLogin)]);
    app.active_workspace = Some("/fixture".into());
    let _ = app.sync_start_page();
    assert_eq!(app.start_ui.waiting_in, app.active_workspace);
    // Asked again, it is no longer known to be signed out, nor to be ready.
    app.account_ui.look_again();
    answer_with(&mut app, Provider::Codex, UsageStatus::Ok);
    assert!(app.start_page_needs_agent(), "the list stays until then");
    let ready = messages(app.sync_start_page());
    assert!(
        ready
            .iter()
            .any(|message| matches!(message, Message::Start(Action::AgentReady))),
        "{ready:?}"
    );
    let _ = app.update(Message::Start(Action::AgentReady));
    let card = app.workspace.focused().expect("a new conversation");
    assert!(matches!(
        app.card_state(card).unwrap().kind,
        CardKind::Chat(_)
    ));
    assert_eq!(app.start_ui.waiting_in, None);

    // A project left before then opens nothing later.
    let mut app = app_with(&[(Provider::Codex, UsageStatus::NeedsLogin)]);
    app.active_workspace = Some("/fixture".into());
    let _ = app.sync_start_page();
    app.active_workspace = Some("/other".into());
    answer_with(&mut app, Provider::Codex, UsageStatus::Ok);
    let ready = messages(app.sync_start_page());
    assert!(
        !ready
            .iter()
            .any(|message| matches!(message, Message::Start(Action::AgentReady)))
    );
    assert_eq!(app.start_ui.waiting_in, None);
}

/// The first check can end after the folder was opened. The conversation
/// nothing can answer gives way to the page, unless it is being used.
#[test]
fn a_conversation_opened_before_the_agents_answered_gives_way_to_the_page() {
    let opened = |typed: Option<char>| {
        let mut app = app_with(&[]);
        app.account_ui.set_cli_for_test(Provider::Codex, true);
        app.account_ui.look_again();
        app.active_workspace = Some("/fixture".into());
        let _ = app.ensure_default_pane();
        let card = app.workspace.focused().expect("a new conversation");
        assert!(app.chat_is_unused_default(card));
        if let Some(typed) = typed {
            let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
                panic!("a chat");
            };
            runtime.composer_action(iced::widget::text_editor::Action::Edit(
                iced::widget::text_editor::Edit::Insert(typed),
            ));
        }
        answer_with(&mut app, Provider::Codex, UsageStatus::NeedsLogin);
        let asked = messages(app.sync_start_page())
            .iter()
            .any(|message| matches!(message, Message::Start(Action::NoAgentUsable)));
        let _ = app.update(Message::Start(Action::NoAgentUsable));
        (app, asked)
    };
    let (app, asked) = opened(None);
    assert!(asked);
    assert_eq!(app.start_page(), Some(Page::Scoped));
    assert_eq!(app.start_ui.waiting_in, app.active_workspace);
    let (app, asked) = opened(Some('F'));
    assert!(!asked);
    assert_eq!(app.start_page(), None);
}

/// Someone who installs an agent from a terminal beside the window comes back
/// to a page that has looked again, though it was never covered.
#[test]
fn coming_back_to_a_window_in_view_looks_for_agents_again() {
    let come_back = |app: &mut Cagents| {
        drop(app.main_window_focus_changed(false));
        drop(app.main_window_focus_changed(true));
        app.account_ui.looking_for_test()
    };
    let mut app = app_with(&[]);
    app.refresh_ui.focused = true;
    drop(app.main_window_occlusion_changed(false));
    assert!(app.start_page_lists_agents());
    assert!(come_back(&mut app));

    // Elsewhere, going back and forth costs nothing.
    let mut app = context_inspector_test_app(true);
    app.refresh_ui.focused = true;
    drop(app.main_window_occlusion_changed(false));
    assert!(!app.start_page_lists_agents());
    assert!(!come_back(&mut app));
}

/// Signing in from a terminal is noticed on the way back, whether the window
/// stayed in view or is only now known to be.
#[test]
fn coming_back_asks_a_signed_out_agent_again() {
    for in_view in [true, false] {
        let mut app = app_with(&[(Provider::Codex, UsageStatus::NeedsLogin)]);
        app.refresh_ui.focused = true;
        if in_view {
            drop(app.main_window_occlusion_changed(false));
        }
        assert!(!app.account_ui.awaits_login_for_test(Provider::Codex));
        drop(app.main_window_focus_changed(false));
        drop(app.main_window_focus_changed(true));
        assert!(app.account_ui.awaits_login_for_test(Provider::Codex));
    }
}

/// Where the person chose a terminal to open first, an agent becoming ready
/// starts no conversation on its own.
#[test]
fn a_ready_agent_opens_nothing_where_conversations_are_not_the_first_pane() {
    let mut app = app_with(&[(Provider::Codex, UsageStatus::NeedsLogin)]);
    app.settings.default_worktree_pane = crate::settings::DefaultPane::Terminal;
    app.active_workspace = Some("/fixture".into());
    let _ = app.sync_start_page();
    answer_with(&mut app, Provider::Codex, UsageStatus::Ok);
    let ready = messages(app.sync_start_page());
    assert!(
        !ready
            .iter()
            .any(|message| matches!(message, Message::Start(Action::AgentReady)))
    );
}

#[test]
fn this_computers_saved_conversations_appear_only_once_there_are_some() {
    let app = app_with(&[(Provider::Codex, UsageStatus::Ok)]);
    let (buttons, text) = page(&app);
    assert!(!text.iter().any(|line| line.contains("aved chats")));
    assert!(!buttons.iter().any(|name| name.contains("aved chats")));
}

/// A sign-in outside every project has no row to go back to it by, so what
/// would start it again leads to it.
#[test]
fn an_open_sign_in_is_shown_rather_than_started_again() {
    let mut app = app_with(&[(Provider::Claude, UsageStatus::NeedsLogin)]);
    let id = app.account_ui.sign_in_account(Provider::Claude).unwrap();
    let button = |app: &Cagents| {
        let mut remedy = app
            .agent_remedy(
                Provider::Claude,
                Readiness::SignedOut { again: false },
                false,
            )
            .expect("a way on");
        accessible_nodes(
            &mut remedy,
            &headless_renderer(),
            iced::Size::new(400.0, 100.0),
        )
        .iter()
        .find(|node| node.node().role() == Role::Button)
        .map(|node| {
            (
                node.node().label().map(str::to_owned),
                node.node().is_disabled(),
            )
        })
        .expect("a button")
    };
    assert_eq!(button(&app), (Some("Sign in to Claude Code".into()), false));

    let _ = app.update(Message::Start(Action::SignIn {
        provider: Provider::Claude,
        account: id.clone(),
    }));
    assert!(button(&app).1, "nothing to show while it starts");
    let owner = app.account_ui.probe_owner(&id).unwrap();
    let _ = app.update(Message::AccountUi(account_ui::Action::LoginReady {
        owner,
        id: id.clone(),
        provider: Provider::Claude,
        device: false,
        program: Ok(("/tools/claude".into(), None)),
    }));
    let sign_in = app.workspace.focused().expect("the sign-in's terminal");
    assert_eq!(
        button(&app),
        (Some("Show sign-in to Claude Code".into()), false)
    );

    // The Accounts page asks for a sign-in the same way whatever is open.
    let cards = app.durable.cards.len();
    let task = app.update_account_ui(account_ui::Action::SignIn(id.clone()));
    assert!(matches!(
        messages(task).as_slice(),
        [Message::Sidebar(SidebarAction::OpenCard { card })] if *card == sign_in
    ));
    assert_eq!(app.durable.cards.len(), cards);

    // Hidden while the daemon closes it, it can't be shown, and no other
    // starts until it is gone.
    app.terminal_close_state.hidden.insert(sign_in);
    assert!(app.signing_in(&id));
    assert_eq!(app.running_sign_in_card(&id), None);
    assert_eq!(button(&app), (Some("Sign in to Claude Code".into()), true));
    app.status = None;
    assert!(messages(app.update_account_ui(account_ui::Action::SignIn(id))).is_empty());
    let notice = app.status.as_ref().expect("why nothing happens");
    assert!(notice.message.contains("still closing"));
    assert_eq!(app.durable.cards.len(), cards);
}

/// The page comes back by itself once a sign-in started there works, and the
/// project still waits for its conversation. A sign-in started anywhere else
/// that leads back to nothing leaves its tab to the reader.
#[test]
fn a_sign_in_started_here_closes_its_tab_and_keeps_the_wait() {
    for from_page in [true, false] {
        let mut app = app_with(&[(Provider::Claude, UsageStatus::NeedsLogin)]);
        // No other window shows a pane, which closing one waits to know.
        app.shared_views.registry_unavailable = true;
        app.active_workspace = Some("/fixture".into());
        let _ = app.sync_start_page();
        let id = app.account_ui.sign_in_account(Provider::Claude).unwrap();
        let _ = app.update(if from_page {
            Message::Start(Action::SignIn {
                provider: Provider::Claude,
                account: id.clone(),
            })
        } else {
            Message::AccountUi(account_ui::Action::SignIn(id.clone()))
        });
        let owner = app.account_ui.probe_owner(&id).unwrap();
        let _ = app.update(Message::AccountUi(account_ui::Action::LoginReady {
            owner,
            id,
            provider: Provider::Claude,
            device: false,
            program: Ok(("/tools/claude".into(), None)),
        }));
        let sign_in = app.workspace.focused().expect("the sign-in's terminal");
        assert_eq!(app.card_signs_in_to(sign_in), Some(Provider::Claude));
        assert_eq!(app.start_ui.signing_in.is_some(), from_page);

        app.retire_ended_terminal(sign_in, 0, None, false);
        let _ = app.sync_sign_ins();
        // An update that is taking the window isn't stopped by it.
        app.window_exit.update_prepared = true;
        let _ = app.tidy_ended_terminal(sign_in);
        assert_eq!(app.terminal_close_state.completed_release, None);
        app.window_exit.update_prepared = false;
        let _ = app.update(Message::AccountUi(account_ui::Action::SignInWorked(
            sign_in,
        )));
        assert_eq!(
            app.terminal_close_state.completed_release == Some(sign_in),
            from_page,
            "started from the page: {from_page}"
        );
        if from_page {
            let _ = app.sync_start_page();
            assert_eq!(app.start_ui.waiting_in, app.active_workspace);
        }
    }
}

/// Someone with projects is asked which one, never sent back to the first
/// steps, also where the last folder they picked could not be read.
#[test]
fn projects_with_none_chosen_are_offered_by_name() {
    let mut app = app_with(&[]);
    app.sidebar_model = sidebar::test_support::panel_model();
    app.active_workspace = None;
    let name = app.sidebar_model.projects[0].name.clone();
    app.sidebar_model.projects[0].repository = "/repo/cagents/.git".into();
    for state in [
        sidebar::SidebarDataState::Ready,
        sidebar::SidebarDataState::Loading,
        sidebar::SidebarDataState::Error("not a folder".into()),
    ] {
        app.sidebar_model.data_state = state;
        let _ = app.sync_start_page();
        assert_eq!(app.start_page(), Some(Page::Choose));
        assert!(!app.sidebar_model.beside_start_page);
        let (buttons, text) = page(&app);
        assert!(buttons.contains(&format!("Open {name}")), "{buttons:?}");
        assert!(text.contains(&"Choose a project".to_owned()), "{text:?}");
        // The folder the person opened, not where Git keeps its own files.
        assert!(text.contains(&"/repo/cagents".to_owned()), "{text:?}");
    }
}

/// A channel has no title until something is said in it.
#[test]
fn a_channel_without_a_title_is_headed_by_its_folder() {
    let mut app = app_with(&[(Provider::Claude, UsageStatus::NeedsLogin)]);
    app.active_workspace = Some("/fixture/storefront".into());
    let channel = crate::model::ProjectChannel {
        id: crate::model::ChannelId::new(),
        project_id: crate::model::ProjectId::new(),
        title: String::new(),
        title_source: Default::default(),
        ordinal: 0,
        checkout: None,
        shared: false,
        cards: Vec::new(),
        focused: None,
    };
    let durable = Arc::make_mut(&mut app.durable);
    durable.active_channel = Some(channel.id);
    durable.channels.push(channel);
    let _ = app.sync_start_page();
    let (_, text) = page(&app);
    assert!(text.contains(&"storefront".to_owned()), "{text:?}");
}

/// Someone whose saved layout can't be read isn't new here, and isn't
/// greeted as if they were.
#[test]
fn a_window_that_could_not_read_its_layout_says_so() {
    let mut app = app_with(&[(Provider::Codex, UsageStatus::Ok)]);
    let welcomes = |app: &Cagents| {
        page(app)
            .1
            .iter()
            .any(|text| text.contains("Put coding agents to work"))
    };
    assert!(welcomes(&app));
    app.save_health = Some(SaveHealthState::writer_unavailable(None));
    assert!(!welcomes(&app));
    let (buttons, texts) = page(&app);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("saved layout couldn’t be opened")),
        "{texts:?}"
    );
    assert!(
        buttons.iter().any(|name| name == "Reopen window"),
        "{buttons:?}"
    );
    assert!(buttons.iter().any(|name| name == "Open folder"));
}

/// An agent whose home was never created is signed out to a new chat as it
/// is to this page, so the chat goes to one that is ready.
#[test]
fn an_agent_never_set_up_is_not_offered_a_new_chat() {
    use crate::new_agents::Standing;

    let mut app = app_with(&[
        (Provider::Codex, UsageStatus::Ok),
        (Provider::Claude, UsageStatus::Ok),
    ]);
    assert_eq!(app.account_ui.standing(Provider::Claude), Standing::Proven);
    app.account_ui.never_set_up_for_test(Provider::Claude);
    assert!(!app.account_ui.readiness(Provider::Claude).is_ready());
    assert!(matches!(
        app.account_ui.standing(Provider::Claude),
        Standing::Unavailable(_)
    ));
}

/// Asking about an agent again leaves the keyboard on its button through the
/// check and what it finds, and says that. Once the agent is ready it has no
/// button, and the page's first one has the keyboard.
#[test]
fn checking_an_agent_again_says_what_came_of_it_and_keeps_the_keyboard() {
    let mut app = app_with(&[]);
    app.account_ui.set_cli_for_test(Provider::Codex, true);
    let name = install::name(Provider::Codex);
    // A screen reader hears what changes in a place that was there before.
    assert_eq!(said(&app), [None], "nobody asked");

    app.start_ui.checked_again = Some(CheckedAgain::new(Provider::Codex, Readiness::Checking));
    assert_eq!(said(&app), [Some(format!("{name}: Checking…"))]);
    let button = widget::Id::from(format!("start.agent.{}", Provider::Codex.executable()));
    let mut window = crate::app::tests::Keyboard::new(&mut app);
    window.focus(&button);

    answer_with(window.app, Provider::Codex, UsageStatus::NeedsLogin);
    assert_eq!(window.focused(), Some(button));
    assert_eq!(said(window.app), [Some(format!("{name}: Not signed in"))]);

    answer_with(window.app, Provider::Codex, UsageStatus::Ok);
    assert_eq!(window.focused(), Some(widget::Id::new(OPEN_FOLDER_ID)));
    assert_eq!(said(window.app), [Some(format!("{name}: Ready"))]);
}

/// The list of agents goes with the first that is ready, and the page still
/// says which that is. Once the page has gone there is nothing left to say.
#[test]
fn an_agent_that_is_ready_is_still_said_without_the_list() {
    let mut app = app_with(&[(Provider::Codex, UsageStatus::NeedsLogin)]);
    app.settings.default_worktree_pane = crate::settings::DefaultPane::Terminal;
    app.active_workspace = Some("/fixture".into());
    drop(app.sync_start_page());
    assert!(app.start_page_lists_agents());
    app.start_ui.checked_again = Some(CheckedAgain::new(Provider::Codex, Readiness::Checking));
    answer_with(&mut app, Provider::Codex, UsageStatus::Ok);
    drop(app.sync_start_page());
    assert_eq!(app.start_page(), Some(Page::Scoped));
    assert!(!app.start_page_lists_agents());
    let ready = format!("{}: Ready", install::name(Provider::Codex));
    assert_eq!(said(&app), [Some(ready)]);

    let _ = press_install(&mut app, Provider::Claude);
    assert_eq!(app.start_page(), None);
    assert!(app.start_ui.checked_again.is_none());
}

/// Two presses of Check again may come either side of the answer. The second
/// is no wish to sign in or to install, which the button is for by then.
#[test]
fn a_second_press_of_check_again_starts_nothing() {
    let mut app = app_with(&[(Provider::Codex, UsageStatus::NeedsLogin)]);
    app.start_ui.checked_again = Some(CheckedAgain::new(Provider::Codex, Readiness::Checking));
    // The check ran for longer than a button rests.
    app.start_ui.checked_again.as_mut().unwrap().rests_until = Instant::now();
    drop(app.sync_start_page());
    let account = app.account_ui.sign_in_account(Provider::Codex).unwrap();
    let sign_in = || Action::SignIn {
        provider: Provider::Codex,
        account: account.clone(),
    };
    drop(app.update_start(sign_in()));
    assert!(app.start_ui.signing_in.is_none(), "too soon");
    app.start_ui.checked_again.as_mut().unwrap().rests_until = Instant::now();
    drop(app.update_start(sign_in()));
    assert!(app.start_ui.signing_in.is_some());

    let mut app = app_with(&[]);
    app.start_ui.checked_again = Some(CheckedAgain::new(Provider::Claude, Readiness::Checking));
    let install = Action::Install(Provider::Claude);
    drop(app.update_start(install.clone()));
    drop(app.sync_installs());
    assert!(!app.account_ui.installing(Provider::Claude), "too soon");
    app.start_ui.checked_again.as_mut().unwrap().rests_until = Instant::now();
    drop(app.update_start(install));
    drop(app.sync_installs());
    assert!(app.account_ui.installing(Provider::Claude));
}

/// Pressing Escape or Cancel closes the inline clone form on the start page
/// and returns keyboard focus to the "Clone a repository" button.
#[test]
fn clone_form_closes_on_escape_and_returns_focus_to_opener() {
    let mut app = app_with(&[(Provider::Claude, UsageStatus::Ok)]);
    app.sidebar_model = sidebar::test_support::panel_model();
    app.active_workspace = None;
    let _ = app.sync_start_page();
    assert_eq!(app.start_page(), Some(Page::Choose));

    let opener = widget::Id::new("start.clone-open");
    let address = widget::Id::new("start.clone-address");

    let opened = app.update_start(Action::Clone(clone::Action::Open));
    assert!(app.start_ui.clone.is_some());
    assert_eq!(
        crate::app::tests::task_focuses(opened, &address),
        (true, false)
    );

    let cancelled = app.update_start(Action::Clone(clone::Action::Cancel));
    assert!(app.start_ui.clone.is_none());
    assert_eq!(
        crate::app::tests::task_focuses(cancelled, &opener),
        (true, false)
    );

    drop(app.update_start(Action::Clone(clone::Action::Open)));
    assert!(app.start_ui.clone.is_some());
    let escape = iced::keyboard::Event::KeyPressed {
        key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape),
        modified_key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape),
        physical_key: iced::keyboard::key::Physical::Code(iced::keyboard::key::Code::Escape),
        location: iced::keyboard::Location::Standard,
        modifiers: iced::keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    };
    let (dismissed, _) = app.answer_key(escape, false, false);
    assert!(app.start_ui.clone.is_none());
    assert_eq!(
        crate::app::tests::task_focuses(dismissed, &opener),
        (true, false)
    );
}

#[test]
fn every_agent_off_routes_open_settings_directly_to_accounts() {
    let mut app = app_with(&[]);
    for provider in Account::REPORTED {
        app.account_ui.set_uses_for_test(provider, false);
    }
    app.settings_ui.category = SettingsCategory::Appearance;

    let (buttons, texts) = page(&app);
    assert!(
        texts.contains(&"Every agent is turned off.".to_owned()),
        "{texts:?}"
    );
    assert!(buttons.contains(&"Open Settings".to_owned()), "{buttons:?}");

    let view = app.start_page_view(Page::First);
    let message =
        dialog_ui::tests::enter_control(view, widget::Id::new("start.open-accounts-settings"));
    assert!(
        matches!(
            message,
            Message::Palette(palette_ui::Action::OpenSettingsPage(
                SettingsCategory::Accounts
            ))
        ),
        "Open Settings must route to Accounts, got {message:?}"
    );
    drop(app.update(message));
    assert_eq!(app.settings_ui.category, SettingsCategory::Accounts);
}

#[test]
fn unreadable_saved_layout_offers_reopen_window_button() {
    let mut app = app_with(&[(Provider::Claude, UsageStatus::Ok)]);
    app.session = None;
    app.save_health = Some(SaveHealthState::writer_unavailable(None));
    assert_eq!(app.start_page(), Some(Page::First));

    let (buttons, texts) = page(&app);
    assert!(
        buttons.contains(&"Reopen window".to_owned()),
        "unreadable layout must offer Reopen window button: {buttons:?}"
    );
    assert!(
        !texts.iter().any(|text| text.contains("Restart cagents")),
        "unreadable layout must not tell the user to manually restart: {texts:?}"
    );

    let view = app.start_page_view(Page::First);
    let message = dialog_ui::tests::enter_control(view, widget::Id::new("start.reopen-window"));
    assert!(matches!(message, Message::ReopenWindow), "{message:?}");
    drop(app.update(message));
    assert!(app.window_exit.reopen_dispatched);
}

#[test]
fn project_chooser_offers_show_sidebar_when_more_projects_exist_and_sidebar_collapsed() {
    let mut app = app_with(&[(Provider::Claude, UsageStatus::Ok)]);
    let template = sidebar::test_support::panel_model().projects[0].clone();
    app.sidebar_model.projects = (0..=PROJECTS)
        .map(|index| {
            let mut project = template.clone();
            project.id = ProjectId::new();
            project.name = format!("project-{index}");
            project.repository = PathBuf::from(format!("/fixture/project-{index}"));
            project
        })
        .collect();
    app.active_workspace = None;
    app.set_projects_collapsed(true);
    assert_eq!(app.start_page(), Some(Page::Choose));

    let (buttons, texts) = page(&app);
    assert!(
        buttons.contains(&"Show sidebar".to_owned()),
        "collapsed sidebar with >{PROJECTS} projects must offer Show sidebar: {buttons:?}"
    );
    assert!(
        !texts
            .iter()
            .any(|text| text.contains("Pick one from the sidebar")),
        "must not tell the user to pick from a hidden sidebar: {texts:?}"
    );

    let view = app.start_page_view(Page::Choose);
    let message = dialog_ui::tests::enter_control(view, widget::Id::new("start.show-sidebar"));
    assert!(matches!(message, Message::Start(Action::ShowSidebar)));
    drop(app.update(message));
    assert!(!app.chrome_ui.projects_collapsed);

    // Once expanded, the Show sidebar button disappears.
    let (buttons, _) = page(&app);
    assert!(
        !buttons.contains(&"Show sidebar".to_owned()),
        "expanded sidebar must not repeat Show sidebar: {buttons:?}"
    );
}

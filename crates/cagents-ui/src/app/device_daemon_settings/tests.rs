use super::*;
use crate::app::tests::{context_inspector_test_app, settle_settings_task};

/// A window that works with the device `amd` and shows Settings, Projects.
/// This computer has settings of its own for the same things.
fn device_window() -> (Cagents, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    app.settings.managed_worktree_directory = "../here".into();
    app.settings.work_stale_after_days = 3;
    app.settings.resume_sessions_after_reboot = true;
    let path = directory.path().join("settings.toml");
    crate::settings::save(&path, &app.settings).unwrap();
    app.settings_path = Some(path);
    app.settings_write_blocked = false;
    app.settings_ui.device_trust = Some(device_project_trust::State::new("amd".into()));
    app.settings_ui.device_daemon_settings = Some(State::new("amd".into()));
    app.workspace.resize_viewport(1200.0);
    app.settings_ui.category = SettingsCategory::Projects;
    drop(app.update(Message::Sidebar(SidebarAction::OpenSettings)));
    assert!(app.settings_visible());
    (app, directory)
}

fn there() -> Settings {
    Settings {
        notify_merged_worktrees: false,
        managed_worktree_directory: "../there".into(),
        work_stale_after_days: 30,
        credit_cagents_in_commits: false,
        send_problems_back: true,
        resume_sessions_after_reboot: false,
        outdated_git: None,
    }
}

fn state(app: &Cagents) -> &State {
    app.settings_ui.device_daemon_settings.as_ref().unwrap()
}

fn asked(app: &Cagents) -> Option<&Request> {
    state(app)
        .asking
        .pending
        .as_ref()
        .map(|(request, _)| request)
}

fn answer(app: &mut Cagents, result: Result<Reply, Unanswered>) {
    let number = state(app).asking.number;
    drop(app.update(Message::DeviceDaemonSettings(Action::Answered {
        number,
        result,
    })));
}

fn answered(app: &mut Cagents, settings: &Settings) {
    answer(app, Ok(Reply::Settings(settings.clone())));
}

fn change(app: &mut Cagents, field: SettingsField, value: &str) {
    drop(app.update(Message::SettingsChanged {
        field,
        value: value.into(),
    }));
}

/// Types `value` and waits until it's taken.
fn enter(app: &mut Cagents, field: SettingsField, value: &str) {
    typed(app, field, value);
    drop(app.update(Message::SettingsAutosave {
        field,
        generation: app.settings_ui.generation,
    }));
}

fn typed(app: &mut Cagents, field: SettingsField, value: &str) {
    drop(app.update(Message::SettingsDraftChanged {
        field,
        value: value.into(),
    }));
}

/// Whether the page has this text for the folder and for when work is stale.
fn shows(app: &Cagents, directory: &str, days: &str) -> bool {
    let DaemonSettings::Device {
        device: "amd",
        status: DeviceDaemonSettings::Known { draft, .. },
    } = app.daemon_settings()
    else {
        return false;
    };
    let mut expected = draft.clone();
    expected.set(SettingsField::ManagedWorktreeDirectory, directory.into());
    expected.set(SettingsField::WorkStaleAfterDays, days.into());
    *draft == expected
}

fn error(app: &Cagents) -> Option<(SettingsField, String)> {
    match app.daemon_settings() {
        DaemonSettings::Device {
            status: DeviceDaemonSettings::Known { error, .. },
            ..
        } => error.map(|(field, error)| (field, error.to_owned())),
        _ => panic!("the settings aren't known"),
    }
}

#[test]
fn a_change_goes_to_the_device_and_nothing_on_this_computer() {
    let (mut app, _directory) = device_window();
    let path = app.settings_path.clone().unwrap();
    let file = std::fs::read(&path).unwrap();
    let settings = app.settings.clone();
    assert_eq!(asked(&app), Some(&Request::Read));
    assert!(matches!(
        app.daemon_settings(),
        DaemonSettings::Device {
            status: DeviceDaemonSettings::Reading,
            ..
        }
    ));
    let mut there = there();
    answered(&mut app, &there);
    assert!(shows(&app, "../there", "30"));
    assert_eq!(asked(&app), None);

    for (field, value, expected) in [
        (
            SettingsField::NotifyMergedWorktrees,
            "true",
            Change::NotifyMergedWorktrees(true),
        ),
        (
            SettingsField::CreditCagentsInCommits,
            "true",
            Change::CreditCagentsInCommits(true),
        ),
        (
            SettingsField::SendProblemsBack,
            "false",
            Change::SendProblemsBack(false),
        ),
        (
            SettingsField::ResumeSessionsAfterReboot,
            "true",
            Change::ResumeSessionsAfterReboot(true),
        ),
    ] {
        change(&mut app, field, value);
        assert_eq!(asked(&app), Some(&Request::Change(expected)));
        answered(&mut app, &there);
    }
    enter(&mut app, SettingsField::ManagedWorktreeDirectory, "../wt");
    assert_eq!(
        asked(&app),
        Some(&Request::Change(Change::ManagedWorktreeDirectory(
            "../wt".into()
        )))
    );
    there.managed_worktree_directory = "../wt".into();
    answered(&mut app, &there);
    enter(&mut app, SettingsField::WorkStaleAfterDays, "9");
    assert_eq!(
        asked(&app),
        Some(&Request::Change(Change::WorkStaleAfterDays(9)))
    );
    there.work_stale_after_days = 9;
    answered(&mut app, &there);
    assert!(shows(&app, "../wt", "9"));

    // A change cut short by leaving isn't this computer's either.
    typed(&mut app, SettingsField::ManagedWorktreeDirectory, "../w");
    app.fold_settings_drafts();
    assert_eq!(app.settings, settings);
    assert_eq!(std::fs::read(&path).unwrap(), file);
}

#[test]
fn text_typed_while_the_device_answers_stays_and_follows() {
    let (mut app, _directory) = device_window();
    let mut there = there();
    answered(&mut app, &there);
    let field = SettingsField::ManagedWorktreeDirectory;
    enter(&mut app, field, "../a");
    enter(&mut app, field, "../ab");
    typed(&mut app, field, "../abc");
    there.managed_worktree_directory = "../a".into();
    answered(&mut app, &there);
    assert_eq!(
        asked(&app),
        Some(&Request::Change(Change::ManagedWorktreeDirectory(
            "../ab".into()
        )))
    );
    assert!(shows(&app, "../abc", "30"));
    there.managed_worktree_directory = "../ab".into();
    answered(&mut app, &there);
    assert!(shows(&app, "../abc", "30"));
    drop(app.update(Message::SettingsAutosave {
        field,
        generation: app.settings_ui.generation,
    }));
    there.managed_worktree_directory = "../abc".into();
    answered(&mut app, &there);
    assert_eq!(asked(&app), None);

    // Typed back to what the device still says it has, it is asked for too.
    enter(&mut app, field, "../b");
    enter(&mut app, field, "../abc");
    there.managed_worktree_directory = "../b".into();
    answered(&mut app, &there);
    assert_eq!(
        asked(&app),
        Some(&Request::Change(Change::ManagedWorktreeDirectory(
            "../abc".into()
        )))
    );
}

#[test]
fn a_change_that_was_not_made_is_said_on_its_row() {
    let (mut app, _directory) = device_window();
    answered(&mut app, &there());
    enter(&mut app, SettingsField::WorkStaleAfterDays, "0");
    assert_eq!(asked(&app), None, "the device isn't asked for it");
    assert!(
        app.settings_ui
            .invalid
            .contains_key(&SettingsField::WorkStaleAfterDays)
    );
    assert!(shows(&app, "../there", "0"));
    enter(&mut app, SettingsField::WorkStaleAfterDays, "30");
    assert!(app.settings_ui.invalid.is_empty());

    change(&mut app, SettingsField::SendProblemsBack, "false");
    answer(&mut app, Err(Unanswered::Refused("amd is full.".into())));
    assert_eq!(
        error(&app),
        Some((SettingsField::SendProblemsBack, "amd is full.".into()))
    );
    assert!(app.settings_ui.feedback.is_none());

    change(&mut app, SettingsField::CreditCagentsInCommits, "true");
    assert_eq!(error(&app), None);
    answer(&mut app, Err(Unanswered::Unreached("slow".into())));
    assert_eq!(asked(&app), Some(&Request::Read));
    answered(&mut app, &there());
    assert_eq!(
        error(&app).map(|(field, _)| field),
        Some(SettingsField::CreditCagentsInCommits)
    );
}

/// What is typed is taken a moment later, by when the person may be on another
/// page, or the device gone.
#[test]
fn text_typed_before_leaving_is_saved_or_said_not_to_be() {
    let (mut app, _directory) = device_window();
    answered(&mut app, &there());
    let field = SettingsField::ManagedWorktreeDirectory;
    let autosave = |app: &mut Cagents| {
        drop(app.update(Message::SettingsAutosave {
            field,
            generation: app.settings_ui.generation,
        }));
    };
    typed(&mut app, field, "../wt");
    drop(app.update(Message::SelectSettingsCategory(
        SettingsCategory::Appearance,
    )));
    autosave(&mut app);
    assert_eq!(
        asked(&app),
        Some(&Request::Change(Change::ManagedWorktreeDirectory(
            "../wt".into()
        )))
    );
    let mut now = there();
    now.managed_worktree_directory = "../wt".into();
    answered(&mut app, &now);
    drop(app.update(Message::SelectSettingsCategory(SettingsCategory::Projects)));
    assert_eq!(asked(&app), Some(&Request::Read));
    answered(&mut app, &now);

    typed(&mut app, field, "../lost");
    let state = app.settings_ui.device_daemon_settings.as_mut().unwrap();
    state.asking.reconnected();
    autosave(&mut app);
    assert_eq!(asked(&app), Some(&Request::Read));
    assert!(matches!(
        app.settings_ui.feedback,
        Some(SettingsFeedback::Invalid)
    ));
    answered(&mut app, &now);
    assert!(shows(&app, "../lost", "30"), "the text stays");
    assert!(app.settings_ui.invalid[&field].contains("wasn’t saved on amd"));
}

/// A change that the device has no usable file for wasn't made, and one that
/// follows an unconfirmed change is still asked for.
#[test]
fn only_what_the_device_made_is_called_saved() {
    let (mut app, _directory) = device_window();
    answered(&mut app, &there());
    change(&mut app, SettingsField::SendProblemsBack, "false");
    enter(&mut app, SettingsField::WorkStaleAfterDays, "9");
    answer(&mut app, Err(Unanswered::Unreached("slow".into())));
    assert_eq!(asked(&app), Some(&Request::Read));
    answered(&mut app, &there());
    assert_eq!(
        asked(&app),
        Some(&Request::Change(Change::WorkStaleAfterDays(9)))
    );
    answer(&mut app, Ok(Reply::Unusable));
    assert!(app.settings_ui.feedback.is_none());
}

/// What is entered while the device is read again after an unconfirmed change
/// is not "saved" before it was asked for, and isn't dropped on leaving.
#[test]
fn text_entered_while_the_device_is_read_again_is_still_asked_for() {
    let (mut app, _directory) = device_window();
    answered(&mut app, &there());
    let field = SettingsField::WorkStaleAfterDays;
    enter(&mut app, field, "8");
    answer(&mut app, Err(Unanswered::Unreached("slow".into())));
    enter(&mut app, field, "9");
    assert_eq!(asked(&app), Some(&Request::Read));
    assert!(matches!(
        app.settings_ui.feedback,
        Some(SettingsFeedback::Pending)
    ));
    drop(app.update(Message::SelectSettingsCategory(
        SettingsCategory::Appearance,
    )));
    answered(&mut app, &there());
    assert_eq!(
        asked(&app),
        Some(&Request::Change(Change::WorkStaleAfterDays(9)))
    );
    assert!(
        state(&app).asking.failed.is_none(),
        "what became of the earlier value is of no interest"
    );

    // Where it can't be asked, the text stays and its row says so.
    enter(&mut app, field, "10");
    answer(&mut app, Err(Unanswered::Unreached("slow".into())));
    answer(&mut app, Err(Unanswered::Unreached("gone".into())));
    assert!(app.settings_ui.invalid[&field].contains("wasn’t saved on amd"));
    drop(app.update(Message::SelectSettingsCategory(SettingsCategory::Projects)));
    answered(&mut app, &there());
    assert!(shows(&app, "../there", "10"));
    assert_eq!(error(&app), None);
}

#[test]
fn a_device_too_old_to_be_asked_changes_nothing_here() {
    let (mut app, _directory) = device_window();
    let settings = app.settings.clone();
    answer(&mut app, Err(Unanswered::Outdated("old".into())));
    assert!(matches!(
        app.daemon_settings(),
        DaemonSettings::Device {
            status: DeviceDaemonSettings::Outdated,
            ..
        }
    ));
    change(&mut app, SettingsField::SendProblemsBack, "false");
    enter(&mut app, SettingsField::ManagedWorktreeDirectory, "../wt");
    assert_eq!(asked(&app), None);
    assert_eq!(app.settings, settings);
}

#[test]
fn a_reset_leaves_what_either_daemon_goes_by() {
    let (mut app, _directory) = device_window();
    answered(&mut app, &there());
    let path = app.settings_path.clone().unwrap();
    app.settings.terminal_font_size = 20.0;
    app.save_settings_now().unwrap();
    let task = app.reset_settings();
    settle_settings_task(&mut app, task);
    let saved = crate::settings::load(&path).unwrap();
    for settings in [&app.settings, &saved] {
        assert_eq!(
            settings.terminal_font_size,
            AppSettings::default().terminal_font_size
        );
        assert_eq!(settings.managed_worktree_directory, "../here");
        assert_eq!(settings.work_stale_after_days, 3);
        assert!(settings.resume_sessions_after_reboot);
    }
    assert_eq!(asked(&app), None, "the device is asked nothing");
    assert!(shows(&app, "../there", "30"));
}

#[test]
fn a_devices_window_tells_of_the_devices_git() {
    let (mut app, _directory) = device_window();
    drop(app.update(Message::SettingsGitAsked(Some("2.40".into()))));
    assert_eq!(app.outdated_git(), None);
    let mut there = there();
    there.outdated_git = Some("2.43".into());
    answered(&mut app, &there);
    assert_eq!(app.outdated_git(), Some("2.43"));
    app.settings_ui.device_daemon_settings = None;
    assert_eq!(app.outdated_git(), Some("2.40"));
}

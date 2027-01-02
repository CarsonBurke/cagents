use super::*;
use crate::app::tests::{context_inspector_test_app, settle_settings_task};
use cagents::device_service::project_trust::InForce;

const SAME: &str = "/work/example";

/// A window that works with the device `amd` and shows Settings, Projects.
/// This computer trusts projects, and has its own answer for a project at a
/// path the device has one at too.
fn device_window() -> (Cagents, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(false);
    app.settings.trust_projects_in_chats = true;
    app.settings.project_trust.insert(SAME.into(), true);
    let path = directory.path().join("settings.toml");
    crate::settings::save(&path, &app.settings).unwrap();
    app.settings_path = Some(path);
    app.settings_write_blocked = false;
    app.settings_ui.device_trust = Some(State::new("amd".into()));
    app.workspace.resize_viewport(1200.0);
    app.settings_ui.category = SettingsCategory::Projects;
    drop(app.update(Message::Sidebar(SidebarAction::OpenSettings)));
    assert!(app.settings_visible());
    (app, directory)
}

fn state(app: &Cagents) -> &State {
    app.settings_ui.device_trust.as_ref().unwrap()
}

fn asked(app: &Cagents) -> Option<&Request> {
    state(app).pending.as_ref().map(|(request, _)| request)
}

fn answer(app: &mut Cagents, result: Result<Reply, Unanswered>) {
    let number = state(app).number;
    answer_to(app, number, result);
}

fn answer_to(app: &mut Cagents, number: u64, result: Result<Reply, Unanswered>) {
    drop(app.update(Message::DeviceProjectTrust(Action::Answered {
        number,
        result,
    })));
}

fn answers(automatic: bool, trusted: bool) -> Result<Reply, Unanswered> {
    Ok(Reply::Answers(Answers {
        automatic,
        projects: [(
            SAME.to_owned(),
            InForce {
                trusted: Some(trusted),
                off_with: None,
            },
        )]
        .into(),
    }))
}

/// The master switch, whether each listed project is trusted, and whether the
/// switches wait. `None` where the pane shows none.
fn switches(app: &Cagents) -> Option<(bool, Vec<(String, Option<bool>)>, bool)> {
    match app.project_trust() {
        Trust::Device {
            device: "amd",
            answers:
                DeviceAnswers::Known {
                    automatic,
                    projects,
                    saving,
                    ..
                },
        } => Some((
            automatic,
            projects
                .into_iter()
                .map(|answer| (answer.project, answer.trusted))
                .collect(),
            saving,
        )),
        Trust::Device { device: "amd", .. } => None,
        Trust::Device { .. } | Trust::Here(_) => panic!("not the answers of the device"),
    }
}

fn shown(
    automatic: bool,
    trusted: bool,
    saving: bool,
) -> Option<(bool, Vec<(String, Option<bool>)>, bool)> {
    Some((automatic, vec![(SAME.into(), Some(trusted))], saving))
}

/// What is said beside the projects of the last change to one.
fn error(app: &Cagents) -> Option<String> {
    match app.project_trust() {
        Trust::Device {
            answers:
                DeviceAnswers::Known {
                    automatic_error: None,
                    projects_error,
                    ..
                },
            ..
        } => projects_error.map(str::to_owned),
        _ => panic!("the answers aren't known"),
    }
}

fn select(app: &mut Cagents, category: SettingsCategory) {
    drop(app.update(Message::SelectSettingsCategory(category)));
}

fn turn_project(app: &mut Cagents, trusted: bool) {
    drop(app.update(Message::TrustProject {
        project: SAME.into(),
        trusted,
    }));
}

fn out_of_reach(app: &mut Cagents, out: bool) {
    app.daemon_health_ui.health = if out {
        crate::daemon_health::State::Unreachable {
            since: std::time::SystemTime::UNIX_EPOCH,
        }
    } else {
        crate::daemon_health::State::Responsive
    };
    drop(app.sync_device_project_trust());
}

#[test]
fn the_devices_answers_are_shown_even_at_a_path_this_computer_has_too() {
    let (mut app, _directory) = device_window();
    assert_eq!(asked(&app), Some(&Request::Read));
    assert!(
        switches(&app).is_none(),
        "nothing is guessed before it says"
    );
    answer(&mut app, answers(false, false));
    assert_eq!(switches(&app), shown(false, false, false));
    assert!(asked(&app).is_none(), "it isn't asked over and over");

    assert_eq!(
        app.refresh_project_trust_answers().units(),
        0,
        "this computer's list isn't worked out"
    );

    // Without a device, the window shows this computer's.
    app.settings_ui.device_trust = None;
    assert!(app.refresh_project_trust_answers().units() > 0);
    assert!(matches!(app.project_trust(), Trust::Here(_)));
}

#[test]
fn a_project_shows_what_the_device_says_its_chats_go_by() {
    let (mut app, _directory) = device_window();
    for (repository, name) in [(SAME, "example"), ("/work/new", "new")] {
        app.workspace_model
            .projects
            .push(crate::workspace_model::ModelProject {
                repository: repository.into(),
                name: name.into(),
                kind: crate::model::ProjectKind::Folder,
                ordinal: 0,
            });
    }
    // Off though trusting is automatic, and nothing is said of the other.
    answer(&mut app, answers(true, false));
    assert_eq!(switches(&app), shown(true, false, false));
}

#[test]
fn a_project_off_with_a_folder_on_the_device_says_so_and_can_be_turned_on() {
    let (mut app, _directory) = device_window();
    let reply = |trusted, off_with: Option<&str>| {
        let answer = InForce {
            trusted,
            off_with: off_with.map(str::to_owned),
        };
        Ok(Reply::Answers(Answers {
            automatic: true,
            projects: [(SAME.to_owned(), answer)].into(),
        }))
    };
    let row = |app: &Cagents| match app.project_trust() {
        Trust::Device {
            answers: DeviceAnswers::Known { mut projects, .. },
            ..
        } => {
            let answer = projects.pop().unwrap();
            (answer.trusted, answer.off_with)
        }
        _ => panic!("the answers aren't known"),
    };
    // This computer trusts the project at this path.
    answer(&mut app, reply(Some(false), Some("/work")));
    assert_eq!(row(&app), (Some(false), Some("/work".to_owned())));

    turn_project(&mut app, true);
    let request = Request::SetProject {
        project: SAME.into(),
        trusted: true,
    };
    assert_eq!(asked(&app), Some(&request));
    answer(&mut app, reply(Some(true), None));
    assert_eq!(row(&app), (Some(true), None));
}

#[test]
fn a_project_without_an_answer_on_the_device_is_neither_on_nor_off() {
    let (mut app, _directory) = device_window();
    // This computer trusts the project at this path.
    let unanswered = InForce {
        trusted: None,
        off_with: None,
    };
    let reply = Reply::Answers(Answers {
        automatic: false,
        projects: [(SAME.to_owned(), unanswered)].into(),
    });
    answer(&mut app, Ok(reply));
    let unanswered = |saving| Some((false, vec![(SAME.to_owned(), None)], saving));
    assert_eq!(switches(&app), unanswered(false));
    turn_project(&mut app, false);
    assert_eq!(switches(&app), unanswered(true), "until the device says so");
    answer(&mut app, answers(false, false));
    assert_eq!(switches(&app), shown(false, false, false));
}

#[test]
fn a_switch_changes_the_device_and_nothing_on_this_computer() {
    let (mut app, _directory) = device_window();
    let path = app.settings_path.clone().unwrap();
    let file = std::fs::read(&path).unwrap();
    let settings = app.settings.clone();
    let saves = app.settings_persistence.save_generation;
    answer(&mut app, answers(false, false));

    turn_project(&mut app, true);
    let request = Request::SetProject {
        project: SAME.into(),
        trusted: true,
    };
    assert_eq!(asked(&app), Some(&request));
    assert_eq!(
        switches(&app),
        shown(false, false, true),
        "a switch turns over once the device says so"
    );
    turn_project(&mut app, false);
    assert_eq!(asked(&app), Some(&request), "one change at a time");
    answer(&mut app, answers(false, true));
    assert_eq!(switches(&app), shown(false, true, false));

    drop(app.update(Message::SettingsChanged {
        field: SettingsField::TrustProjectsInChats,
        value: "true".into(),
    }));
    assert_eq!(asked(&app), Some(&Request::SetAutomatic(true)));
    assert_eq!(switches(&app), shown(false, true, true));
    answer(&mut app, answers(true, true));
    assert_eq!(switches(&app), shown(true, true, false));

    assert_eq!(app.settings, settings);
    assert_eq!(app.settings_persistence.save_generation, saves);
    assert_eq!(std::fs::read(&path).unwrap(), file);
}

#[test]
fn a_refused_change_keeps_the_answer_and_says_it_was_not_saved() {
    let (mut app, _directory) = device_window();
    answer(&mut app, answers(true, true));
    turn_project(&mut app, false);
    answer(&mut app, Err(Unanswered::Refused("no space".into())));
    assert_eq!(switches(&app), shown(true, true, false));
    assert_eq!(error(&app).as_deref(), Some("Couldn’t save this on amd."));
    turn_project(&mut app, false);
    assert_eq!(error(&app), None);
}

#[test]
fn a_device_that_does_not_answer_gets_no_switches() {
    for (result, expected) in [
        (
            Err(Unanswered::Unreached("gone".into())),
            "Unreached { again: true }",
        ),
        (Err(Unanswered::Outdated("older".into())), "Outdated"),
        (Err(Unanswered::Refused("no".into())), "Refused"),
        (Ok(Reply::Unusable), "Unusable"),
    ] {
        let (mut app, _directory) = device_window();
        answer(&mut app, result);
        assert!(switches(&app).is_none(), "{expected}");
        let Trust::Device { answers, .. } = app.project_trust() else {
            panic!("this computer's answers");
        };
        let said = match answers {
            DeviceAnswers::Unreached { again: true } => "Unreached { again: true }",
            DeviceAnswers::Outdated("older") => "Outdated",
            DeviceAnswers::Refused("no") => "Refused",
            DeviceAnswers::Unusable => "Unusable",
            _ => "something else",
        };
        assert_eq!(said, expected);
        assert_eq!(app.refresh_project_trust_answers().units(), 0);
        // Switches that aren't shown change nothing anywhere.
        let settings = app.settings.clone();
        turn_project(&mut app, false);
        assert!(asked(&app).is_none());
        assert_eq!(app.settings, settings);

        drop(app.update(Message::DeviceProjectTrust(Action::Retry)));
        let again = matches!(expected, "Unreached { again: true }" | "Unusable");
        assert_eq!(asked(&app).is_some(), again, "{expected}");
    }
}

#[test]
fn losing_the_device_drops_its_answers_until_it_is_back() {
    let (mut app, _directory) = device_window();
    answer(&mut app, answers(true, true));
    turn_project(&mut app, false);
    let change = state(&app).number;
    out_of_reach(&mut app, true);
    assert!(switches(&app).is_none());
    assert!(asked(&app).is_none(), "a change isn't sent again");
    answer_to(&mut app, change, answers(true, false));
    assert!(switches(&app).is_none(), "a late answer is not taken");

    out_of_reach(&mut app, false);
    assert_eq!(asked(&app), Some(&Request::Read));
    answer_to(&mut app, change, answers(true, true));
    assert!(switches(&app).is_none(), "nor for the read after it");
    answer(&mut app, answers(true, false));
    assert_eq!(switches(&app), shown(true, false, false));
}

#[test]
fn answers_are_read_when_someone_looks_at_them() {
    let (mut app, _directory) = device_window();
    answer(&mut app, answers(true, true));
    let read = state(&app).number;
    drop(app.update(Message::SelectSettingsCategory(
        SettingsCategory::Appearance,
    )));
    assert!(asked(&app).is_none());
    drop(app.update(Message::SelectSettingsCategory(SettingsCategory::Projects)));
    assert_eq!(asked(&app), Some(&Request::Read));
    assert_eq!(state(&app).number, read + 1);

    // Leaving the page doesn't take a change back.
    answer(&mut app, answers(true, true));
    turn_project(&mut app, false);
    drop(app.update(Message::SelectSettingsCategory(
        SettingsCategory::Appearance,
    )));
    assert!(matches!(asked(&app), Some(Request::SetProject { .. })));
    answer(&mut app, answers(true, false));
    assert!(switches(&app).is_none());
    assert!(asked(&app).is_none());

    // The daemon the window connects to anew may be another version.
    drop(app.update(Message::SelectSettingsCategory(SettingsCategory::Projects)));
    answer(&mut app, Err(Unanswered::Outdated("older".into())));
    app.settings_ui.device_trust.as_mut().unwrap().reconnected();
    drop(app.sync_device_project_trust());
    assert_eq!(asked(&app), Some(&Request::Read));
}

/// Sends the picker of trusted projects `event`, as the pane draws it.
fn on_picker(app: &mut Cagents, event: iced::Event) {
    use crate::ui_controls::{Chosen, MultiOption, multi_select};
    use iced::{
        advanced::{clipboard, mouse},
        runtime::{UserInterface, user_interface::Cache},
    };
    let (_, projects, saving) = switches(app).unwrap();
    let options = projects
        .iter()
        .map(|(project, _)| MultiOption::new(project.clone(), "example"))
        .collect();
    let chosen = Chosen::These(
        projects
            .into_iter()
            .filter_map(|(project, trusted)| (trusted == Some(true)).then_some(project))
            .collect(),
    );
    let mut renderer = crate::app::tests::headless_renderer();
    let mut ui = UserInterface::build(
        multi_select(
            "settings.trusted_projects",
            "Trusted projects",
            options,
            &chosen,
        )
        .waiting(saving)
        .view(&app.settings_ui.trusted_projects),
        iced::Size::new(600.0, 600.0),
        Cache::new(),
        &mut renderer,
    );
    let mut actions = Vec::new();
    let _ = ui.update(
        &[
            iced::Event::Window(iced::window::Event::RedrawRequested(
                std::time::Instant::now(),
            )),
            event,
            iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ],
        mouse::Cursor::Available(iced::Point::new(10.0, 10.0)),
        &mut renderer,
        &mut clipboard::Null,
        &mut actions,
    );
    drop(ui);
    for action in actions {
        drop(app.update(Message::SettingsTrustedProjects(action)));
    }
}

fn press_picker(app: &mut Cagents) {
    on_picker(
        app,
        iced::Event::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left)),
    );
}

fn enter_in_picker(app: &mut Cagents) {
    let key = iced::keyboard::Key::Named(iced::keyboard::key::Named::Enter);
    on_picker(
        app,
        iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: iced::keyboard::key::Physical::Unidentified(
                iced::keyboard::key::NativeCode::Unidentified,
            ),
            location: iced::keyboard::Location::Standard,
            modifiers: iced::keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        }),
    );
}

#[test]
fn the_picker_stays_open_for_the_next_change_unless_one_fails() {
    let (mut app, _directory) = device_window();
    answer(&mut app, answers(true, true));
    press_picker(&mut app);
    let open = |app: &Cagents| app.settings_ui.trusted_projects.is_open();
    assert!(open(&app));

    for trusted in [false, true] {
        enter_in_picker(&mut app);
        let request = Request::SetProject {
            project: SAME.into(),
            trusted,
        };
        assert_eq!(asked(&app), Some(&request));
        assert!(open(&app), "while the device saves it");
        enter_in_picker(&mut app);
        assert_eq!(asked(&app), Some(&request), "one change at a time");
        answer(&mut app, answers(true, trusted));
        assert!(asked(&app).is_none());
        assert!(open(&app), "for another");
    }

    // What went wrong is said where the open list is.
    enter_in_picker(&mut app);
    answer(&mut app, Err(Unanswered::Refused("no space".into())));
    assert!(error(&app).is_some());
    assert!(!open(&app));

    // Nor does it come back open with the device.
    press_picker(&mut app);
    assert!(open(&app));
    out_of_reach(&mut app, true);
    out_of_reach(&mut app, false);
    answer(&mut app, answers(true, true));
    assert!(!open(&app));
}

const UNCONFIRMED: &str = "amd didn’t confirm this change. It may or may not have been saved.";

#[test]
fn a_change_without_an_answer_is_told_and_the_answers_are_read_once() {
    let (mut app, _directory) = device_window();
    answer(&mut app, answers(true, true));
    turn_project(&mut app, false);
    answer(&mut app, Err(Unanswered::Unreached("slow".into())));
    assert_eq!(asked(&app), Some(&Request::Read));
    assert_eq!(switches(&app), shown(true, true, true));
    assert_eq!(error(&app).as_deref(), Some(UNCONFIRMED));
    answer(&mut app, answers(true, false));
    assert_eq!(switches(&app), shown(true, false, false));
    assert_eq!(error(&app).as_deref(), Some(UNCONFIRMED));

    turn_project(&mut app, true);
    assert_eq!(error(&app), None);
    answer(&mut app, Err(Unanswered::Unreached("slow".into())));
    answer(&mut app, Err(Unanswered::Unreached("slow".into())));
    assert!(switches(&app).is_none());
    assert!(asked(&app).is_none(), "it isn't asked over and over");

    // So is one the connection was lost under.
    drop(app.update(Message::DeviceProjectTrust(Action::Retry)));
    answer(&mut app, answers(true, true));
    turn_project(&mut app, false);
    out_of_reach(&mut app, true);
    out_of_reach(&mut app, false);
    answer(&mut app, answers(true, true));
    assert_eq!(error(&app).as_deref(), Some(UNCONFIRMED));
}

#[test]
fn a_change_that_fails_after_leaving_the_page_is_told_on_return() {
    for (result, told) in [
        (
            Unanswered::Refused("no space".into()),
            "Couldn’t save this on amd.",
        ),
        (Unanswered::Unreached("slow".into()), UNCONFIRMED),
    ] {
        let (mut app, _directory) = device_window();
        answer(&mut app, answers(true, true));
        turn_project(&mut app, false);
        select(&mut app, SettingsCategory::Appearance);
        answer(&mut app, Err(result));
        assert!(asked(&app).is_none(), "nobody looks at the answers");

        select(&mut app, SettingsCategory::Projects);
        answer(&mut app, answers(true, true));
        assert_eq!(error(&app).as_deref(), Some(told));

        // Once is enough.
        select(&mut app, SettingsCategory::Appearance);
        select(&mut app, SettingsCategory::Projects);
        answer(&mut app, answers(true, true));
        assert_eq!(error(&app), None);
    }
}

#[test]
fn a_reset_changes_trust_on_neither_computer() {
    let (mut app, _directory) = device_window();
    answer(&mut app, answers(false, false));
    let path = app.settings_path.clone().unwrap();
    app.settings.terminal_font_size = 20.0;
    app.settings.trust_projects_in_chats = false;
    app.settings.project_trust.insert("/work/no".into(), false);
    app.save_settings_now().unwrap();
    // Another window's answer, which this one hasn't read yet.
    let mut file = crate::settings::load(&path).unwrap();
    file.project_trust.insert("/work/later".into(), false);
    crate::settings::save(&path, &file).unwrap();
    let here = app.settings.project_trust.clone();

    let task = app.reset_settings();
    settle_settings_task(&mut app, task);
    let default = AppSettings::default();
    assert_eq!(app.settings.terminal_font_size, default.terminal_font_size);
    assert!(!app.settings.trust_projects_in_chats);
    assert_eq!(app.settings.project_trust, here);
    let saved = crate::settings::load(&path).unwrap();
    assert_eq!(saved.terminal_font_size, default.terminal_font_size);
    assert!(!saved.trust_projects_in_chats);
    assert_eq!(saved.project_trust, file.project_trust);
    // Nor does the save after it put this window's older answers there.
    app.settings.ui_scale = 1.25;
    app.save_settings_now().unwrap();
    let saved = crate::settings::load(&path).unwrap();
    assert_eq!(saved.project_trust, file.project_trust);

    assert!(asked(&app).is_none(), "the device is asked nothing");
    assert_eq!(switches(&app), shown(false, false, false));

    // This computer's own window resets them, as it shows them.
    app.settings_ui.device_trust = None;
    let task = app.reset_settings();
    settle_settings_task(&mut app, task);
    assert_eq!(crate::settings::load(&path).unwrap(), default);
}

/// What the open dialog says.
fn dialog_texts(app: &Cagents) -> Vec<String> {
    use iced::advanced::{
        Layout, layout,
        widget::{Operation, Tree},
    };

    #[derive(Default)]
    struct Texts(Vec<String>);
    impl Operation for Texts {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text(&mut self, _: Option<&widget::Id>, _: iced::Rectangle, text: &str) {
            self.0.push(text.to_owned());
        }
    }
    let mut element = app.modal_view().unwrap();
    let renderer = crate::app::tests::headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(1200.0, 900.0)),
    );
    let mut texts = Texts::default();
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut texts);
    texts.0
}

#[test]
fn a_reset_of_a_file_that_cannot_be_read_says_so_and_trusts_nothing_more() {
    let (mut app, _directory) = device_window();
    let path = app.settings_path.clone().unwrap();
    app.settings.project_trust.insert("/work/no".into(), false);
    app.save_settings_now().unwrap();
    app.settings_ui.reset_confirm = true;
    let says = |app: &Cagents, unreadable| {
        let expected = cagents_ui_settings::reset_trust_detail("amd", unreadable);
        dialog_texts(app).contains(&expected)
    };
    assert!(says(&app, false) && !says(&app, true));
    let trusts_again = |app: &Cagents| {
        let expected = "Chats trust your projects again, also those you turned off or whose \
                        answer cagents can’t read.";
        dialog_texts(app).iter().any(|text| text == expected)
    };
    assert!(!trusts_again(&app));

    std::fs::write(&path, "not valid toml").unwrap();
    app.settings_persistence.file_problem = crate::settings::read_file(&path).problem;
    assert!(says(&app, true) && !says(&app, false));

    let task = app.reset_settings();
    settle_settings_task(&mut app, task);
    let saved = crate::settings::load(&path).unwrap();
    assert!(!saved.trust_projects_in_chats);
    let off = std::collections::BTreeMap::from([("/work/no".to_owned(), false)]);
    assert_eq!(saved.project_trust, off);

    // This computer's own window says nothing of a device, and that a reset
    // there trusts projects again.
    app.settings_ui.device_trust = None;
    assert!(!says(&app, true) && !says(&app, false));
    assert!(trusts_again(&app));
    // All of it is in view at the minimum 900x600 window with 150% scale.
    for id in [
        "dialog.reset-settings.cancel",
        "dialog.reset-settings.confirm",
    ] {
        let (window, viewport, content, control) = dialog_ui::tests::action_geometry(
            app.modal_view().unwrap(),
            iced::Size::new(600.0, 400.0),
            &widget::Id::new(id),
        );
        assert!(
            content > 0.0 && content <= viewport.height + 0.5,
            "{content} in {viewport:?}"
        );
        assert!(
            viewport.y + viewport.height <= control.y
                && control.height > 0.0
                && control.y + control.height <= window.height,
            "{id}: {control:?}"
        );
    }
}

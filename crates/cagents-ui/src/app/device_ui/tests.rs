use super::*;
use crate::agent::Provider;
use crate::workspace_model::{
    ModelProject,
    delta::{EditEffects, EditReceipt},
};
use iced::advanced::widget::{Operation as WidgetOperation, operation};
use iced::runtime::{UserInterface, user_interface::Cache};
use workspace_model_sync::{ModelRequest, ModelUpdate, test_server};

#[derive(Default)]
struct MountedFileList {
    offset: Option<f32>,
    bounds: Option<iced::Rectangle>,
    focus: Option<widget::Id>,
}

impl WidgetOperation for MountedFileList {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn WidgetOperation)) {
        visit(self);
    }

    fn scrollable(
        &mut self,
        id: Option<&widget::Id>,
        bounds: iced::Rectangle,
        _content: iced::Rectangle,
        translation: iced::Vector,
        _state: &mut dyn operation::Scrollable,
    ) {
        if id == Some(&widget::Id::new(FILE_LIST_SCROLL)) {
            self.offset = Some(translation.y);
            self.bounds = Some(bounds);
        }
    }

    fn focusable(
        &mut self,
        id: Option<&widget::Id>,
        _bounds: iced::Rectangle,
        state: &mut dyn operation::Focusable,
    ) {
        if state.is_focused() {
            self.focus = id.cloned();
        }
    }
}

fn file_list_entries() -> Vec<crate::device_service::Entry> {
    (0..1_000)
        .map(|index| crate::device_service::Entry {
            name: format!("file-{index}.txt"),
            directory: false,
            symlink: false,
        })
        .collect()
}

#[test]
fn device_file_window_projects_only_nearby_rows_and_clamps_after_reload() {
    let view = 10.0 * file_rows().pitch();
    let mut list = FileList::default();
    list.scroll.reported(0.0, view);
    assert_eq!(list.built(0), 0..0);
    assert_eq!(list.built(20_000), 0..20);

    // A partially visible first row at a deep offset, with one viewport
    // of overscan on each side.
    list.scroll.reported(file_rows().top(12_000) + 1.0, view);
    assert_eq!(list.built(20_000), 11_990..12_021);
    assert_eq!(list.built(30), 9..30);
    assert_eq!(list.built(3), 0..3);

    list.scroll.reported(file_rows().top(20_000), view);
    assert_eq!(list.built(20_000), 19_979..20_000);

    list.scroll.reported(file_rows().top(20_000), 132.0);
    assert_eq!(
        list.built(15),
        0..15,
        "the list may now fit a taller viewport"
    );
}

#[test]
fn keyboard_rows_keep_the_focused_row_its_neighbors_and_the_end_stops() {
    let list = FileList {
        focus_stops: vec![1, 4, 8, 12, 15],
        ..FileList::default()
    };
    assert_eq!(list.keyboard_rows(false).collect::<Vec<_>>(), [1, 15]);
    list.focused.set(Some(8));
    assert_eq!(
        list.keyboard_rows(false).collect::<Vec<_>>(),
        [1, 15, 4, 8, 12]
    );
    assert_eq!(list.keyboard_rows(true).collect::<Vec<_>>(), [8]);
    // Reload can leave focus on a row that is no longer a Tab stop.
    list.focused.set(Some(9));
    assert_eq!(
        list.keyboard_rows(false).collect::<Vec<_>>(),
        [1, 15, 8, 9, 12]
    );
}

#[test]
fn tab_from_a_wheel_scrolled_file_focuses_the_next_file_in_directory_order() {
    use iced::{Event, advanced::clipboard, mouse};
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.device_ui
        .replace_file_entries("/remote/docs".into(), file_list_entries());
    let size = iced::Size::new(1200.0, 850.0);
    let mut renderer = super::super::tests::headless_renderer();
    let mut ui = UserInterface::build(
        app.device_file_list(false),
        size,
        Cache::new(),
        &mut renderer,
    );
    let original = entry_id("file-3.txt");
    ui.operate(
        &renderer,
        &mut operation::focusable::focus(original.clone()),
    );
    let mut mounted = MountedFileList::default();
    ui.operate(&renderer, &mut mounted);
    assert_eq!(mounted.focus, Some(original.clone()));
    let mut messages = Vec::new();
    // Drawn first, as the list always is before the wheel reaches it.
    ui.update(
        &[
            Event::Window(iced::window::Event::RedrawRequested(
                iced::time::Instant::now(),
            )),
            Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Pixels {
                    x: 0.0,
                    y: -file_rows().top(300),
                },
            }),
        ],
        mouse::Cursor::Available(mounted.bounds.unwrap().center()),
        &mut renderer,
        &mut clipboard::Null,
        &mut messages,
    );
    let cache = ui.into_cache();
    let [
        ..,
        Message::Device(Action::FilesScrolled { offset, height }),
    ] = messages.as_slice()
    else {
        panic!("wheel scroll must report the list viewport");
    };
    drop(app.update_device(Action::FilesScrolled {
        offset: *offset,
        height: *height,
    }));
    assert!(
        !app.device_ui
            .file_list
            .built(app.device_ui.entries.len())
            .contains(&3)
    );
    let mut ui = UserInterface::build(app.device_file_list(false), size, cache, &mut renderer);
    let mut after_wheel = MountedFileList::default();
    ui.operate(&renderer, &mut after_wheel);
    assert_eq!(after_wheel.focus, Some(original));
    assert_eq!(after_wheel.offset, Some(*offset));

    // This is the operation COSMIC runs for Tab, including its second pass.
    let mut tab: Box<dyn WidgetOperation> = Box::new(operation::focusable::focus_next());
    loop {
        ui.operate(&renderer, tab.as_mut());
        match tab.finish() {
            operation::Outcome::Chain(next) => tab = next,
            _ => break,
        }
    }
    let mut after_tab = MountedFileList::default();
    ui.operate(&renderer, &mut after_tab);
    assert_eq!(after_tab.focus, Some(entry_id("file-4.txt")));
}

#[test]
fn directory_reload_keeps_the_mounted_scroll_position_and_focus() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let path = "/remote/docs";
    let entries = file_list_entries();
    app.device_ui.open = true;
    app.device_ui.path = path.into();
    app.device_ui
        .replace_file_entries(path.into(), entries.clone());
    let offset = file_rows().top(403);
    let focus = entry_id("file-407.txt");
    drop(app.update_device(Action::FilesScrolled {
        offset,
        height: 680.0,
    }));

    let size = iced::Size::new(1200.0, 850.0);
    let mut renderer = super::super::tests::headless_renderer();
    let mut ui = UserInterface::build(
        app.device_dialog_layout(size),
        size,
        Cache::new(),
        &mut renderer,
    );
    ui.operate(
        &renderer,
        &mut operation::scrollable::scroll_to(
            widget::Id::new(FILE_LIST_SCROLL),
            iced::widget::scrollable::AbsoluteOffset {
                x: None,
                y: Some(offset),
            },
        ),
    );
    ui.operate(&renderer, &mut operation::focusable::focus(focus.clone()));
    let cache = ui.into_cache();

    drop(app.update_device(Action::Browse));
    assert!(app.device_ui.busy);
    let mut ui = UserInterface::build(app.device_dialog_layout(size), size, cache, &mut renderer);
    let mut during = MountedFileList::default();
    ui.operate(&renderer, &mut during);
    assert_eq!(during.offset, Some(offset));
    assert_eq!(during.focus.as_ref(), Some(&focus));
    let cache = ui.into_cache();

    drop(app.update_device(Action::Loaded {
        generation: app.device_ui.generation,
        result: Ok(Reply::Directory {
            path: path.into(),
            entries,
        }),
    }));
    assert!(!app.device_ui.busy);
    let mut ui = UserInterface::build(app.device_dialog_layout(size), size, cache, &mut renderer);
    let mut after = MountedFileList::default();
    ui.operate(&renderer, &mut after);
    assert_eq!(after.offset, Some(offset));
    assert_eq!(after.focus, Some(focus));
}

/// A terminal's transcript folder opens with the keyboard on its transcript,
/// one of many files named by ID.
#[test]
fn a_file_shown_in_its_folder_has_the_keyboard() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let folder = PathBuf::from("/remote/transcripts");
    let listed = |app: &mut Cagents| {
        let entry = |name: &str| crate::device_service::Entry {
            name: name.into(),
            directory: false,
            symlink: false,
        };
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Directory {
                // Its own name for the folder can differ.
                path: "/mnt/remote/transcripts".into(),
                entries: vec![entry("a.log"), entry("b.log")],
            }),
        }));
    };
    drop(app.browse_device_file(folder.clone(), "b.log".into()));
    listed(&mut app);
    assert_eq!(app.device_ui.file_list.focused.get(), Some(1));
    assert!(app.device_ui.shown_file.is_none());

    // One that is gone by then leaves the folder open.
    app.device_ui.file_list.focused.set(None);
    drop(app.browse_device_file(folder, "gone.log".into()));
    listed(&mut app);
    assert_eq!(app.device_ui.file_list.focused.get(), None);
    assert!(app.device_ui.open);
}

fn publish_device_project_result(app: &mut Cagents, request: ModelRequest, effects: EditEffects) {
    let receipt = EditReceipt {
        identity: app.workspace_model.identity,
        sequence: app.workspace_model.sequence + 1,
        effects,
    };
    let updates = test_server::publish_updates(request, receipt, Vec::new());
    assert!(matches!(
        updates.as_slice(),
        [
            ModelUpdate::Committed { .. } | ModelUpdate::ReopenCommitted { .. },
            ModelUpdate::DeviceProjectPicked { .. }
        ]
    ));
    for update in updates {
        drop(app.update(Message::WorkspaceModelObserved(Box::new(update))));
    }
}

fn accept_device_project_pick(app: &mut Cagents, request: ModelRequest) {
    let pick = request
        .device_project_pick
        .as_ref()
        .expect("selected project");
    let row = ModelProject {
        repository: pick.repository.clone(),
        name: "Test project".into(),
        kind: ProjectKind::Git,
        ordinal: 1,
    };
    publish_device_project_result(
        app,
        request,
        EditEffects {
            projects: vec![row],
            ..Default::default()
        },
    );
}

#[test]
fn an_unsaved_automation_blocks_switching_but_can_open_another_window() {
    use crate::automation_ui::{Action as AutomationAction, Field};

    let mut app = super::super::tests::context_inspector_test_app(false);
    app.device_ui.devices = vec!["fixture-device".into()];
    app.automation_ui.update(AutomationAction::New);
    app.automation_ui.update(AutomationAction::Field(
        Field::Name,
        "Unsaved automation".into(),
    ));

    // Keep the task lazy. These tests replay the destination response
    // without launching a device or touching this user's placement file.
    drop(app.update(Message::Device(Action::Device(0))));
    assert!(app.automation_ui.draft_dirty());
    assert!(!app.device_ui.busy());
    assert!(app.device_ui.switching.is_none());
    assert!(app.notices.recent().any(|entry| {
        entry
            .notice
            .details
            .as_deref()
            .is_some_and(|detail| detail.contains("bot has unsaved changes"))
    }));

    drop(app.update(Message::Device(Action::OpenDeviceWindow(0))));
    assert!(app.device_ui.busy());
    drop(app.update(Message::Device(Action::DeviceOpened {
        device: "fixture-device".into(),
        result: Ok(None),
        replace: false,
        source_token: None,
    })));
    assert!(app.automation_ui.draft_dirty());
    assert!(app.window_exit.exit.is_none());
}

/// Choosing a device twice finds the window the first choice opened, and the
/// window a chat was handed from (#9114).
#[test]
fn choosing_a_device_again_names_the_window_already_open_there() {
    let slot = crate::device::scoped_window_slot("build-host", "window-2");
    let target = |device: &str, placed: Option<&str>, beside: Option<&str>| {
        let origin = WindowOrigin::of_device_window(&slot, placed.map(str::to_owned), || {
            beside.map(str::to_owned)
        });
        OpenedSwitch::target(device, origin).1
    };
    // The window it was opened from is still open beside it, and keeps its
    // place when this one switches on.
    let back = target("local", None, Some("window-2"));
    assert_eq!(back.slot, "window-2");
    let on = target("laptop", None, Some("window-2"));
    let there = crate::device::scoped_window_slot("laptop", "window-2");
    assert_eq!(on.slot, there);
    assert!(on.placement().is_none());
    // A switch replaced that window, so this one is it.
    let moved = target("laptop", Some("window-2"), None);
    assert_eq!(moved.slot, there);
    assert!(moved.placement().is_some());
    // Opened on its own, it has none to go back to but the one it opens.
    for device in ["local", "laptop"] {
        let first = target(device, None, None);
        assert_eq!(first.slot, target(device, None, None).slot);
        assert_ne!(first.slot, "window-2");
        crate::instance::validate_window_slot(&first.slot).unwrap();
        assert!(first.placement().is_none());
    }
}

/// The device's window opens while this one asks whether to close although it
/// couldn't be saved. The switch leaves that question up, and the banner has
/// its own once the person keeps the window.
#[test]
fn a_switch_waits_for_the_question_about_a_window_that_could_not_be_saved() {
    for changes in [false, true] {
        // It has a pane, and nowhere to save it.
        let mut app = super::super::tests::context_inspector_test_app(true);
        let (publisher, _requests) = super::super::workspace_model_sync::test_model_channel();
        app.workspace_model_tx = publisher;
        let window = window::Id::unique();
        app.core.set_main_window_id(Some(window));
        drop(app.update(Message::WindowCloseRequested(window)));
        assert!(app.dialogs.close_save_error.is_some());

        if changes {
            app.daemon_health_ui.health = super::super::tests::DAEMON_OUTAGE;
            assert!(
                app.publish_model_edit(crate::workspace_model::ModelEdit::RetitleChannel {
                    id: crate::model::ChannelId::new(),
                    title: "Lexer".into(),
                })
            );
        }
        let (opened, slot) = OpenedSwitch::fixture("fixture-device");
        drop(app.update(Message::Device(Action::DeviceOpened {
            device: "fixture-device".into(),
            result: Ok(Some(opened)),
            replace: true,
            source_token: None,
        })));
        assert!(app.window_exit.exit.is_none(), "changes: {changes}");
        assert_eq!(app.dialogs.transient_work_close, Some(window));
        assert!(app.dialogs.close_save_error.is_some());

        // Kept, it can still be left for the device, by the person's word.
        drop(app.update(Message::CancelTransientWorkClose));
        assert!(app.dialogs.transient_work_close.is_none());
        assert!(app.window_exit.exit.is_none());
        assert_eq!(app.device_ui.ready_switch.as_ref().unwrap().slot, slot);
        assert_eq!(app.device_switch_blocker(), None);
        assert_eq!(app.changes_lost_by_switch().is_some(), changes);
        drop(app.update(Message::Device(if changes {
            Action::SwitchAnyway
        } else {
            Action::FinishSwitch
        })));
        drop(
            app.update(Message::Device(Action::SwitchDestinationChecked {
                slot,
                result: Ok(true),
                source_token: None,
            })),
        );
        assert!(app.window_exit.exit.is_some(), "changes: {changes}");
    }
}

#[test]
fn an_edit_during_switch_keeps_the_source_open_until_finish_uses_the_same_window() {
    use super::super::tests::{editing_repository_app, repository_runtime};

    let (mut app, card) = editing_repository_app();
    let (mut editor, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "");
    editor.set_auto_save(false);
    app.cards
        .insert(card, CardRuntime::Repository(Box::new(editor)));
    let window = window::Id::unique();
    app.core.set_main_window_id(Some(window));
    app.device_ui.devices = vec!["fixture-device".into()];
    let (window_name, opened) = OpenedSwitch::target(
        "fixture-device",
        WindowOrigin::of_device_window("device-w0123456789abcde", None, || None),
    );
    let slot = opened.slot.clone();
    assert_eq!(
        slot,
        crate::device::scoped_window_slot("fixture-device", &window_name)
    );
    assert!(opened.origin.is_none());
    let ready = Action::DeviceOpened {
        device: "fixture-device".into(),
        result: Ok(Some(opened)),
        replace: true,
        source_token: None,
    };

    drop(app.update(Message::Device(Action::Device(0))));
    assert_eq!(app.device_ui.switching.as_deref(), Some("fixture-device"));
    assert!(app.device_ui.busy());
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Edit(text_editor::Edit::Insert('x')),
        })),
    );

    drop(app.update(Message::Device(ready)));
    assert!(app.window_exit.exit.is_none());
    assert_eq!(app.core.main_window_id(), Some(window));
    assert_eq!(
        repository_runtime(&app, card).editor_text().as_deref(),
        Some("x")
    );
    assert!(repository_runtime(&app, card).is_dirty());
    assert!(app.device_ui.switching.is_none());
    assert!(!app.device_ui.busy());
    assert_eq!(app.device_ui.ready_switch.as_ref().unwrap().slot, slot);
    // The banner names what holds the switch, without a notice of its own.
    assert_eq!(
        app.device_switch_blocker(),
        Some("Finish saving or resolve your editor changes.")
    );
    assert_eq!(app.notices.recent().count(), 0);
    // A screen reader hears the heading once, and what holds the switch as
    // that changes.
    let (heading, held) = app.device_switch_said();
    assert!(
        heading
            .as_deref()
            .is_some_and(|heading| heading.ends_with(" is open in another window"))
    );
    assert_eq!(
        held.as_deref(),
        Some("Finish saving or resolve your editor changes.")
    );
    app.device_ui.busy = true;
    assert_eq!(
        app.device_switch_said(),
        (
            heading,
            Some("Wait for the device operation to finish.".to_owned())
        )
    );
    app.device_ui.busy = false;

    // Selecting the same device again consults the retained switch, and says
    // why it can't finish.
    drop(app.update(Message::Device(Action::Device(0))));
    assert!(!app.device_ui.busy());
    assert!(
        app.notices
            .recent()
            .any(|entry| entry.notice.message == "This window can't switch devices yet")
    );
    assert_eq!(app.chrome_ui.open_popup(), Some(chrome_ui::Popup::Notices));
    assert!(app.window_exit.exit.is_none());
    app.chrome_ui.close_popup(chrome_ui::Popup::Notices);

    drop(app.update(Message::Repository(RepositoryAction::DiscardEdits { card })));
    drop(app.update(Message::Device(Action::Device(0))));
    assert!(app.device_ui.busy());
    assert!(app.device_ui.switching.is_none(), "no second device launch");
    assert_eq!(app.device_ui.ready_switch.as_ref().unwrap().slot, slot);
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card,
            action: text_editor::Action::Edit(text_editor::Edit::Insert('y')),
        })),
    );
    drop(
        app.update(Message::Device(Action::SwitchDestinationChecked {
            slot: slot.clone(),
            result: Ok(true),
            source_token: None,
        })),
    );
    assert!(app.window_exit.exit.is_none());
    assert!(repository_runtime(&app, card).is_dirty());

    drop(app.update(Message::Repository(RepositoryAction::DiscardEdits { card })));
    drop(app.update(Message::Device(Action::FinishSwitch)));
    drop(
        app.update(Message::Device(Action::SwitchDestinationChecked {
            slot,
            result: Ok(true),
            source_token: None,
        })),
    );
    assert!(app.window_exit.exit.is_some());
    assert!(app.core.main_window_id().is_none());
}

/// What a switch, or opening a device's window, was refused for now.
fn switch_refusal(app: &Cagents) -> Option<&str> {
    app.notices
        .recent()
        .find(|entry| entry.notice.key == Some(NoticeKey::DeviceSwitch))
        .map(|entry| entry.notice.message.as_str())
}

/// Each refusal is shown in Notices, and goes once what it names is over.
#[test]
fn a_refused_switch_says_why_until_that_is_over() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.device_ui.devices = vec!["fixture-device".into(), "other-device".into()];
    let look = |app: &mut Cagents| drop(app.update(Message::Device(Action::Menu(false))));

    app.device_ui.busy = true;
    drop(app.update(Message::Device(Action::Device(0))));
    assert_eq!(
        switch_refusal(&app),
        Some("Wait for the current device operation to finish, then try again.")
    );
    assert_eq!(app.chrome_ui.open_popup(), Some(chrome_ui::Popup::Notices));
    look(&mut app);
    assert!(switch_refusal(&app).is_some(), "it is still under way");
    app.device_ui.busy = false;
    look(&mut app);
    assert_eq!(switch_refusal(&app), None);

    let (_, opened) = OpenedSwitch::target(
        "fixture-device",
        WindowOrigin {
            name: "primary".into(),
            takes_place: true,
        },
    );
    app.device_ui.ready_switch = Some(opened);
    drop(app.update(Message::Device(Action::Device(1))));
    assert_eq!(
        switch_refusal(&app),
        Some("Finish switching or keep both windows before choosing another device.")
    );
    assert_eq!(app.chrome_ui.open_popup(), Some(chrome_ui::Popup::Notices));
    drop(app.update(Message::Device(Action::KeepBothWindows)));
    assert_eq!(switch_refusal(&app), None);

    drop(app.update(Message::Device(Action::DeviceOpened {
        device: "fixture-device".into(),
        result: Err(OpenFailure::Other("Couldn't reach fixture-device.".into())),
        replace: true,
        source_token: None,
    })));
    look(&mut app);
    assert_eq!(switch_refusal(&app), Some("Couldn't reach fixture-device."));
    assert_eq!(app.chrome_ui.open_popup(), Some(chrome_ui::Popup::Notices));
    drop(app.update(Message::Device(Action::Device(0))));
    assert!(app.device_ui.busy(), "it tries again");
    assert_eq!(switch_refusal(&app), None);
}

/// The window a switch opened hears that the first one is still open until the
/// person decides, whichever comes first: their choice or its answer.
#[test]
fn keeping_both_windows_ends_the_report_that_one_waits() {
    use std::io::Read as _;
    let mut app = super::super::tests::context_inspector_test_app(false);
    let (_, opened) = OpenedSwitch::target(
        "fixture-device",
        WindowOrigin {
            name: "primary".into(),
            takes_place: true,
        },
    );
    let slot = opened.slot.clone();
    let waits = "Finish saving or resolve your editor changes.";
    let report = |app: &mut Cagents| {
        let (kept, mut heard) = std::os::unix::net::UnixStream::pair().unwrap();
        heard.set_nonblocking(true).unwrap();
        drop(app.update(Message::Device(Action::HeldWindowReported {
            slot: slot.clone(),
            report: Some(std::sync::Arc::new(crate::instance::HeldWindowReport::new(
                kept,
            ))),
        })));
        move || matches!(heard.read(&mut [0; 1]), Ok(0))
    };
    assert_eq!(app.held_window(waits), None, "nothing was opened");
    app.device_ui.ready_switch = Some(opened);
    let (told, held) = app.held_window(waits).expect("it says so");
    assert_eq!(told, slot);
    assert_ne!(
        told, held.slot,
        "it names this window, not the one it tells"
    );
    assert_eq!(
        held,
        crate::instance::HeldWindow {
            slot: crate::instance::window_slot().to_owned(),
            device: None,
            reason: waits.into(),
        }
    );
    let mut ended = report(&mut app);
    assert!(!ended(), "it still waits");
    assert_eq!(app.held_window(waits), None, "it is said once");
    drop(app.update(Message::Device(Action::KeepBothWindows)));
    assert!(ended());

    let mut ended = report(&mut app);
    assert!(ended(), "it was settled before the answer came");
}

/// The window switched to says which one is still open, why, and how to get to
/// it, until that one closes or is kept.
#[test]
fn a_window_left_open_by_a_switch_is_named_until_it_lets_go() {
    use crate::instance::{HeldWindow, HeldWindowNotice};
    let mut app = super::super::tests::context_inspector_test_app(false);
    let held = |device: Option<&str>| {
        let (connection, _) = std::os::unix::net::UnixStream::pair().unwrap();
        HeldWindowNotice::new(
            HeldWindow {
                slot: "first".into(),
                device: device.map(Into::into),
                reason: "Finish saving or resolve your editor changes.".into(),
            },
            connection,
        )
    };
    let said = |app: &Cagents| {
        let entry = app
            .notices
            .recent()
            .find(|entry| entry.notice.key == Some(NoticeKey::WindowStillOpen("first".into())))?;
        let [show] = &app.entry_actions(entry)[..] else {
            panic!("it offers one way there");
        };
        assert_eq!(show.label, "Show it");
        assert!(matches!(
            &show.message,
            Message::Device(Action::ShowWindow(slot)) if slot == "first"
        ));
        Some(entry.notice.message.clone())
    };
    let earlier = held(None);
    drop(app.update(Message::Device(Action::WindowHeld(earlier.clone()))));
    assert_eq!(
        said(&app).as_deref(),
        Some(
            "Your window on this computer is still open: Finish saving or resolve your editor changes."
        )
    );
    let last = held(Some("fixture-device"));
    drop(app.update(Message::Device(Action::WindowHeld(last.clone()))));
    drop(app.update(Message::Device(Action::WindowReleased(earlier))));
    assert_eq!(
        said(&app).as_deref(),
        Some(
            "Your window on fixture-device is still open: Finish saving or resolve your editor changes."
        ),
        "what the window said since still holds"
    );
    drop(app.update(Message::Device(Action::WindowReleased(last.clone()))));
    assert_eq!(said(&app), None);

    // Showing one that has closed meanwhile finds that out.
    drop(app.update(Message::Device(Action::WindowHeld(last))));
    let shown = |result| {
        Message::Device(Action::WindowShown {
            slot: "first".into(),
            result,
        })
    };
    drop(app.update(shown(Ok(true))));
    assert!(said(&app).is_some());
    drop(app.update(shown(Ok(false))));
    assert_eq!(said(&app), None);
}

/// Changes that a switch would lose hold it as other unfinished work does, so
/// the window that opened hears of them, whether they are found when the device
/// connects or when the person finishes the switch.
#[tokio::test]
async fn a_switch_held_by_lost_changes_is_reported_to_the_opened_window() {
    use iced::futures::StreamExt as _;

    for finishing in [false, true] {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (publisher, _requests) = super::super::workspace_model_sync::test_model_channel();
        app.workspace_model_tx = publisher;
        app.daemon_health_ui.health = super::super::tests::DAEMON_OUTAGE;
        app.core.set_main_window_id(Some(window::Id::unique()));
        assert!(
            app.publish_model_edit(crate::workspace_model::ModelEdit::RetitleChannel {
                id: crate::model::ChannelId::new(),
                title: "Lexer".into(),
            })
        );

        let (opened, slot) = OpenedSwitch::fixture("fixture-device");
        let action = if finishing {
            app.device_ui.ready_switch = Some(opened);
            Action::SwitchDestinationChecked {
                slot: slot.clone(),
                result: Ok(true),
                source_token: None,
            }
        } else {
            Action::DeviceOpened {
                device: "fixture-device".into(),
                result: Ok(Some(opened)),
                replace: true,
                source_token: None,
            }
        };
        let task = app.update(Message::Device(action));
        assert!(app.window_exit.exit.is_none());
        assert!(app.device_ui.ready_switch.is_some());

        // No window has this slot, so none takes the report.
        let mut effects = iced::runtime::task::into_stream(task).expect("it is reported");
        let told = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            while let Some(effect) = effects.next().await {
                if let iced::runtime::Action::Output(cosmic::Action::App(Message::Device(
                    Action::HeldWindowReported { slot, .. },
                ))) = effect
                {
                    return Some(slot);
                }
            }
            None
        })
        .await
        .expect("the report ends");
        assert_eq!(told, Some(slot), "finishing: {finishing}");
    }
}

/// A refusal to finish a switch that loses changes goes once none is lost.
#[test]
fn a_refusal_over_lost_changes_goes_with_them() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let (publisher, requests) = super::super::workspace_model_sync::test_model_channel();
    app.workspace_model_tx = publisher;
    app.daemon_health_ui.health = super::super::tests::DAEMON_OUTAGE;
    app.core.set_main_window_id(Some(window::Id::unique()));
    assert!(
        app.publish_model_edit(crate::workspace_model::ModelEdit::RetitleChannel {
            id: crate::model::ChannelId::new(),
            title: "Lexer".into(),
        })
    );
    let (opened, _) = OpenedSwitch::fixture("fixture-device");
    app.device_ui.ready_switch = Some(opened);

    drop(app.update(Message::Device(Action::FinishSwitch)));
    app.settle_device_switch();
    assert_eq!(
        app.device_ui.switch_refusal,
        Some(SwitchRefusal::LosesChanges)
    );
    while requests.try_recv_request().is_ok() {}
    app.settle_device_switch();
    assert!(app.device_ui.switch_refusal.is_none());
}

#[test]
fn finishing_with_a_closed_destination_preserves_the_source() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let window = window::Id::unique();
    app.core.set_main_window_id(Some(window));
    let (_, opened) = OpenedSwitch::target(
        "fixture-device",
        WindowOrigin {
            name: "primary".into(),
            takes_place: true,
        },
    );
    let slot = opened.slot.clone();
    app.device_ui.ready_switch = Some(opened);

    drop(app.update(Message::Device(Action::FinishSwitch)));
    drop(
        app.update(Message::Device(Action::SwitchDestinationChecked {
            slot,
            result: Ok(false),
            source_token: None,
        })),
    );

    assert_eq!(app.core.main_window_id(), Some(window));
    assert!(app.device_ui.ready_switch.is_none());
    assert!(!app.device_ui.busy());
    assert!(app.notices.recent().any(|entry| {
        entry
            .notice
            .message
            .contains("window on fixture-device closed")
    }));
}

/// The banner names what a switch loses before it connects. A window opened
/// beside this one leaves it open, and asks nothing.
#[test]
fn a_switch_asks_about_lost_changes_before_it_connects() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let (publisher, requests) = super::super::workspace_model_sync::test_model_channel();
    app.workspace_model_tx = publisher;
    app.daemon_health_ui.health = super::super::tests::DAEMON_OUTAGE;
    app.core.set_main_window_id(Some(window::Id::unique()));
    app.device_ui.devices = vec!["fixture-device".into()];
    let rename = |app: &mut Cagents, title: &str| {
        assert!(
            app.publish_model_edit(crate::workspace_model::ModelEdit::RetitleChannel {
                id: crate::model::ChannelId::new(),
                title: title.into(),
            })
        );
    };
    let fail = |app: &mut Cagents, replace| {
        drop(app.update(Message::Device(Action::DeviceOpened {
            device: "fixture-device".into(),
            result: Err(OpenFailure::Other("unreachable".into())),
            replace,
            source_token: None,
        })));
        assert!(!app.device_ui.busy());
    };
    rename(&mut app, "Lexer");

    drop(app.update(Message::Device(Action::OpenDeviceWindow(0))));
    assert!(app.device_ui.busy());
    assert!(app.device_ui.asked_switch.is_none());
    fail(&mut app, false);

    drop(app.update(Message::Device(Action::Device(0))));
    assert!(!app.device_ui.busy(), "nothing connects yet");
    assert_eq!(
        app.device_ui.asked_switch.as_deref(),
        Some("fixture-device")
    );
    let (heading, asked) = app.device_switch_said();
    assert_eq!(heading.as_deref(), Some("Switch to fixture-device?"));
    assert_eq!(asked, app.changes_lost_by_switch(), "it is said as shown");
    drop(app.update(Message::Device(Action::StayOnDevice)));
    assert!(app.device_ui.asked_switch.is_none());
    assert_eq!(app.device_switch_said(), (None, None));
    drop(app.update(Message::Device(Action::SwitchAnyway)));
    assert!(!app.device_ui.busy());
    assert!(
        app.changes_lost_by_switch().is_some(),
        "an answer without a question gives nothing up"
    );

    drop(app.update(Message::Device(Action::Device(0))));
    drop(app.update(Message::Device(Action::SwitchAnyway)));
    assert!(app.device_ui.asked_switch.is_none());
    assert_eq!(app.device_ui.switching.as_deref(), Some("fixture-device"));
    // A change made since asks for itself.
    rename(&mut app, "Later");
    let lost = app.changes_lost_by_switch().unwrap();
    assert!(
        lost.contains("“Later”") && !lost.contains("“Lexer”"),
        "{lost}"
    );
    fail(&mut app, true);

    // The answer was for the switch that failed: the next one asks about both.
    // Sent meanwhile, they leave only the switch to go on with.
    drop(app.update(Message::Device(Action::Device(0))));
    assert!(!app.device_ui.busy());
    let lost = app.changes_lost_by_switch().unwrap();
    assert!(
        lost.contains("“Later”") && lost.contains("“Lexer”"),
        "{lost}"
    );
    while requests.try_recv_request().is_ok() {}
    assert!(app.changes_lost_by_switch().is_none());
    drop(app.update(Message::Device(Action::FinishSwitch)));
    assert_eq!(app.device_ui.switching.as_deref(), Some("fixture-device"));
    fail(&mut app, true);

    // The device can go from the list while the banner asks.
    rename(&mut app, "Last");
    drop(app.update(Message::Device(Action::Device(0))));
    app.device_ui.devices.clear();
    drop(app.update(Message::Device(Action::SwitchAnyway)));
    assert!(!app.device_ui.busy());
    assert!(app.device_ui.asked_switch.is_none());
    // The answer went with that switch: the next one asks again.
    assert!(app.changes_lost_by_switch().is_some());
}

#[test]
fn refused_branch_worktree_creation_refocuses_the_preserved_draft() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let main = PathBuf::from("/device/demo");
    let source = WorktreeSource {
        project_id: ProjectId::new(),
        repository: main.join(".git"),
        main: main.clone(),
        base: "feature".into(),
        branch: "topic/derived".into(),
        folder: "custom-folder".into(),
        recreates: None,
    };
    let request = Operation::Git {
        root: main,
        operation: GitOperation::CreateWorktreeFromBranch {
            repository: source.repository.clone(),
            name: source.folder.clone(),
            branch: source.branch.clone(),
            base: source.base.clone(),
        },
    };
    app.device_ui.open = true;
    app.device_ui.busy = true;
    app.device_ui.generation = 1;
    app.device_ui.pending = Some(request);
    app.device_ui.worktree_source = Some(source);

    let refusal = "The starting branch no longer exists.";
    let focus = app.update_device(Action::Loaded {
        generation: 1,
        result: Err(refusal.into()),
    });

    let draft = app.device_ui.worktree_source.as_ref().unwrap();
    assert!(app.device_ui.open);
    assert!(!app.device_ui.busy);
    assert_eq!(app.device_ui.notice.as_deref(), Some(refusal));
    assert_eq!(draft.branch, "topic/derived");
    assert_eq!(draft.folder, "custom-folder");
    assert_eq!(
        super::super::tests::focused_element(app.device_dialog(), focus),
        Some(widget::Id::new(WORKTREE_BRANCH_ID)),
    );
}

#[test]
fn a_device_ssh_cannot_reach_is_reported_without_asking_it_more() {
    let reason = "build-host could not be reached over SSH: connect to host build-host port 22: Connection timed out. Check that `ssh build-host` connects without asking for a password, then try again.";
    // Each question would wait out another SSH connection timeout.
    let failure = diagnose_with("build-host", Some(reason), None, |arguments| {
        panic!("asked the device again: {arguments:?}")
    });
    assert!(matches!(failure, OpenFailure::Other(message) if message == reason));
    // Nor is one SSH reached that then said nothing (#4486).
    let slow = "build-host was reached over SSH, but its cagents daemon did not answer within 30 seconds. It may be busy or stuck: try again, or check it with `ssh build-host cagents daemon status`.";
    let failure = diagnose_with("build-host", Some(slow), None, |arguments| {
        panic!("asked the device again: {arguments:?}")
    });
    assert!(matches!(failure, OpenFailure::Other(message) if message == slow));
    // Any other failure is still looked into.
    let asked = std::cell::Cell::new(0);
    let _ = diagnose_with(
        "build-host",
        Some("the background service stopped"),
        None,
        |_| {
            asked.set(asked.get() + 1);
            Ok((false, String::new()))
        },
    );
    assert_eq!(asked.get(), 2);
}

#[test]
fn a_peer_reachability_failure_skips_update_and_status_probes() {
    let output =
        r#"{"ok":false,"error":{"kind":"device_unreachable","message":"Peer is offline."}}"#;
    let reason = device_update_ui::error_message(output);
    let reachability = device_update_ui::reachability(output);
    let failure = diagnose_with("office", reason.as_deref(), reachability, |arguments| {
        panic!("asked the offline peer again: {arguments:?}")
    });
    assert!(matches!(failure, OpenFailure::Other(message) if message == "Peer is offline."));
}

#[test]
fn a_failed_command_is_read_from_the_json_it_wrote_to_stderr() {
    let refusal = r#"{"ok":false,"error":{"kind":"device_incompatible","message":"old runs an older cagents","details":{"device":"old","expected":210,"protocol":208}}}"#;
    let stderr = format!("2026-11-26 WARN reconnecting\n{refusal}\n");
    let printed = json_result(false, b"", stderr.as_bytes());
    // A device that is older says so, so the window offers the update.
    assert_eq!(device_update_ui::mismatch(&printed), Some(208));
    assert_eq!(
        device_update_ui::error_message(&printed).as_deref(),
        Some("old runs an older cagents")
    );
    assert_eq!(
        json_result(true, b"{\"ok\":true}\n", b"noise"),
        "{\"ok\":true}\n"
    );
    assert_eq!(json_result(false, b"", b"ssh: no route\n"), "");
}

#[test]
fn devices_menu_and_keyboard_chat_picker_transfer_keyboard_ownership() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.settings.show_status_bar = true;
    app.core.set_keyboard_nav(true);
    drop(app.new_native_chat(Provider::Codex, Some(PathBuf::from("/unused"))));
    drop(app.update(Message::RunCommand(
        workspace_widget::GlobalShortcut::ChatPermissions,
    )));
    assert!(app.chat_picker_owns_keyboard());
    assert!(!app.core.keyboard_nav());
    drop(app.update(Message::Device(Action::Menu(true))));
    assert!(app.device_menu_open());
    assert!(!app.chat_picker_owns_keyboard());
    // Its Tab walks the chooser alone, which may be a surface of its
    // own that the window's traversal would run on from.
    assert!(!app.core.keyboard_nav(), "Devices owns Tab");
    // Its keyboard is its own: a shortcut waits for it to close, as a
    // press in the window beyond it closes it.
    drop(app.update(Message::RunCommand(
        workspace_widget::GlobalShortcut::ChatPermissions,
    )));
    assert!(app.device_menu_open());
    assert!(!app.chat_picker_owns_keyboard());
    drop(app.update(Message::ChromeUi(chrome_ui::Action::Close)));
    assert!(!app.device_menu_open());
    assert!(app.core.keyboard_nav(), "the reader's traversal is back");
    drop(app.update(Message::RunCommand(
        workspace_widget::GlobalShortcut::ChatPermissions,
    )));
    assert!(app.chat_picker_owns_keyboard());
    assert!(!app.core.keyboard_nav());
}

// ProjectDirs uses the isolated XDG config directory on Linux.
#[cfg(target_os = "linux")]
#[test]
fn saved_device_reload_failure_keeps_selection_and_allows_retry() {
    const CHILD: &str = "CAGENTS_TEST_DEVICE_RELOAD_CONFIG";
    if std::env::var_os(CHILD).is_none() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config");
        std::fs::create_dir(&config).unwrap();
        std::fs::write(config.join(".device-reload-fixture"), []).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::device_ui::tests::saved_device_reload_failure_keeps_selection_and_allows_retry",
                "--nocapture",
            ])
            .env(CHILD, &config)
            .env("XDG_CONFIG_HOME", &config)
            .env("XDG_DATA_HOME", directory.path().join("data"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }

    let path = crate::device::configuration_path().unwrap();
    let config = PathBuf::from(std::env::var_os(CHILD).unwrap());
    assert!(
        path.starts_with(&config) && config.join(".device-reload-fixture").is_file(),
        "test requires a private device registry"
    );
    let device = crate::device::Device {
        name: "test-workstation".into(),
        host: "fixture-host".into(),
        executable: "cagents".into(),
    };
    crate::device::save(device.clone()).unwrap();
    crate::device::select(Some(&device.name)).unwrap();

    let mut app = super::super::tests::context_inspector_test_app(false);
    app.device_ui.set_devices(vec![device.clone()]);
    let before = app.device_ui.devices.clone();
    drop(app.update(Message::Device(Action::Configure)));
    drop(app.update(Message::Device(Action::ConfigName("new-device".into()))));
    app.device_ui.busy = true;

    std::fs::write(path, b"incomplete JSON").unwrap();
    drop(app.update(Message::Device(Action::ConfigSaved(Ok(())))));

    assert!(!app.device_ui.busy);
    assert!(app.device_ui.open && app.device_ui.configure);
    assert_eq!(app.device_ui.devices, before);
    assert_eq!(crate::device::selected().unwrap().name, device.name);
    assert_eq!(app.device_ui.config_name, "new-device");
    assert!(
        app.device_ui
            .notice
            .as_deref()
            .unwrap()
            .starts_with("Saved, but the device list could not be read:")
    );
}

/// What the window last reported.
fn last_notice(app: &Cagents) -> Option<&str> {
    super::super::tests::last_notice(app).map(|notice| notice.message.as_str())
}

/// A device window's Files lists the device's checkout with its Git
/// status, keeps it current on the device timer, and opens its rows on
/// the device rather than on this computer.
#[test]
fn a_device_windows_files_lists_the_checkout_and_opens_rows_in_device_panes() {
    use super::super::context_sections::{Action as ContextAction, WorkspaceView};
    use crate::repository::{ChangeArea, ChangeKind, ChangedPath, RepoPath, WorkingFiles};

    const CHILD: &str = "CAGENTS_TEST_DEVICE_FILES";
    const TEST: &str = "app::device_ui::tests::a_device_windows_files_lists_the_checkout_and_opens_rows_in_device_panes";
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
    crate::device::save(crate::device::Device {
        name: "files-test".into(),
        host: "fixture-device".into(),
        executable: "cagents".into(),
    })
    .unwrap();
    crate::device::select(Some("files-test")).unwrap();

    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    app.sidebar_model = sidebar::test_support::panel_model();
    app.sidebar_model.device = Some("files-test".into());
    app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
    app.open_pane_inspector_now(card);
    let generation = app.refresh_ui.source_generation;
    drop(app.handle_context_section(ContextAction::Show(WorkspaceView::Files)));
    assert_eq!(app.workspace_view_shown(), Some(WorkspaceView::Files));
    assert_eq!(
        app.refresh_ui.source_generation,
        generation.wrapping_add(1),
        "showing Files asks the device for its checkout"
    );
    let key = app
        .sidebar_model
        .source_control
        .as_ref()
        .unwrap()
        .key
        .clone();
    let path = |path: &str| RepoPath::parse(path).unwrap();
    let snapshot = RepositorySnapshot {
        status: StatusSnapshot {
            entries: vec![ChangedPath {
                path: path("src/main.rs"),
                old_path: None,
                area: ChangeArea::Unstaged,
                kind: ChangeKind::Modified,
                conflict: None,
                submodule: false,
                added_lines: None,
                removed_lines: None,
                index_oid: None,
                link: Some(false),
            }],
            ..StatusSnapshot::default()
        },
        files: WorkingFiles {
            paths: vec![path("README.md"), path("src/main.rs")],
            tracked_count: 2,
            ..WorkingFiles::default()
        },
        remotes: Vec::new(),
        local_refs: Vec::new(),
        remote_refs: Vec::new(),
        remote_heads: Vec::new(),
        operation: None,
        upstream_replaced: 0,
        upstream_others: None,
        created_base: None,
    };
    let read = source_control_ui::source_control_read(
        key.clone(),
        None,
        snapshot,
        Some(crate::repository::SnapshotDigest::fixture(1)),
        FileTree::Built,
    );
    let request = app.refresh_ui.source_generation;
    drop(app.source_control_loaded(key.clone(), request, Ok(read)));
    let source = app.sidebar_model.source_control.as_ref().unwrap();
    assert!(source.files_built());
    assert!(
        source
            .files
            .iter()
            .any(|row| row.path == path("src/main.rs")),
        "the device's files are listed"
    );
    assert!(
        app.refresh_ui.source_reload.due().is_some(),
        "until the device reports changes, shown Files are read again on a timer"
    );

    // A file opens in a pane that reads it on the device, at the
    // device's path, rather than in the Device files dialog.
    drop(app.update(Message::Sidebar(SidebarAction::OpenFile {
        key: key.clone(),
        path: path("src/main.rs"),
    })));
    assert!(!app.device_ui.open);
    let pending = app
        .pending_panel_open
        .as_ref()
        .expect("the file opens in a pane");
    assert_eq!(pending.path, Path::new("src/main.rs"));
    assert!(
        matches!(
            app.cards.get(&pending.card),
            Some(CardRuntime::Repository(runtime))
                if runtime.files_on_device()
                    && runtime.descriptor.worktree == key.canonical_path
        ),
        "the pane reads the device's checkout"
    );
    // Its save takes nothing into this computer's crash recovery: device
    // paths aren't counted, so however many there are, the save starts.
    let card = pending.card;
    let others = (0..300)
        .map(|index| {
            let runtime = RepositoryRuntime::new_directory(RepositoryView {
                project: key.project_id,
                repository: format!("/remote/other-{index}").into(),
                worktree: format!("/remote/other-{index}").into(),
                selected_file: None,
                reveal: None,
            });
            let other = CardId::new();
            app.cards
                .insert(other, CardRuntime::Repository(Box::new(runtime)));
            other
        })
        .collect::<Vec<_>>();
    app.status = None;
    assert!(app.prepare_editor_save(card));
    assert!(app.status.is_none(), "{:?}", app.status);
    for other in others {
        app.cards.remove(&other);
    }
    let settle = |app: &mut Cagents| {
        app.device_ui.busy = false;
        app.device_ui.pending = None;
        app.device_ui.open = false;
    };
    settle(&mut app);

    // This computer's file manager can't reach it; the device's browser
    // shows the file's folder, or the folder itself.
    for (row, folder) in [("src/main.rs", "src"), ("src", "src"), ("README.md", "")] {
        settle(&mut app);
        app.device_ui.path.clear();
        drop(app.update(Message::Sidebar(SidebarAction::FileCommand {
            key: key.clone(),
            path: path(row),
            command: sidebar::FileCommand::RevealInFileManager,
        })));
        assert!(app.device_ui.open, "{row}");
        assert_eq!(app.device_ui.panel, Panel::Files);
        assert_eq!(
            PathBuf::from(&app.device_ui.path),
            key.canonical_path.join(folder),
            "{row}"
        );
    }
    settle(&mut app);

    // No editor here reaches the device.
    drop(
        app.update(Message::Sidebar(SidebarAction::OpenFileInEditor {
            key: key.clone(),
            path: path("src/main.rs"),
            editor_id: "code".into(),
        })),
    );
    assert!(!app.device_ui.open);
    assert_eq!(
        last_notice(&app),
        Some("The selected editor is no longer available.")
    );

    // A folder project on the device is listed through the device too,
    // and a poll that finds it as it was leaves the rows alone.
    let folder = ProjectId::new();
    *app.sidebar_model.projects = vec![
        SidebarProject::new(
            folder,
            RepositoryId::new(),
            "Notes".into(),
            "/srv/notes".into(),
            Vec::new(),
            Vec::new(),
        )
        .with_kind(ProjectKind::Folder),
    ];
    app.active_workspace = Some("/srv/notes".into());
    drop(app.rebind_source_control());
    let source = app.sidebar_model.source_control.as_ref().unwrap();
    assert_eq!(source.key.canonical_path, Path::new("/srv/notes"));
    assert!(
        app.refresh_ui.source_cancel.is_some(),
        "the device is asked"
    );
    let key = source.key.clone();
    let listing = || {
        Ok(repository_widget::FileMatches::listing(vec![
            repository_widget::RepositoryFile {
                path: "docs".into(),
                directory: true,
                ..Default::default()
            },
            repository_widget::RepositoryFile {
                path: "todo.md".into(),
                ..Default::default()
            },
        ]))
    };
    // What the worker answers for the panel the window shows.
    let land = |app: &mut Cagents| {
        let previous = app
            .sidebar_model
            .source_control
            .as_ref()
            .and_then(|source| source.folder_listing().cloned());
        let result = source_control_ui::folder_read(
            key.clone(),
            previous.as_deref(),
            String::new(),
            listing(),
        );
        drop(app.update(Message::DirectoryFilesLoaded {
            key: key.clone(),
            request: app.refresh_ui.source_generation,
            result,
        }));
    };
    land(&mut app);
    let listed = app.sidebar_model.source_control.clone().unwrap();
    assert!(listed.files.iter().any(|row| row.path == path("todo.md")));
    app.refresh_ui.focused = false;
    for _ in 0..2 {
        let due = app.refresh_ui.source_reload.due().unwrap();
        drop(app.update_refresh(super::super::refresh_ui::Action::SourceReload(due)));
        assert!(
            app.refresh_ui.source_cancel.is_some(),
            "the poll reads it again"
        );
        land(&mut app);
        assert_eq!(app.sidebar_model.source_control.as_ref(), Some(&listed));
    }
    assert!(
        app.refresh_ui.source_reload.due().unwrap() > Instant::now() + Duration::from_secs(20),
        "an unchanged folder is polled less often"
    );

    // Typing in the filter searches the device once the typing pauses,
    // and nothing is asked of it per keystroke.
    drop(
        app.update(Message::Sidebar(SidebarAction::ToggleFilesFilter {
            key: key.clone(),
        })),
    );
    let mut owed = Vec::new();
    for query in ["t", "to"] {
        drop(
            app.update(Message::Sidebar(SidebarAction::FilesQueryChanged {
                key: key.clone(),
                query: query.into(),
            })),
        );
        assert!(app.refresh_ui.source_cancel.is_none(), "{query}");
        owed.push(app.refresh_ui.source_reload.due().unwrap());
    }
    assert!(owed[1] >= owed[0], "a keystroke puts the search off");
    assert!(owed[1] < Instant::now() + Duration::from_secs(1));
    assert_eq!(
        app.sidebar_model
            .source_control
            .as_ref()
            .unwrap()
            .progress_label(),
        Some("Refreshing…"),
        "the panel shows it is searching"
    );
    // The superseded deadline starts nothing; the settled one searches.
    drop(app.update_refresh(super::super::refresh_ui::Action::SourceReload(owed[0])));
    assert!(app.refresh_ui.source_cancel.is_none() || owed[0] == owed[1]);
    drop(app.update_refresh(super::super::refresh_ui::Action::SourceReload(owed[1])));
    assert!(
        app.refresh_ui.source_cancel.is_some(),
        "the device is searched"
    );
    // Its results stand without polling, until the window is returned to.
    let result = source_control_ui::folder_read(key.clone(), None, "to".into(), listing());
    drop(app.update(Message::DirectoryFilesLoaded {
        key: key.clone(),
        request: app.refresh_ui.source_generation,
        result,
    }));
    assert_eq!(app.refresh_ui.source_reload.due(), None);
    app.device_source_activity(true);
    let due = app
        .refresh_ui
        .source_reload
        .due()
        .expect("returning searches again");
    drop(app.update_refresh(super::super::refresh_ui::Action::SourceReload(due)));
    assert!(app.refresh_ui.source_cancel.is_some());
    // A search that lost the device says so rather than showing no
    // matches.
    drop(app.update(Message::DirectoryFilesLoaded {
        key: key.clone(),
        request: app.refresh_ui.source_generation,
        result: Err("Lost the connection to fw16 while listing this folder.".into()),
    }));
    let failed = app.sidebar_model.source_control.as_ref().unwrap();
    assert!(matches!(
        &failed.data_state,
        sidebar::SidebarDataState::Error(error) if error.contains("Lost the connection")
    ));
}

/// A device folder's links to folders open in the tree, and a search
/// lists them rather than walking through them.
#[test]
fn device_folder_listings_leave_out_git_and_follow_links_only_in_the_tree() {
    let entry = |name: &str, directory, symlink| crate::device_service::Entry {
        name: name.into(),
        directory,
        symlink,
    };
    let entries = || {
        vec![
            entry(".git", true, false),
            entry("docs", true, false),
            entry("linked", true, true),
            entry("notes.md", false, false),
        ]
    };
    let listed = |follow_links| {
        crate::device_folders::device_listing_files(Path::new("sub"), entries(), follow_links)
            .into_iter()
            .map(|file| (file.path, file.directory))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        listed(true),
        vec![
            (PathBuf::from("sub/docs"), true),
            (PathBuf::from("sub/linked"), true),
            (PathBuf::from("sub/notes.md"), false),
        ],
        "a link to a folder opens in the tree"
    );
    assert_eq!(
        listed(false),
        vec![
            (PathBuf::from("sub/docs"), true),
            (PathBuf::from("sub/linked"), false),
            (PathBuf::from("sub/notes.md"), false),
        ],
        "a search lists a link rather than walking through it"
    );
}

#[test]
fn remote_row_navigation_and_metadata_keep_daemon_paths() {
    const CHILD: &str = "CAGENTS_TEST_REMOTE_NAVIGATION";
    const TEST: &str =
        "app::device_ui::tests::remote_row_navigation_and_metadata_keep_daemon_paths";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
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
    crate::device::save(crate::device::Device {
        name: "navigation-test".into(),
        host: "build-host".into(),
        executable: "cagents".into(),
    })
    .unwrap();
    crate::device::select(Some("navigation-test")).unwrap();
    let mut app = super::super::tests::context_inspector_test_app(false);
    drop(app.update(Message::GitUi(git_ui::Action::Changed)));
    let editor = sidebar::SidebarEditor {
        id: "vscode".into(),
        name: "VS Code".into(),
        icon: "vscode".into(),
    };
    drop(
        app.update(Message::ProjectUi(project_ui::Action::EditorsLoaded(Ok(
            vec![crate::external_editor::Editor {
                choice: editor.clone(),
                executable: "/usr/bin/code".into(),
            }],
        )))),
    );
    assert_eq!(*app.sidebar_model.external_editors, [editor]);
    drop(app.update(Message::ProjectUi(project_ui::Action::Finished(Ok(())))));
    assert_eq!(
        last_notice(&app),
        None,
        "Background local completions must not warn in a device window"
    );
    drop(
        app.update(Message::ProjectUi(project_ui::Action::Finished(Err(
            "code exited".into(),
        )))),
    );
    assert_eq!(last_notice(&app), Some("Couldn't open that app."));
    let root = tempfile::tempdir().unwrap();
    let local_target = root.path().join("unrelated-local");
    std::fs::create_dir(&local_target).unwrap();
    let path = root.path().join("daemon-path");
    std::os::unix::fs::symlink(&local_target, &path).unwrap();
    let linked = root.path().join("daemon-linked");
    std::os::unix::fs::symlink(&local_target, &linked).unwrap();
    let project_id = ProjectId::new();
    // Even a metadata directory named .git need not be in the checkout.
    let repository = root.path().join("daemon-metadata/.git");
    *app.sidebar_model.projects = vec![SidebarProject::new(
        project_id,
        RepositoryId(project_id.as_uuid()),
        "Remote".into(),
        repository.clone(),
        Vec::new(),
        Vec::new(),
    )];
    let navigation = crate::device_service::Navigation {
        repository: repository.clone(),
        worktrees: vec![
            crate::device_service::NavigationWorktree {
                path: path.clone(),
                branch: Some("refs/heads/main".into()),
                ..Default::default()
            },
            crate::device_service::NavigationWorktree {
                path: linked.clone(),
                branch: Some("refs/heads/topic".into()),
                ..Default::default()
            },
        ],
    };
    let cached = crate::repository::stable_worktree_id(&path);
    app.sidebar_model.projects[0].worktrees = vec![SidebarWorktree::from_durable(
        cached,
        path.clone(),
        Some("main".into()),
    )]
    .into();
    drop(app.update(Message::Sidebar(SidebarAction::OpenWorktree {
        project_id,
        worktree_id: cached,
        path: path.clone(),
    })));
    assert!(app.durable.channels.is_empty());
    assert!(app.durable.active_channel.is_none());
    app.sidebar_model.projects[0].worktrees.clear();
    app.status = None;

    app.repository_load.generations.insert(project_id, 2);
    drop(app.device_project_loaded(project_id, 1, Ok(navigation.clone())));
    assert!(
        app.sidebar_model
            .project(project_id)
            .unwrap()
            .worktrees
            .is_empty()
    );
    let mut unlocated = navigation.clone();
    unlocated.worktrees[0].path = repository.clone();
    drop(app.device_project_loaded(project_id, 2, Ok(unlocated)));
    let project = app.sidebar_model.project(project_id).unwrap();
    assert_eq!(project.worktrees.len(), 1);
    assert!(!project.is_primary_worktree(&linked));

    app.repository_load.generations.insert(project_id, 3);
    drop(app.device_project_loaded(project_id, 3, Ok(navigation)));
    let project = app.sidebar_model.project(project_id).unwrap();
    assert_eq!(project.folder(), path);
    assert!(project.is_primary_worktree(&path));
    assert!(!project.is_primary_worktree(&linked));
    let worktree = project.worktrees[0].id;
    let linked_id = project.worktrees[1].id;
    let main_channel = app
        .create_channel(
            project_id,
            "Existing main channel".into(),
            crate::model::ChannelTitleSource::Manual,
            None,
        )
        .unwrap();
    drop(app.update(Message::Sidebar(SidebarAction::SelectRows {
        row: sidebar::SelectionRow::Worktree(project_id, worktree),
        intent: sidebar::SelectionIntent::Navigate,
    })));
    assert!(!app.device_ui.open);
    drop(app.update(Message::Sidebar(SidebarAction::OpenWorktree {
        project_id,
        worktree_id: worktree,
        path: path.clone(),
    })));
    assert!(!app.device_ui.open);
    // Source control reads the device's Git at the daemon's path, never
    // what that path resolves to on this computer.
    assert_eq!(
        app.sidebar_model
            .source_control
            .as_ref()
            .map(|source| &source.key.canonical_path),
        Some(&path)
    );
    assert_eq!(app.active_workspace.as_deref(), Some(path.as_path()));
    assert_ne!(app.active_workspace.as_ref(), Some(&local_target));
    assert_eq!(app.durable.active_channel, Some(main_channel));
    assert_eq!(app.durable.channels.len(), 1);
    for _ in 0..2 {
        drop(app.update(Message::Sidebar(SidebarAction::OpenWorktree {
            project_id,
            worktree_id: linked_id,
            path: linked.clone(),
        })));
        assert_eq!(app.active_workspace.as_deref(), Some(linked.as_path()));
        let channel = app
            .durable
            .channels
            .iter()
            .find(|channel| Some(channel.id) == app.durable.active_channel)
            .unwrap();
        assert_eq!(channel.checkout.as_deref(), Some(linked.as_path()));
        assert_eq!(app.durable.channels.len(), 2);
    }
    drop(app.update(Message::Sidebar(SidebarAction::OpenWorktree {
        project_id,
        worktree_id: worktree,
        path,
    })));
    assert_eq!(app.durable.active_channel, Some(main_channel));
    assert_eq!(app.durable.channels.len(), 2);
    drop(app.update(Message::Sidebar(SidebarAction::ClearRowSelection)));
    assert!(!app.device_ui.open);
    // A closed project's late RPC cannot leave a global in-flight fence
    // that suppresses catalog refresh for all surviving projects.
    let closed = ProjectId::new();
    let other = ProjectId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        other,
        RepositoryId(other.as_uuid()),
        "Other remote".into(),
        "/remote/other/.git".into(),
        Vec::new(),
        Vec::new(),
    ));
    app.refresh_ui
        .projects
        .insert(closed, CancellationToken::new());
    app.repository_load.generations.insert(closed, 2);
    drop(app.device_project_loaded(closed, 1, Err(ReadFailure::Failed("late reply".into()))));
    app.refresh_ui.focused = true;
    assert!(
        app.refresh_ui.projects.contains_key(&closed),
        "a late result must not erase a newer remote read's fence"
    );
    // Closing retires that generation. The scheduler ignores and prunes
    // its leftover marker before it chooses a surviving project.
    app.repository_load.generations.remove(&closed);
    app.refresh_ui.schedule_remote_started(project_id);
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Tick)));
    assert!(!app.refresh_ui.projects.contains_key(&closed));
    assert!(app.refresh_ui.projects.contains_key(&other));

    // Exercise the actual document-link entry point in the isolated remote process.
    let mut links = super::super::tests::context_inspector_test_app(false);
    let directory = PathBuf::from("/remote/chat-only-project");
    links.active_workspace = Some(directory.clone());
    drop(links.new_native_chat(Provider::Codex, Some(directory)));
    let chat = links.workspace.focused().unwrap();
    assert!(matches!(links.cards.get(&chat), Some(CardRuntime::Chat(_))));
    // A device file a link names opens in a pane that reads it on the
    // device, never in Device files.
    let device_pane = |app: &Cagents, directory: &str, file: &str| {
        app.cards.values().any(|runtime| {
            matches!(
                runtime,
                CardRuntime::Repository(runtime)
                    if runtime.files_on_device()
                        && runtime.descriptor.worktree == Path::new(directory)
                        && runtime.descriptor.selected_file.as_deref() == Some(Path::new(file))
            )
        })
    };
    // A link from a pane that is gone opens nothing.
    drop(links.open_document_link(Some(CardId::new()), "file:///remote/other.txt"));
    assert!(!device_pane(&links, "/remote", "other.txt"));
    drop(links.open_document_link(Some(chat), "file:///remote/other.txt"));
    assert!(device_pane(&links, "/remote", "other.txt"));
    drop(links.open_document_link(Some(chat), "src/main.rs:2:3"));
    assert!(device_pane(
        &links,
        "/remote/chat-only-project/src",
        "main.rs"
    ));
    assert!(!links.device_ui.open);
    assert!(links.device_ui.pending.is_none());
    // A folder linked as a file is opened from its pane.
    drop(links.open_document_link(Some(chat), "file:///remote/folder"));
    let folder = links
        .cards
        .iter()
        .find_map(|(card, runtime)| match runtime {
            CardRuntime::Repository(runtime)
                if runtime.descriptor.selected_file.as_deref() == Some(Path::new("folder")) =>
            {
                Some(*card)
            }
            _ => None,
        })
        .unwrap();
    // Whatever the dialog last showed, the folder's files are shown.
    links.device_ui.panel = Panel::Changes;
    drop(
        links.update(Message::Repository(RepositoryAction::OpenInDeviceFiles {
            card: folder,
            path: "/remote/folder".into(),
        })),
    );
    assert!(links.device_ui.open);
    assert_eq!(links.device_ui.path, "/remote/folder");
    assert_eq!(links.device_ui.panel, Panel::Files);
    // Searching text there isn't offered, and its shortcut says so.
    drop(links.search_files());
    assert!(
        links
            .status
            .as_ref()
            .is_some_and(|notice| notice.message.contains("can't be searched"))
    );

    let mut navigation = super::super::tests::context_inspector_test_app(false);
    drop(
        navigation.update(Message::Sidebar(SidebarAction::SearchChanged(
            "remote".into(),
        ))),
    );
    assert_eq!(navigation.sidebar_state.query(), "remote");
    assert!(!navigation.device_ui.open);
    drop(navigation.update(Message::Sidebar(SidebarAction::SetFilter(
        sidebar::SidebarFilter::Attention,
    ))));
    assert_eq!(
        navigation.sidebar_state.filter(),
        sidebar::SidebarFilter::Attention
    );
    assert!(!navigation.device_ui.open);
}

#[test]
fn separate_git_directory_device_project_uses_main_checkout_name() {
    use crate::device_service::{Navigation, NavigationWorktree};
    use crate::workspace_model::ModelEdit;

    let main = Path::new("/device/primary");
    let linked = Path::new("/device/topic");
    for key in ["/device/git-metadata", "/device/git-metadata/.git"] {
        let repository = PathBuf::from(key);
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.workspace_model.identity = uuid::Uuid::new_v4();
        let (publisher, requests) = workspace_model_sync::test_model_channel();
        app.workspace_model_tx = publisher;
        let id = ProjectId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            id,
            RepositoryId(id.as_uuid()),
            "git-metadata".into(),
            repository.clone(),
            Vec::new(),
            Vec::new(),
        ));
        let navigation = |primary: &Path| Navigation {
            repository: repository.clone(),
            worktrees: [primary, linked]
                .map(|path| NavigationWorktree {
                    path: path.to_owned(),
                    ..Default::default()
                })
                .into(),
        };

        app.repository_load.generations.insert(id, 2);
        drop(app.device_project_loaded(id, 1, Ok(navigation(main))));
        assert_eq!(app.sidebar_model.project(id).unwrap().name, "git-metadata");
        assert!(requests.try_recv().is_err());

        let held = key.ends_with("/.git");
        if held {
            app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));
        }
        drop(app.device_project_loaded(id, 2, Ok(navigation(main))));
        let project = app.sidebar_model.project(id).unwrap();
        assert_eq!(project.name, "primary");
        assert_eq!(project.repository, repository);
        assert!(project.is_primary_worktree(main));
        if held {
            assert!(requests.try_recv().is_err());
            app.set_workspace_reopening(None);
            drop(app.resume_workspace_project_writes());
        }
        assert_eq!(
            requests.try_recv().unwrap(),
            ModelEdit::OpenProject {
                repository: repository.clone(),
                name: "primary".into(),
                kind: ProjectKind::Git,
            }
        );

        app.repository_load.generations.insert(id, 3);
        drop(app.device_project_loaded(id, 3, Ok(navigation(main))));
        assert_eq!(app.sidebar_model.project(id).unwrap().name, "primary");
        assert!(requests.try_recv().is_err());

        let unresolved = crate::workspace_model::primary_checkout(&repository);
        drop(app.device_project_loaded(id, 3, Ok(navigation(unresolved))));
        assert_eq!(app.sidebar_model.project(id).unwrap().name, "primary");
        assert!(requests.try_recv().is_err());

        drop(app.update_device(Action::Path(linked.display().to_string())));
        drop(app.update_device(Action::OpenProject));
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Project {
                path: linked.to_owned(),
                key: repository.clone(),
                kind: ProjectKind::Git,
            }),
        }));
        assert_eq!(
            requests.try_recv().unwrap(),
            ModelEdit::OpenProject {
                repository,
                name: "primary".into(),
                kind: ProjectKind::Git,
            }
        );
    }
}

#[test]
fn device_checkout_reads_verify_saved_paths_and_fall_back_to_the_key() {
    use crate::device_service::{Navigation, NavigationWorktree};
    let metadata = Path::new("/device/metadata");
    let main = Path::new("/device/checkout");
    let linked = Path::new("/device/linked");
    let navigation = |key: &Path, primary: &Path| Navigation {
        repository: key.to_owned(),
        worktrees: [primary, linked]
            .map(|path| NavigationWorktree {
                path: path.to_owned(),
                ..Default::default()
            })
            .into(),
    };
    let saved = [linked.to_owned(), main.to_owned()];
    let read_paths = std::cell::RefCell::new(Vec::new());
    let restored = run(read_device_checkouts(metadata, None, &saved, |path| {
        let result = navigation(metadata, &path);
        read_paths.borrow_mut().push(path);
        std::future::ready(Ok(result))
    }))
    .unwrap();
    assert_eq!(restored, navigation(metadata, main));
    assert_eq!(*read_paths.borrow(), [metadata, main]);

    read_paths.borrow_mut().clear();
    let legacy = run(read_device_checkouts(metadata, Some(main), &[], |path| {
        let result = navigation(&path, metadata);
        read_paths.borrow_mut().push(path);
        std::future::ready(Ok(result))
    }))
    .unwrap();
    assert_eq!(legacy, navigation(metadata, metadata));
    assert_eq!(*read_paths.borrow(), [main, metadata]);
}

#[test]
fn picking_a_linked_checkout_does_not_replace_a_known_primary() {
    use crate::device_service::{Navigation, NavigationWorktree};
    let external = Path::new("/device/external");
    let metadata = external.join(".git");
    let linked = external.join("linked");
    let main = Path::new("/device/checkout");
    let navigation = |primary: &Path| Navigation {
        repository: metadata.clone(),
        worktrees: [primary, linked.as_path()]
            .map(|path| NavigationWorktree {
                path: path.to_owned(),
                ..Default::default()
            })
            .into(),
    };
    let read_paths = std::cell::RefCell::new(Vec::new());
    let result = run(read_device_checkouts(
        &metadata,
        Some(&linked),
        &[main.to_owned()],
        |path| {
            let primary = if path == linked { external } else { &path };
            let result = navigation(primary);
            read_paths.borrow_mut().push(path);
            std::future::ready(Ok(result))
        },
    ))
    .unwrap();
    assert_eq!(result, navigation(main));
    assert_eq!(*read_paths.borrow(), [linked.as_path(), main]);
}

#[test]
fn a_worktree_whose_folder_the_device_found_gone_offers_recreate() {
    const CHILD: &str = "CAGENTS_TEST_DEVICE_FOLDER_GONE";
    const TEST: &str =
        "app::device_ui::tests::a_worktree_whose_folder_the_device_found_gone_offers_recreate";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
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
    crate::device::save(crate::device::Device {
        name: "folder-gone-test".into(),
        host: "build-host".into(),
        executable: "cagents".into(),
    })
    .unwrap();
    crate::device::select(Some("folder-gone-test")).unwrap();
    let mut app = super::super::tests::context_inspector_test_app(false);
    let main = PathBuf::from("/srv/device-only/demo");
    let linked = main.join(".worktrees/reporting");
    let project_id = ProjectId::new();
    *app.sidebar_model.projects = vec![SidebarProject::new(
        project_id,
        RepositoryId(project_id.as_uuid()),
        "demo".into(),
        main.join(".git"),
        Vec::new(),
        Vec::new(),
    )];
    let channel = crate::model::ChannelId::new();
    Arc::make_mut(&mut app.durable)
        .channels
        .push(crate::model::ProjectChannel {
            title_source: crate::model::ChannelTitleSource::Manual,
            id: channel,
            project_id,
            title: "Reporting".into(),
            ordinal: 1,
            shared: true,
            cards: Vec::new(),
            focused: None,
            checkout: Some(linked.clone()),
        });
    let row = |path: &Path, branch: &str| crate::device_service::NavigationWorktree {
        path: path.to_path_buf(),
        branch: Some(format!("refs/heads/{branch}")),
        ..Default::default()
    };
    let load = |app: &mut Cagents, generation, reporting| {
        app.repository_load
            .generations
            .insert(project_id, generation);
        drop(app.device_project_loaded(
            project_id,
            generation,
            Ok(crate::device_service::Navigation {
                repository: main.join(".git"),
                worktrees: vec![row(&main, "main"), reporting],
            }),
        ));
    };
    let shown = |app: &Cagents| {
        app.sidebar_model
            .project(project_id)
            .unwrap()
            .worktrees
            .iter()
            .map(|worktree| worktree.path.clone())
            .collect::<Vec<_>>()
    };

    // Git's word alone, all an older device has, doesn't say that the folder
    // is gone.
    let mut unsure = row(&linked, "feat/reporting");
    unsure.prunable_reason = Some("gitdir file points to non-existent location".into());
    load(&mut app, 1, unsure);
    assert_eq!(shown(&app), [main.clone(), linked.clone()]);
    assert_eq!(app.missing_checkout(channel), None);

    // The device looked. This window never saw the branch the worktree was
    // on last, which Git's record names.
    let mut gone = row(&linked, "feat/charts");
    gone.mark_folder_gone();
    load(&mut app, 2, gone);
    assert_eq!(shown(&app), [main.clone()]);
    let missing = app.missing_checkout(channel).expect("missing");
    assert!(missing.recreatable());
    assert_eq!(missing.branch.as_deref(), Some("feat/charts"));
    assert!(
        app.durable.channels.iter().any(|kept| kept.id == channel),
        "the channel stays"
    );
    drop(app.update(Message::MissingCheckout(
        channel_ui::missing_checkout::Action::Recreate(channel),
    )));
    assert_eq!(
        app.device_ui.pending,
        Some(Operation::Git {
            root: main.clone(),
            operation: GitOperation::RecreateWorktree {
                repository: main.join(".git"),
                path: linked.clone(),
                branch: Some("feat/charts".into()),
            },
        })
    );

    // Its folder is back, by whatever means.
    load(&mut app, 3, row(&linked, "feat/charts"));
    assert_eq!(shown(&app), [main, linked]);
    assert_eq!(app.missing_checkout(channel), None);
}

#[test]
fn opening_a_project_replaces_the_previous_directory_listing_even_on_failure() {
    for succeeds in [true, false] {
        let mut app = loaded_file();
        app.workspace_model.identity = uuid::Uuid::new_v4();
        let (publisher, requests) = super::super::workspace_model_sync::test_model_channel();
        app.workspace_model_tx = publisher;
        drop(app.update_device(Action::DiscardChanges));
        app.device_ui.entries = vec![crate::device_service::Entry {
            name: "old-file".into(),
            directory: false,
            symlink: false,
        }];
        app.device_ui.output = "old Git output".into();
        drop(app.update_device(Action::Path("/remote/other".into())));
        drop(app.update_device(Action::OpenProject));
        drop(app.update_device(Action::Path("/remote/draft".into())));
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Project {
                path: "/remote/other".into(),
                key: "/remote/other/.git".into(),
                kind: ProjectKind::Git,
            }),
        }));
        let request = requests.try_recv_request().unwrap();
        assert!(matches!(
            &request.edit,
            crate::workspace_model::ModelEdit::OpenProject { repository, .. }
                if repository == Path::new("/remote/other/.git")
        ));
        assert!(request.reopen.is_none());
        accept_device_project_pick(&mut app, request);
        assert_eq!(app.device_ui.directory, Path::new("/remote/other"));
        assert_eq!(app.device_ui.path, "/remote/draft");
        assert!(app.device_ui.file.is_none());
        assert!(app.device_ui.entries.is_empty());
        assert!(app.device_ui.output.is_empty());
        assert!(
            matches!(&app.device_ui.pending, Some(Operation::List { path })
            if path == Path::new("/remote/other"))
        );
        let result = if succeeds {
            Ok(Reply::Directory {
                path: "/remote/other".into(),
                entries: vec![crate::device_service::Entry {
                    name: "new-file".into(),
                    directory: false,
                    symlink: false,
                }],
            })
        } else {
            Err("Cannot list the selected project".into())
        };
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result,
        }));
        assert_eq!(app.device_ui.path, "/remote/draft");
        if succeeds {
            assert_eq!(app.device_ui.entries[0].name, "new-file");
        } else {
            assert!(app.device_ui.entries.is_empty());
            assert!(
                app.device_ui
                    .notice
                    .as_deref()
                    .unwrap()
                    .contains("Cannot list")
            );
        }
    }
}

#[test]
fn browsing_while_opening_a_project_runs_after_discovery() {
    for outcome in ["opened", "not a project", "closed while discovering"] {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.workspace_model.identity = uuid::Uuid::new_v4();
        let (publisher, requests) = super::super::workspace_model_sync::test_model_channel();
        app.workspace_model_tx = publisher;
        app.device_ui.open = true;
        drop(app.update_device(Action::Path("/remote/project".into())));
        drop(app.update_device(Action::OpenProject));
        let generation = app.device_ui.generation;
        assert!(app.device_ui.can_browse());
        drop(app.update_device(Action::Path("/remote/queued".into())));
        drop(app.update_device(Action::Browse));
        assert_eq!(app.device_ui.generation, generation);

        if outcome == "closed while discovering" {
            app.workspace_model
                .closed_projects
                .push("/remote/project/.git".into());
        }
        let result = if outcome != "not a project" {
            Ok(Reply::Project {
                path: "/remote/project".into(),
                key: "/remote/project/.git".into(),
                kind: ProjectKind::Git,
            })
        } else {
            Err("Not a project folder".into())
        };
        drop(app.update_device(Action::Loaded { generation, result }));
        if outcome == "opened" {
            let request = requests.try_recv_request().unwrap();
            assert!(matches!(
                &request.edit,
                crate::workspace_model::ModelEdit::OpenProject { repository, .. }
                    if repository == Path::new("/remote/project/.git")
            ));
            assert!(request.reopen.is_none());
            accept_device_project_pick(&mut app, request);
            assert_eq!(
                app.active_workspace.as_deref(),
                Some(Path::new("/remote/project"))
            );
        } else {
            assert!(requests.try_recv_request().is_err());
            assert!(app.active_workspace.is_none());
            let notice = if outcome == "not a project" {
                "Not a project folder"
            } else {
                "Could not open the project. Try opening it again."
            };
            assert_eq!(app.device_ui.notice.as_deref(), Some(notice));
        }
        assert!(
            matches!(&app.device_ui.pending, Some(Operation::List { path })
            if path == Path::new("/remote/queued"))
        );
        assert_eq!(app.device_ui.path, "/remote/queued");
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Directory {
                path: "/remote/queued".into(),
                entries: Vec::new(),
            }),
        }));
        assert_eq!(app.device_ui.directory, Path::new("/remote/queued"));
        assert!(!app.device_ui.busy);
    }
}

#[test]
fn a_peer_close_answers_only_the_device_project_selection_it_overtook() {
    for choosing in [false, true] {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (publisher, requests) = workspace_model_sync::test_model_channel();
        app.workspace_model_tx = publisher;
        let registry = uuid::Uuid::new_v4();
        app.workspace_model.identity = registry;
        app.device_ui.open = true;
        app.device_ui.choosing = choosing;
        app.device_ui.directory = "/remote/home".into();
        app.device_ui.entries.push(crate::device_service::Entry {
            name: "old listing".into(),
            directory: false,
            symlink: false,
        });
        let open = |app: &mut Cagents, path: &str| {
            drop(app.update_device(Action::Path(path.into())));
            drop(app.update_device(Action::OpenProject));
            drop(app.update_device(Action::Loaded {
                generation: app.device_ui.generation,
                result: Ok(Reply::Project {
                    path: path.into(),
                    key: Path::new(path).join(".git"),
                    kind: ProjectKind::Git,
                }),
            }));
            requests.try_recv_request().unwrap()
        };
        let original = open(&mut app, "/remote/project");
        let pick = original.device_project_pick.as_ref().unwrap().clone();
        assert!(app.device_ui.open && app.device_ui.busy);
        assert!(app.device_ui.entering.is_none());
        if !choosing {
            drop(app.update_device(Action::Path("/remote/independent".into())));
            drop(app.update_device(Action::Browse));
        }

        // The daemon sends a committed receipt, with an absent row for
        // the open overtaken by the peer. No observer notification has arrived.
        publish_device_project_result(
            &mut app,
            original,
            EditEffects {
                removed_projects: vec![pick.repository.clone()],
                ..Default::default()
            },
        );
        assert!(app.device_ui.open);
        assert_eq!(app.device_ui.choosing, choosing);
        assert!(app.device_ui.entering.is_none());
        assert_eq!(app.device_ui.directory, Path::new("/remote/home"));
        assert_eq!(app.device_ui.entries[0].name, "old listing");
        assert_eq!(
            app.device_ui.notice.as_deref(),
            Some("The project closed while it was opening. Open it again.")
        );
        if !choosing {
            assert!(
                matches!(app.device_ui.pending, Some(Operation::List { ref path }) if path == Path::new("/remote/independent"))
            );
            drop(app.update_device(Action::Loaded {
                generation: app.device_ui.generation,
                result: Ok(Reply::Directory {
                    path: "/remote/independent".into(),
                    entries: vec![],
                }),
            }));
            assert_eq!(app.device_ui.directory, Path::new("/remote/independent"));
        }

        let replacement = open(&mut app, "/remote/project");
        assert!(!Arc::ptr_eq(
            replacement.device_project_pick.as_ref().unwrap(),
            &pick
        ));
        drop(app.update(Message::WorkspaceModelObserved(Box::new(
            ModelUpdate::DeviceProjectPicked {
                pick,
                registry,
                result: Err("Late receipt for the first selection".into()),
            },
        ))));
        assert!(app.device_ui.open && app.device_ui.busy);
        assert!(app.device_ui.notice.is_none());
        accept_device_project_pick(&mut app, replacement);
        assert_eq!(app.device_ui.directory, Path::new("/remote/project"));
        assert_eq!(app.device_ui.open, !choosing);
    }
}

#[test]
fn a_device_discovery_cannot_open_its_result_in_a_replacement_registry() {
    for choosing in [false, true] {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (publisher, requests) = workspace_model_sync::test_model_channel();
        app.workspace_model_tx = publisher;
        app.workspace_model.identity = uuid::Uuid::new_v4();
        app.device_ui.open = true;
        app.device_ui.choosing = choosing;
        app.device_ui.directory = "/remote/home".into();
        drop(app.update_device(Action::Path("/remote/project".into())));
        drop(app.update_device(Action::OpenProject));
        let generation = app.device_ui.generation;

        if !choosing {
            drop(app.update_device(Action::Path("/remote/queued".into())));
            drop(app.update_device(Action::Browse));
        }
        app.workspace_model.identity = uuid::Uuid::new_v4();
        drop(app.update_device(Action::Loaded {
            generation,
            result: Ok(Reply::Project {
                path: "/remote/project".into(),
                key: "/remote/project/.git".into(),
                kind: ProjectKind::Git,
            }),
        }));
        assert!(requests.try_recv_request().is_err());
        assert!(app.device_ui.open);
        assert!(app.device_ui.entering.is_none());
        assert_eq!(app.device_ui.choosing, choosing);
        assert_eq!(
            app.device_ui.notice.as_deref(),
            Some("Your projects changed meanwhile. Open the project again.")
        );
        if choosing {
            assert_eq!(app.device_ui.path, "/remote/project");
            assert!(!app.device_ui.busy);
        } else {
            assert!(matches!(
                app.device_ui.pending,
                Some(Operation::List { ref path }) if path == Path::new("/remote/queued")
            ));
        }
    }
}

#[test]
fn git_uses_the_browsed_directory_while_the_address_is_a_draft() {
    let mut app = loaded_file();
    drop(app.update_device(Action::Path("/remote/other-checkout".into())));
    drop(app.update_device(Action::Git(GitOperation::Commit {
        message: "change".into(),
    })));
    assert!(
        matches!(&app.device_ui.pending, Some(Operation::Git { root, .. })
        if root == Path::new("/remote/project"))
    );
    assert_eq!(app.device_ui.directory, Path::new("/remote/project"));
    assert_eq!(app.device_ui.content.text(), "unsaved draft");
}

#[test]
fn linked_file_browses_its_parent_then_reads_and_positions_the_file() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    drop(app.update_device(Action::OpenFile {
        path: "/remote/project/src/main.rs".into(),
        fragment: Some("L2:3".into()),
    }));
    assert!(app.device_ui.open);
    assert!(
        matches!(&app.device_ui.pending, Some(Operation::List { path })
        if path == Path::new("/remote/project/src"))
    );
    drop(app.update_device(Action::Loaded {
        generation: app.device_ui.generation,
        result: Ok(Reply::Directory {
            path: "/remote/project/src".into(),
            entries: vec![],
        }),
    }));
    assert!(
        matches!(&app.device_ui.pending, Some(Operation::Read { root, path })
        if root == Path::new("/remote/project/src") && path == Path::new("main.rs"))
    );
    assert_eq!(
        app.device_ui.linked_file.as_deref(),
        Some(Path::new("main.rs")),
        "The link keeps focus intent until its read succeeds"
    );
    drop(app.update_device(Action::Loaded {
        generation: app.device_ui.generation,
        result: Ok(Reply::Text("first\nsecond\nthird".into())),
    }));
    assert_eq!(app.device_ui.file.as_deref(), Some(Path::new("main.rs")));
    assert_eq!(
        app.device_ui.content.cursor().position,
        text_editor::Position { line: 1, column: 2 }
    );
    assert!(app.device_ui.linked_file.is_none());
    assert!(app.device_ui.linked_fragment.is_none());
    assert!(!app.device_ui.dirty());
}

#[test]
fn a_refused_link_read_scrolls_the_new_directory_to_the_top() {
    use iced::futures::{FutureExt, StreamExt};
    use iced::runtime::{Action as RuntimeAction, task};

    let mut app = super::super::tests::context_inspector_test_app(false);
    app.device_ui.open = true;
    let entries = file_list_entries();
    app.device_ui
        .replace_file_entries("/remote/old".into(), entries.clone());
    let offset = file_rows().top(300);
    drop(app.update_device(Action::FilesScrolled {
        offset,
        height: 680.0,
    }));
    drop(app.update_device(Action::OpenFile {
        path: "/remote/deleting/file-0.txt".into(),
        fragment: Some("L2".into()),
    }));
    app.project_ui.begin_deleting("/remote/deleting".into());

    let mut renderer = super::super::tests::headless_renderer();
    let size = iced::Size::new(1200.0, 850.0);
    let mut ui = UserInterface::build(
        app.device_file_list(false),
        size,
        Cache::new(),
        &mut renderer,
    );
    ui.operate(
        &renderer,
        &mut operation::scrollable::scroll_to(
            widget::Id::new(FILE_LIST_SCROLL),
            iced::widget::scrollable::AbsoluteOffset {
                x: None,
                y: Some(offset),
            },
        ),
    );
    let cache = ui.into_cache();
    let effect = app.update_device(Action::Loaded {
        generation: app.device_ui.generation,
        result: Ok(Reply::Directory {
            path: "/remote/deleting".into(),
            entries,
        }),
    });
    assert_eq!(app.device_ui.directory, Path::new("/remote/deleting"));
    assert!(app.device_ui.pending.is_none());
    assert!(app.device_ui.linked_file.is_none());
    assert!(app.device_ui.linked_fragment.is_none());
    assert!(app.status.is_some());
    assert_eq!(app.device_ui.file_list.scroll.current(), 0.0);

    let mut ui = UserInterface::build(app.device_file_list(false), size, cache, &mut renderer);
    let mut before = MountedFileList::default();
    ui.operate(&renderer, &mut before);
    assert_eq!(before.offset, Some(offset));
    let mut effects = task::into_stream(effect).expect("reset the mounted scrollable");
    let Some(RuntimeAction::Widget(mut scroll)) = effects.next().now_or_never().flatten() else {
        panic!("the directory reply must emit a scroll operation");
    };
    ui.operate(&renderer, scroll.as_mut());
    let mut after = MountedFileList::default();
    ui.operate(&renderer, &mut after);
    assert_eq!(after.offset, Some(0.0));
}

#[test]
fn browsing_away_while_a_link_loads_drops_the_linked_file_read() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    drop(app.update_device(Action::OpenFile {
        path: "/remote/project/src/main.rs".into(),
        fragment: Some("L2:3".into()),
    }));
    drop(app.update_device(Action::Path("/remote/other".into())));
    drop(app.update_device(Action::Browse));
    for path in ["/remote/project/src", "/remote/other"] {
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Directory {
                path: path.into(),
                entries: Vec::new(),
            }),
        }));
    }
    assert_eq!(app.device_ui.directory, Path::new("/remote/other"));
    assert!(!app.device_ui.busy);
    assert!(app.device_ui.linked_file.is_none());
    assert!(app.device_ui.linked_fragment.is_none());
}

#[test]
fn linked_image_reads_the_exact_device_file_without_listing_its_parent() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let path = PathBuf::from("/remote/worktree/docs/界 #% literal-*.PNG");
    let task = app.update_device(Action::OpenFile {
        path: path.clone(),
        fragment: None,
    });
    assert!(app.device_ui.open && app.device_ui.busy && app.device_ui.can_close());
    assert!(
        matches!(&app.device_ui.pending, Some(Operation::ReadImage { root, path: sent })
        if root == Path::new("/") && *sent == path)
    );
    assert_eq!(app.device_ui.image.as_ref().unwrap().path, path);
    assert!(app.device_ui.linked_file.is_none());
    let handle = iced::widget::image::Handle::from_rgba(1, 1, vec![3, 240, 3, 255]);
    drop(app.update_device(Action::ImageLoaded {
        generation: app.device_ui.generation,
        result: Ok(handle),
    }));
    assert!(!app.device_ui.open && !app.device_ui.busy);
    assert!(app.device_ui.pending.is_none() && app.device_ui.image.is_none());
    assert!(app.chat_ui.image_dialog.is_some());
    assert!(
        app.device_ui.file.is_none(),
        "an image never becomes editable text"
    );
    drop(task);
}

/// An image chosen from the Files list closes back into that list, with
/// the keyboard on the file it was chosen from (#7284).
#[test]
fn closing_a_listed_image_returns_to_its_row() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.device_ui.open = true;
    let image_index = 10_000;
    let mut entries: Vec<_> = (0..20_000)
        .map(|index| crate::device_service::Entry {
            name: format!("notes-{index:05}.md"),
            directory: false,
            symlink: false,
        })
        .collect();
    entries[image_index].name = "chart.png".into();
    app.device_ui
        .replace_file_entries("/remote/docs".into(), entries);
    drop(app.update_device(Action::Read("chart.png".into())));
    drop(app.update_device(Action::ImageLoaded {
        generation: app.device_ui.generation,
        result: Ok(iced::widget::image::Handle::from_rgba(
            1,
            1,
            vec![0, 0, 0, 255],
        )),
    }));
    assert!(!app.device_ui.open && app.chat_ui.image_dialog.is_some());

    // Escape as the window delivers it: the dialog answers it first,
    // then the same key reaches the window, which must leave the Files
    // dialog it closed back to open.
    let escape = crate::app::dialog_ui::tests::key_press(iced::keyboard::key::Named::Escape);
    let messages = {
        use iced::advanced::clipboard;
        use iced::runtime::{UserInterface, user_interface::Cache};
        let mut renderer = super::super::tests::headless_renderer();
        let element = app.chat_ui.image_dialog.as_ref().unwrap().dialog_view();
        let mut ui = UserInterface::build(
            element,
            iced::Size::new(1200.0, 800.0),
            Cache::new(),
            &mut renderer,
        );
        let mut messages = Vec::new();
        let _ = ui.update(
            &[iced::Event::Keyboard(escape.clone())],
            iced::mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        messages
    };
    assert!(!messages.is_empty(), "the dialog answers its Escape");
    let task = iced::Task::batch(messages.into_iter().map(|message| app.update(message)));
    drop(app.update(Message::KeyEvent {
        event: escape,
        captured: true,
    }));
    assert!(app.chat_ui.image_dialog.is_none() && app.device_ui.open);
    assert!(
        app.device_ui.file_list.built(20_000).contains(&image_index),
        "the image row is mounted before the focus task runs"
    );
    assert_eq!(
        super::super::tests::task_focuses(task, &entry_id("chart.png")),
        (true, false)
    );
    // The row it names is the one drawn for that file.
    let size = iced::Size::new(1200.0, 800.0);
    let mut view = app.device_file_list(false);
    let renderer = super::super::tests::headless_renderer();
    let mut tree = iced::advanced::widget::Tree::new(view.as_widget());
    let node = view.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &iced::advanced::layout::Limits::new(iced::Size::ZERO, size),
    );
    let mut ids = Vec::new();
    struct Ids<'a>(&'a mut Vec<widget::Id>);
    impl iced::advanced::widget::Operation for Ids<'_> {
        fn traverse(
            &mut self,
            operate: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation),
        ) {
            operate(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            _bounds: iced::Rectangle,
            _state: &mut dyn iced::advanced::widget::operation::Focusable,
        ) {
            self.0.extend(id.cloned());
        }
    }
    view.as_widget_mut().operate(
        &mut tree,
        iced::advanced::Layout::new(&node),
        &renderer,
        &mut Ids(&mut ids),
    );
    assert!(ids.contains(&entry_id("chart.png")), "{ids:?}");
    assert!(ids.len() < 100, "mounted {} file rows", ids.len());
}

#[test]
fn cancelled_device_image_cannot_reopen_or_replace_a_newer_request() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let old = app.update_device(Action::OpenFile {
        path: "/remote/old.png".into(),
        fragment: None,
    });
    let old_generation = app.device_ui.generation;
    let aborted = app.device_ui.image.as_ref().unwrap().task.clone();
    drop(app.update_device(Action::Close));
    assert!(
        aborted.is_aborted(),
        "cancellation also removes queued work from the image workers"
    );
    assert!(!app.device_ui.open && !app.device_ui.busy);
    assert!(app.device_ui.pending.is_none() && app.device_ui.image.is_none());
    let handle = || iced::widget::image::Handle::from_rgba(1, 1, vec![3, 240, 3, 255]);
    drop(app.update_device(Action::ImageLoaded {
        generation: old_generation,
        result: Ok(handle()),
    }));
    assert!(app.chat_ui.image_dialog.is_none());
    let new = app.update_device(Action::OpenFile {
        path: "/remote/new.png".into(),
        fragment: None,
    });
    let new_generation = app.device_ui.generation;
    drop(app.update_device(Action::ImageLoaded {
        generation: old_generation,
        result: Err("old failure".into()),
    }));
    assert!(app.device_ui.busy && app.device_ui.notice.is_none());
    assert_eq!(
        app.device_ui.image.as_ref().unwrap().path,
        Path::new("/remote/new.png")
    );
    drop(app.update_device(Action::ImageLoaded {
        generation: new_generation,
        result: Err("Cannot preview /remote/new.png on FW16: missing".into()),
    }));
    assert!(!app.device_ui.busy && app.device_ui.open && app.device_ui.can_close());
    assert!(
        app.device_ui
            .notice
            .as_deref()
            .unwrap()
            .contains("/remote/new.png on FW16")
    );
    assert!(app.chat_ui.image_dialog.is_none());
    drop((old, new));
}

#[test]
fn browsing_an_image_uses_its_device_directory_and_the_same_read_only_gallery() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.device_ui.directory = "/remote/selected-worktree/docs".into();
    let task = app.update_device(Action::Read("image #%.png".into()));
    assert!(
        matches!(&app.device_ui.pending, Some(Operation::ReadImage { path, .. })
        if path == Path::new("/remote/selected-worktree/docs/image #%.png"))
    );
    assert!(app.device_ui.file.is_none());
    drop(app.update_device(Action::Close));
    drop(task);
}

#[test]
fn closing_device_tools_discards_late_file_and_project_reads() {
    for action in [
        Action::Read("/remote/old-project/notes.md".into()),
        Action::OpenProject,
    ] {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.device_ui.open = true;
        app.device_ui.directory = "/remote/old-project".into();
        app.device_ui.path = "/remote/old-project".into();
        drop(app.update_device(action));
        assert!(matches!(
            &app.device_ui.pending,
            Some(Operation::Read { path, .. } | Operation::Discover { path })
                if path.starts_with("/remote/old-project")
        ));
        assert!(app.device_ui.busy && app.device_ui.can_close());
        let abandoned = app.device_ui.generation;
        drop(app.update_device(Action::Close));
        assert!(!app.device_ui.open && !app.device_ui.busy);
        assert!(app.device_ui.pending.is_none());

        drop(app.update_device(Action::OpenAt("/remote/new-project".into())));
        let current = app.device_ui.generation;
        assert_ne!(current, abandoned);
        assert!(matches!(
            &app.device_ui.pending,
            Some(Operation::List { path }) if path == Path::new("/remote/new-project")
        ));
        drop(app.update_device(Action::Loaded {
            generation: abandoned,
            result: Err("abandoned read failed".into()),
        }));
        assert!(app.device_ui.open && app.device_ui.busy);
        assert_eq!(app.device_ui.generation, current);
        assert!(app.device_ui.notice.is_none());
    }
}

#[test]
fn linked_image_preserves_unsaved_device_text_and_busy_operation_guards() {
    let mut app = loaded_file();
    let generation = app.device_ui.generation;
    drop(app.update_device(Action::OpenFile {
        path: "/remote/image.png".into(),
        fragment: None,
    }));
    assert!(app.device_ui.dirty() && app.device_ui.image.is_none());
    assert_eq!(app.device_ui.content.text(), "unsaved draft");
    assert_eq!(app.device_ui.generation, generation);
    assert!(
        app.device_ui
            .notice
            .as_deref()
            .unwrap()
            .contains("Unsaved changes")
    );

    drop(app.update_device(Action::DiscardChanges));
    drop(app.update_device(Action::Git(GitOperation::Status)));
    let generation = app.device_ui.generation;
    drop(app.update_device(Action::OpenFile {
        path: "/remote/image.png".into(),
        fragment: None,
    }));
    assert_eq!(app.device_ui.generation, generation);
    assert!(app.device_ui.image.is_none());
    assert!(matches!(app.device_ui.pending, Some(Operation::Git { .. })));
    assert!(!app.device_ui.can_close());
    drop(app.update_device(Action::Close));
    assert!(
        app.device_ui.busy,
        "Git work cannot be cancelled using the image path"
    );
    // A listing is only a read, so closing abandons it.
    drop(app.update_device(Action::Loaded {
        generation,
        result: Ok(Reply::Text(String::new())),
    }));
    drop(app.update_device(Action::Browse));
    assert!(app.device_ui.busy && app.device_ui.can_close());
    drop(app.update_device(Action::Close));
    assert!(!app.device_ui.busy && !app.device_ui.open);
    // A linked file abandoned while its folder lists isn't read later,
    // into whatever folder the dialog lists next.
    drop(app.update_device(Action::OpenFile {
        path: "/remote/notes.md".into(),
        fragment: None,
    }));
    assert!(matches!(
        app.device_ui.pending,
        Some(Operation::List { .. })
    ));
    drop(app.update_device(Action::Close));
    assert!(!app.device_ui.open);
    drop(app.update_device(Action::Open));
    drop(app.update_device(Action::Loaded {
        generation: app.device_ui.generation,
        result: Ok(Reply::Directory {
            path: "/elsewhere".into(),
            entries: Vec::new(),
        }),
    }));
    assert!(
        app.device_ui.pending.is_none(),
        "{:?}",
        app.device_ui.pending
    );
    assert!(app.device_ui.notice.is_none());
}

#[test]
fn remote_sidebar_actions_run_use_their_device_equivalent_or_say_why() {
    let project_id = ProjectId::new();
    let worktree_id = crate::model::WorktreeId::new();
    let on = |worktree_id, command| SidebarAction::ProjectCommand {
        project_id,
        worktree_id,
        command,
    };
    let command = |command| on(Some(worktree_id), command);
    let channel = crate::model::ChannelId::new();
    let url = Url::parse("https://github.com/example/demo/pull/7").unwrap();
    for action in [
        SidebarAction::SearchChanged("project".into()),
        SidebarAction::SetFilter(sidebar::SidebarFilter::Attention),
        SidebarAction::HideReadAttention,
        SidebarAction::Resize { width: 300.0 },
        SidebarAction::ReorderMember {
            project: project_id,
            source: sidebar::SelectionRow::Channel(channel),
            before: None,
        },
        SidebarAction::ReorderProject {
            project: project_id,
            before: None,
        },
        SidebarAction::OpenRepositoryPicker,
        SidebarAction::NewChannel { project_id },
        SidebarAction::NewChannelChat(channel),
        SidebarAction::NewChannelTerminal(channel),
        SidebarAction::RenameChannel(channel),
        SidebarAction::MarkChannelRead(channel),
        SidebarAction::DeleteChannel {
            channel_id: channel,
        },
        SidebarAction::DeleteRow(sidebar::SelectionRow::Channel(channel)),
        SidebarAction::DeleteRow(sidebar::SelectionRow::Project(project_id)),
        on(None, sidebar::ProjectCommand::Remove),
        command(sidebar::ProjectCommand::NewChannel),
        command(sidebar::ProjectCommand::NewTerminal),
        command(sidebar::ProjectCommand::CopyPath),
        command(sidebar::ProjectCommand::CopyBranch),
        command(sidebar::ProjectCommand::ResetSidebarOrder),
        on(None, sidebar::ProjectCommand::PullRequests),
        command(sidebar::ProjectCommand::Steward(
            crate::candidates::steward::Mode::Soft,
        )),
    ] {
        assert_eq!(sidebar_route(&action), None, "{action:?}");
    }
    for worktree_id in [Some(worktree_id), None] {
        assert_eq!(
            sidebar_route(&on(worktree_id, sidebar::ProjectCommand::Reveal)),
            Some(SidebarRoute::BrowseOnDevice {
                project_id,
                worktree_id,
            })
        );
    }
    // Creating one asks in this window's dialog and runs on the device; its
    // row here cancels, edits or retries it.
    for action in [
        command(sidebar::ProjectCommand::NewWorktree),
        command(sidebar::ProjectCommand::NewWorktreeFromBranch),
        SidebarAction::NewWorktree {
            project_id,
            repository: "/srv/demo/.git".into(),
        },
        SidebarAction::CancelWorktreeOperation(crate::model::OperationId::new()),
        SidebarAction::EditWorktreeOperation(crate::model::OperationId::new()),
        SidebarAction::RetryWorktreeOperation(crate::model::OperationId::new()),
    ] {
        assert_eq!(sidebar_route(&action), None, "{action:?}");
    }
    // Deletion runs through the local confirmation, by the device's Git.
    for action in [
        command(sidebar::ProjectCommand::Delete),
        SidebarAction::DeleteRow(sidebar::SelectionRow::Worktree(project_id, worktree_id)),
        SidebarAction::DeleteSelectedRows,
        SidebarAction::RetryWorktreeDeletion {
            project_id,
            worktree_id,
        },
        SidebarAction::DismissWorktreeDeletion {
            project_id,
            worktree_id,
        },
    ] {
        assert_eq!(sidebar_route(&action), None, "{action:?}");
    }
    // A pull request opens in this window's review, which reads it with
    // the device's gh and Git, as a local window's does with its own.
    for action in [
        SidebarAction::OpenPullRequest {
            project_id,
            number: 7,
            url: url.clone(),
        },
        SidebarAction::BrowsePullRequests { project_id },
    ] {
        assert_eq!(sidebar_route(&action), None, "{action:?}");
    }
    assert_eq!(
        sidebar_route(&command(sidebar::ProjectCommand::PullRequest)),
        Some(SidebarRoute::PullRequest {
            project_id,
            worktree_id: Some(worktree_id),
        })
    );
    let key = sidebar::ActiveWorktreeKey {
        project_id,
        worktree_id,
        canonical_path: "/srv/demo".into(),
    };
    // Changes asks the device's Git as a local panel asks this computer's.
    for action in [
        SidebarAction::RefreshWorktree { key: key.clone() },
        SidebarAction::OpenChange {
            key: key.clone(),
            path: crate::repository::RepoPath::parse("src/main.rs").unwrap(),
            area: crate::repository::ChangeArea::Unstaged,
        },
        SidebarAction::Stage {
            key: key.clone(),
            selection: Vec::new(),
        },
    ] {
        assert_eq!(sidebar_route(&action), None, "{action:?}");
    }
    // So does Files, whose rows open through the device.
    for action in [
        SidebarAction::ToggleFilesFilter { key: key.clone() },
        SidebarAction::ToggleDirectory {
            key: key.clone(),
            path: crate::repository::RepoPath::parse("src").unwrap(),
        },
        SidebarAction::OpenFile {
            key: key.clone(),
            path: crate::repository::RepoPath::parse("src/main.rs").unwrap(),
        },
        SidebarAction::FileCommand {
            key: key.clone(),
            path: crate::repository::RepoPath::parse("src/main.rs").unwrap(),
            command: sidebar::FileCommand::RevealInFileManager,
        },
    ] {
        assert_eq!(sidebar_route(&action), None, "{action:?}");
    }
    for action in [
        SidebarAction::DismissWorktreeOperation(crate::model::OperationId::new()),
        SidebarAction::CancelDiscard,
        SidebarAction::CancelGitConfirmation,
        SidebarAction::CancelPublish { key: key.clone() },
    ] {
        assert_eq!(sidebar_route(&action), None, "{action:?}");
    }
    // GitHub opens here at the repository the device's gh named, and the
    // device's gh creates a pull request from this window's dialog.
    assert_eq!(
        sidebar_route(&command(sidebar::ProjectCommand::RepositoryUrl)),
        Some(SidebarRoute::GitHub { project_id })
    );
    assert_eq!(
        sidebar_route(&SidebarAction::CreatePullRequest {
            project_id,
            worktree: Some("/srv/demo".into()),
        }),
        None
    );
}

/// A device window keeps a pull request pane on screen current as a
/// local window does: on the cadence's tick and at once on a return to
/// the window, through the same pacing.
#[test]
fn a_device_windows_pull_request_pane_keeps_current() {
    const CHILD: &str = "CAGENTS_TEST_DEVICE_PULL_REQUEST_FRESHNESS";
    const TEST: &str = "app::device_ui::tests::a_device_windows_pull_request_pane_keeps_current";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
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
    crate::device::save(crate::device::Device {
        name: "freshness-test".into(),
        host: "build-host".into(),
        executable: "cagents".into(),
    })
    .unwrap();
    crate::device::select(Some("freshness-test")).unwrap();
    assert!(crate::device::is_remote());
    let (mut app, _) = super::super::tests::pull_request_test_app(&[]);
    let window = iced::window::Id::RESERVED;
    app.core.set_main_window_id(Some(window));
    app.active_workspace = Some("/repo".into());
    let (browser, _) = app.add_pull_requests_card("/repo".into());
    app.workspace.resize_viewport(2400.0);
    app.workspace.native_scroll(0.0, 2400.0);
    assert_eq!(
        app.workspace.visibility(browser),
        Some(crate::workspace::VisibilityClass::Visible)
    );
    let make_due = |app: &mut Cagents| {
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&browser) else {
            panic!("PR browser")
        };
        crate::pull_request_review::test_support::ready_due_browser(&mut pane.review);
    };
    let refreshing = |app: &Cagents| {
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&browser) else {
            panic!("PR browser")
        };
        pane.review.browser_is_refreshing()
    };
    let focus = |app: &mut Cagents, focused| {
        drop(app.update(Message::RefreshUi(
            super::super::refresh_ui::Action::Focused(window, focused),
        )));
    };

    focus(&mut app, true);
    make_due(&mut app);
    drop(app.update_refresh(super::super::refresh_ui::Action::Tick));
    assert!(refreshing(&app), "the tick reads a due list");

    focus(&mut app, false);
    make_due(&mut app);
    assert!(!refreshing(&app));
    focus(&mut app, true);
    assert!(refreshing(&app), "a return to the window reads it at once");

    // So does a review open in the pane.
    let review_refreshing = |app: &Cagents| {
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&browser) else {
            panic!("PR review")
        };
        pane.review.review_is_refreshing()
    };
    let make_review_due = |app: &mut Cagents| {
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&browser) else {
            panic!("PR review")
        };
        crate::pull_request_review::test_support::ready_due_review(
            &mut pane.review,
            crate::pull_request_review::test_support::target(41),
        );
    };
    make_review_due(&mut app);
    drop(app.update_refresh(super::super::refresh_ui::Action::Tick));
    assert!(review_refreshing(&app), "the tick reads a due review");
    focus(&mut app, false);
    make_review_due(&mut app);
    assert!(!review_refreshing(&app));
    focus(&mut app, true);
    assert!(
        review_refreshing(&app),
        "a return to the window reads a stale review at once"
    );
}

/// A device window's pull request pane, opened or restored, reviews in
/// place with the device's gh and Git: its file reads reach it, and
/// Check out prepares and opens the worktree on the device.
#[test]
fn a_device_window_reviews_pull_requests_in_its_pane() {
    const CHILD: &str = "CAGENTS_TEST_DEVICE_REVIEW";
    const TEST: &str = "app::device_ui::tests::a_device_window_reviews_pull_requests_in_its_pane";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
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
    crate::device::save(crate::device::Device {
        name: "review-test".into(),
        host: "build-host".into(),
        executable: "cagents".into(),
    })
    .unwrap();
    crate::device::select(Some("review-test")).unwrap();
    let mut app = super::super::tests::context_inspector_test_app(false);
    // A path that exists only on the device.
    let repository = PathBuf::from("/srv/device-only/demo");
    let project_id = ProjectId::new();
    *app.sidebar_model.projects = vec![SidebarProject::new(
        project_id,
        RepositoryId(project_id.as_uuid()),
        "demo".into(),
        repository.clone(),
        Vec::new(),
        Vec::new(),
    )];
    let card = CardId::new();
    drop(app.attach_pull_request_pane(
        card,
        crate::model::PullRequestView {
            repository: repository.clone(),
            selected_number: Some(41),
            file_panel_width: None,
            file_panel_collapsed: None,
        },
    ));
    assert!(
        matches!(app.cards.get(&card), Some(CardRuntime::PullRequests(_))),
        "restored as a review, not refused"
    );
    // The pane's file reads reach it rather than being held as local Git.
    let read = Message::Repository(RepositoryAction::BackToFiles { card });
    assert!(matches!(app.hold(read), ControlFlow::Continue(_)));

    // Checking out asks the device, and says why it can't when it is too old.
    let mut loaded = pull_request_review::test_support::loaded(Vec::new(), Vec::new());
    loaded.pull_request = pull_request_review::test_support::pull_request(41);
    loaded.pull_request.head_repository =
        Some(crate::github::GitHubHeadRepository { name: "r".into() });
    loaded.pull_request.head_repository_owner = Some(crate::github::GitHubActor {
        login: "o".into(),
        name: None,
        is_bot: false,
    });
    loaded.range.number = 41;
    let target = pull_request_review::ReviewTarget {
        pull_request: Arc::new(loaded.pull_request.clone()),
        ..pull_request_review::test_support::target(41)
    };
    let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) else {
        panic!("the review stays open");
    };
    drop(
        pane.review
            .update(pull_request_review::Action::Open(target)),
    );
    let generation = pane.review.selection_generation();
    drop(pane.review.update(pull_request_review::Action::Loaded {
        generation,
        load: 1,
        result: Ok(Arc::new(loaded)),
    }));
    drop(pane.review.take_effects());
    drop(app.update(Message::PullRequestReview {
        card,
        action: pull_request_review::Action::Checkout,
    }));
    let preparation = app.preparing_pr_checkouts[&card];
    assert!(app.notices.has(super::super::NoticeKey::PrCheckout(card)));
    drop(app.update(Message::PullRequestCheckoutReady {
        card,
        preparation,
        project: project_id,
        generation,
        target: Box::new(pull_request_review::CheckoutTarget::read_only(
            repository.clone(),
            41,
            crate::repository::Oid::parse("a".repeat(40)).unwrap(),
        )),
        result: Err("review-test runs an older cagents.".into()),
    }));
    assert!(!app.notices.has(super::super::NoticeKey::PrCheckout(card)));
    assert!(app.worktree_operations.is_empty());

    // A checkout the device made since the project was listed opens once a
    // fresh listing has it.
    let checkout = repository.join(".worktrees/pr-41");
    drop(app.open_device_pull_request_checkout(project_id, checkout.clone()));
    assert!(
        app.device_ui
            .entering
            .as_ref()
            .is_some_and(|entry| entry.path == checkout)
    );
}

/// A device channel's removed worktree, and the folder of a Work row,
/// are on the device: Recreate has the device check the worktree's
/// branch out again where it was, else offers its new-branch dialog, and
/// Open folder browses the device's files, with nothing read from or
/// opened on this computer.
#[test]
fn device_recreate_and_open_folder_stay_on_the_device() {
    const CHILD: &str = "CAGENTS_TEST_DEVICE_RECREATE";
    const TEST: &str = "app::device_ui::tests::device_recreate_and_open_folder_stay_on_the_device";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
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
    crate::device::save(crate::device::Device {
        name: "recreate-test".into(),
        host: "build-host".into(),
        executable: "cagents".into(),
    })
    .unwrap();
    crate::device::select(Some("recreate-test")).unwrap();
    let mut app = super::super::tests::context_inspector_test_app(false);
    // Paths that exist only on the device.
    let main = PathBuf::from("/srv/device-only/demo");
    let linked = main.join(".worktrees/reporting");
    let project_id = ProjectId::new();
    *app.sidebar_model.projects = vec![SidebarProject::new(
        project_id,
        RepositoryId(project_id.as_uuid()),
        "demo".into(),
        main.join(".git"),
        Vec::new(),
        Vec::new(),
    )];
    let row = |path: &Path, branch: &str| crate::device_service::NavigationWorktree {
        path: path.to_path_buf(),
        branch: Some(format!("refs/heads/{branch}")),
        ..Default::default()
    };
    let load = |app: &mut Cagents, generation, worktrees| {
        app.repository_load
            .generations
            .insert(project_id, generation);
        drop(app.device_project_loaded(
            project_id,
            generation,
            Ok(crate::device_service::Navigation {
                repository: main.join(".git"),
                worktrees,
            }),
        ));
    };
    load(
        &mut app,
        1,
        vec![row(&main, "main"), row(&linked, "feat/reporting")],
    );
    let channel = crate::model::ChannelId::new();
    Arc::make_mut(&mut app.durable)
        .channels
        .push(crate::model::ProjectChannel {
            title_source: crate::model::ChannelTitleSource::Manual,
            id: channel,
            project_id,
            title: "Reporting".into(),
            ordinal: 1,
            shared: true,
            cards: Vec::new(),
            focused: None,
            checkout: Some(linked.clone()),
        });
    app.refresh_sidebar_channels();
    Arc::make_mut(&mut app.durable).active_channel = Some(channel);
    assert_eq!(app.missing_checkout(channel), None, "still listed");
    // The banner's and the inspector's Recreate, by name, each with what
    // it shows and whether it can be pressed.
    use iced_accessibility::accesskit::Role;
    let controls = |app: &Cagents| {
        let renderer = super::super::tests::headless_renderer();
        let size = iced::Size::new(1200.0, 800.0);
        let missing = app.missing_checkout(channel).expect("missing");
        let mut nodes = super::super::tests::accessible_nodes(
            &mut app.missing_checkout_banner(),
            &renderer,
            size,
        );
        nodes.extend(super::super::tests::accessible_nodes(
            &mut app.removed_body(CardId::new(), &missing),
            &renderer,
            size,
        ));
        nodes
            .iter()
            .map(|node| {
                (
                    node.node().role(),
                    node.node().label().map(str::to_owned),
                    node.node().is_disabled(),
                )
            })
            .collect::<Vec<_>>()
    };

    // The worktree is removed on the device.
    load(&mut app, 2, vec![row(&main, "main")]);
    let missing = app.missing_checkout(channel).expect("missing");
    assert_eq!(missing.branch.as_deref(), Some("feat/reporting"));
    let recreate = |app: &mut Cagents| {
        drop(app.update(Message::MissingCheckout(
            channel_ui::missing_checkout::Action::Recreate(channel),
        )));
    };
    let answer = |app: &mut Cagents, result: Result<Reply, String>| {
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result,
        }));
    };
    use crate::device_service::Unanswered;
    // The device's answer to the Recreate.
    let reply = |app: &mut Cagents, result: Result<Reply, Unanswered>| {
        drop(app.update_device(Action::Recreated {
            path: linked.clone(),
            result,
        }));
    };
    let made = || {
        Ok(Reply::WorktreeCreated {
            path: linked.clone(),
        })
    };
    let in_place = |branch: Option<&str>| {
        Some(Operation::Git {
            root: main.clone(),
            operation: GitOperation::RecreateWorktree {
                repository: main.join(".git"),
                path: linked.clone(),
                branch: branch.map(str::to_owned),
            },
        })
    };
    // The device checks the worktree's own branch out again where it was.
    let offered = controls(&app);
    recreate(&mut app);
    assert!(app.dialogs.worktree.is_none(), "not this computer's dialog");
    assert!(!app.device_ui.open, "nothing to ask");
    assert_eq!(app.device_ui.pending, in_place(Some("feat/reporting")));
    assert!(app.recreating_device_worktree(&linked));
    let waiting = controls(&app);
    // The banner's button and the inspector's, with whether each can be
    // pressed, and how many places say it is under way.
    let recreate_buttons = |nodes: &[(Role, Option<String>, bool)]| {
        let buttons = nodes
            .iter()
            .filter(|(role, label, _)| {
                *role == Role::Button
                    && label
                        .as_deref()
                        .is_some_and(|label| label.starts_with("Recreat"))
            })
            .map(|(_, label, disabled)| (label.clone().unwrap(), *disabled))
            .collect::<Vec<_>>();
        let under_way = nodes
            .iter()
            .filter(|(role, label, _)| {
                *role == Role::Paragraph && label.as_deref() == Some("Recreating worktree…")
            })
            .count();
        (buttons, under_way)
    };
    assert_eq!(
        recreate_buttons(&offered),
        (
            vec![
                ("Recreate worktree".into(), false),
                ("Recreate feat/reporting".into(), false)
            ],
            0
        )
    );
    assert_eq!(
        recreate_buttons(&waiting),
        (
            vec![
                ("Recreating worktree…".into(), true),
                ("Recreating feat/reporting".into(), true)
            ],
            2
        )
    );
    recreate(&mut app);
    assert!(app.notices.entries.iter().any(|entry| {
        entry.notice.message == "Wait for the current device operation to finish, then try again."
    }));
    reply(&mut app, made());
    assert_eq!(
        app.status.as_ref().map(|notice| notice.message.as_str()),
        Some("Recreated the reporting worktree on feat/reporting.")
    );
    assert!(!app.device_ui.busy);
    assert!(!app.device_ui.open);
    // Still recreating until the project's reload lists it, so neither
    // Recreate is offered again in between; an older read doesn't count.
    assert!(app.recreating_device_worktree(&linked));
    assert_eq!(controls(&app), waiting);
    let reload = app.repository_load.generations[&project_id];
    drop(app.device_project_loaded(
        project_id,
        reload.wrapping_sub(1),
        Ok(crate::device_service::Navigation {
            repository: main.join(".git"),
            worktrees: vec![row(&main, "main")],
        }),
    ));
    assert!(app.recreating_device_worktree(&linked));
    load(
        &mut app,
        reload,
        vec![row(&main, "main"), row(&linked, "feat/reporting")],
    );
    assert!(!app.recreating_device_worktree(&linked));
    app.resolve_card_notices();
    assert!(
        !app.notices
            .entries
            .iter()
            .any(|entry| entry.notice.message == WAIT_FOR_OPERATION),
        "nothing is waited for any more"
    );
    assert_eq!(app.missing_checkout(channel), None, "the banner is gone");
    // A reload that can't reach the device ends it too.
    load(&mut app, reload + 1, vec![row(&main, "main")]);
    recreate(&mut app);
    reply(&mut app, made());
    let reload = app.repository_load.generations[&project_id];
    drop(app.device_project_loaded(
        project_id,
        reload,
        Err(ReadFailure::Failed("unreachable".into())),
    ));
    assert!(!app.recreating_device_worktree(&linked));
    // Once read again, without it, Recreate is offered again.
    load(&mut app, reload + 1, vec![row(&main, "main")]);
    assert_eq!(controls(&app), offered);
    // Nor does a project closed before its reload lands keep it.
    recreate(&mut app);
    reply(&mut app, made());
    assert!(app.recreating_device_worktree(&linked));
    app.repository_load.generations.remove(&project_id);
    assert!(!app.recreating_device_worktree(&linked));
    load(&mut app, reload + 2, vec![row(&main, "main")]);

    // A device that doesn't answer may have made it all the same: its
    // project is read again to tell, with no dialog and no Recreate until
    // then, since one more would find the folder in its way.
    let said = |app: &Cagents| {
        app.notices
            .recent()
            .find(|entry| entry.notice.key == Some(NoticeKey::DeviceRecreate(linked.clone())))
            .map(|entry| entry.notice.message.clone())
    };
    let unanswered = |app: &mut Cagents| {
        drop(app.update(Message::Device(Action::Recreated {
            path: linked.clone(),
            result: Err(Unanswered::Unreached(
                "recreate-test isn't reachable right now.".into(),
            )),
        })));
    };
    let read = |app: &mut Cagents, result: Result<Vec<_>, ReadFailure>| {
        let generation = app.repository_load.generations[&project_id];
        drop(app.update(Message::DeviceProjectLoaded {
            project_id,
            generation,
            result: result.map(|worktrees| crate::device_service::Navigation {
                repository: main.join(".git"),
                worktrees,
            }),
        }));
    };
    recreate(&mut app);
    // Its reads above were numbered by hand, so any number now is a new one's.
    app.repository_load.generations.remove(&project_id);
    unanswered(&mut app);
    assert!(!app.device_ui.open);
    assert!(!app.device_ui.busy);
    let open = "recreate-test didn't say whether it recreated reporting. This updates once it \
                answers.";
    assert_eq!(said(&app).as_deref(), Some(open));
    assert!(app.repository_load.generations.contains_key(&project_id));
    assert_eq!(controls(&app), waiting);
    // It wasn't made, so Recreate is offered again.
    read(&mut app, Ok(vec![row(&main, "main")]));
    assert_eq!(
        said(&app).as_deref(),
        Some("recreate-test didn't recreate reporting. Try again.")
    );
    assert_eq!(controls(&app), offered);
    // It was made, which the first read with the device back tells.
    recreate(&mut app);
    assert_eq!(said(&app), None);
    unanswered(&mut app);
    read(&mut app, Err(disconnected("reset")));
    assert_eq!(said(&app).as_deref(), Some(open));
    read(
        &mut app,
        Ok(vec![row(&main, "main"), row(&linked, "feat/reporting")]),
    );
    assert_eq!(
        said(&app).as_deref(),
        Some("Recreated the reporting worktree on feat/reporting.")
    );
    assert_eq!(app.missing_checkout(channel), None);
    let generation = app.repository_load.generations[&project_id];
    load(&mut app, generation + 1, vec![row(&main, "main")]);
    assert_eq!(controls(&app), offered);

    // Git lists it while it still checks its files out: the question stays
    // open, and the project is listed again soon.
    let due = |app: &mut Cagents| {
        let due = app.device_ui.unanswered_recreations[&linked].due.unwrap();
        let before = app.repository_load.generations[&project_id];
        let wake = |app: &mut Cagents, due| {
            drop(app.update(Message::Device(Action::RecreationDue {
                path: linked.clone(),
                due,
            })));
        };
        wake(app, uuid::Uuid::new_v4());
        assert_eq!(app.repository_load.generations[&project_id], before);
        wake(app, due);
        assert_ne!(app.repository_load.generations[&project_id], before);
        // It was asked for once.
        let asked = app.repository_load.generations[&project_id];
        wake(app, due);
        assert_eq!(app.repository_load.generations[&project_id], asked);
    };
    let locked = |reason: &str| {
        vec![
            row(&main, "main"),
            crate::device_service::NavigationWorktree {
                locked: true,
                lock_reason: Some(reason.into()),
                ..row(&linked, "feat/reporting")
            },
        ]
    };
    let half_made = || locked("initializing");
    // Git has had all the time it gets since the worktree was first found
    // unfinished.
    let wait_out = |app: &mut Cagents| {
        let asked = app
            .device_ui
            .unanswered_recreations
            .get_mut(&linked)
            .unwrap();
        asked.unfinished_since = Some(
            asked
                .unfinished_since
                .unwrap()
                .checked_sub(UNFINISHED_RECREATION_LIMIT)
                .unwrap(),
        );
    };
    let whole = || vec![row(&main, "main"), row(&linked, "feat/reporting")];
    let made_again = "Recreated the reporting worktree on feat/reporting.";
    let still = "recreate-test is still recreating reporting. This updates once it's done.";
    recreate(&mut app);
    unanswered(&mut app);
    read(&mut app, Ok(half_made()));
    assert_eq!(said(&app).as_deref(), Some(still));
    due(&mut app);
    read(&mut app, Ok(whole()));
    assert_eq!(said(&app).as_deref(), Some(made_again));
    assert!(app.device_ui.unanswered_recreations.is_empty());

    // It was said not to be made just before Git began. A listing that has it
    // takes that back.
    read(&mut app, Ok(vec![row(&main, "main")]));
    recreate(&mut app);
    unanswered(&mut app);
    read(&mut app, Ok(vec![row(&main, "main")]));
    let denied = "recreate-test didn't recreate reporting. Try again.";
    assert_eq!(said(&app).as_deref(), Some(denied));
    due(&mut app);
    read(&mut app, Ok(whole()));
    assert_eq!(said(&app), None);
    assert!(app.device_ui.unanswered_recreations.is_empty());

    // Git was stopped partway: after a while that is said, and the project is
    // no longer listed for it. How often it was listed meanwhile, for
    // whatever reason, changes neither that nor what is to come.
    read(&mut app, Ok(vec![row(&main, "main")]));
    recreate(&mut app);
    unanswered(&mut app);
    read(&mut app, Ok(half_made()));
    let next = app.device_ui.unanswered_recreations[&linked].due;
    assert!(next.is_some());
    for _ in 0..20 {
        read(&mut app, Ok(half_made()));
    }
    assert_eq!(said(&app).as_deref(), Some(still));
    assert_eq!(app.device_ui.unanswered_recreations[&linked].due, next);
    due(&mut app);
    wait_out(&mut app);
    read(&mut app, Ok(half_made()));
    let stopped = said(&app).unwrap();
    assert!(stopped.starts_with("recreate-test hasn't finished recreating reporting"));
    assert!(stopped.contains(&format!(
        "`git worktree remove -f -f {}` in a terminal in the project's main checkout on \
         recreate-test. This deletes that folder and everything in it, including anything added \
         since.",
        linked.display()
    )));
    assert_eq!(app.device_ui.unanswered_recreations[&linked].due, None);
    // Said once, though the project is still listed now and then.
    app.resolve_notice(NoticeKey::DeviceRecreate(linked.clone()));
    read(&mut app, Ok(half_made()));
    assert_eq!(said(&app), None);
    // Removed as it says to, it can be recreated again.
    read(&mut app, Ok(vec![row(&main, "main")]));
    assert_eq!(said(&app), None);
    assert!(app.device_ui.unanswered_recreations.is_empty());
    assert_eq!(controls(&app), offered);

    // It was finished after all: nobody is told to delete it any more.
    recreate(&mut app);
    unanswered(&mut app);
    read(&mut app, Ok(half_made()));
    wait_out(&mut app);
    read(&mut app, Ok(half_made()));
    assert!(said(&app).unwrap().contains("git worktree remove"));
    read(&mut app, Ok(whole()));
    assert_eq!(said(&app), None);
    assert!(app.device_ui.unanswered_recreations.is_empty());

    // Git on the device says why it locks a worktree in its own language. It
    // is waited for alike, but a lock that stays may be someone's, so no
    // command deletes it.
    read(&mut app, Ok(vec![row(&main, "main")]));
    recreate(&mut app);
    unanswered(&mut app);
    read(&mut app, Ok(locked("initialisiere")));
    assert_eq!(said(&app).as_deref(), Some(still));
    due(&mut app);
    wait_out(&mut app);
    read(&mut app, Ok(locked("initialisiere")));
    assert_eq!(
        said(&app).as_deref(),
        Some(
            "The reporting worktree on recreate-test is still locked, so it may be incomplete. \
             Check its files before you use it."
        )
    );
    read(&mut app, Ok(whole()));
    assert_eq!(said(&app), None);

    // Recreating another worktree leaves this one's question open, and each
    // listing answers both.
    read(&mut app, Ok(vec![row(&main, "main")]));
    recreate(&mut app);
    unanswered(&mut app);
    read(&mut app, Ok(half_made()));
    let other = main.join(".worktrees/billing");
    let said_of_other = |app: &Cagents| {
        app.notices
            .recent()
            .find(|entry| entry.notice.key == Some(NoticeKey::DeviceRecreate(other.clone())))
            .map(|entry| entry.notice.message.clone())
    };
    let mut second = missing;
    second.path.clone_from(&other);
    second.branch = Some("feat/billing".into());
    drop(app.recreate_device_worktree(second));
    drop(app.update(Message::Device(Action::Recreated {
        path: other.clone(),
        result: Err(Unanswered::Unreached(
            "recreate-test isn't reachable right now.".into(),
        )),
    })));
    assert_eq!(app.device_ui.unanswered_recreations.len(), 2);
    assert_eq!(said(&app).as_deref(), Some(still));
    let mut both = whole();
    both.push(crate::device_service::NavigationWorktree {
        locked: true,
        lock_reason: Some("initializing".into()),
        ..row(&other, "feat/billing")
    });
    read(&mut app, Ok(both));
    assert_eq!(said(&app).as_deref(), Some(made_again));
    assert_eq!(
        said_of_other(&app).as_deref(),
        Some("recreate-test is still recreating billing. This updates once it's done.")
    );
    let mut both = whole();
    both.push(row(&other, "feat/billing"));
    read(&mut app, Ok(both));
    assert_eq!(
        said_of_other(&app).as_deref(),
        Some("Recreated the billing worktree on feat/billing.")
    );
    assert!(app.device_ui.unanswered_recreations.is_empty());
    read(&mut app, Ok(vec![row(&main, "main")]));
    assert_eq!(controls(&app), offered);

    // Any other refusal, such as the branch being checked out elsewhere,
    // still offers the new-branch dialog, saying why.
    recreate(&mut app);
    let elsewhere = "feat/reporting is already checked out at /srv/device-only/other; use \
                         that worktree or switch its branch first.";
    reply(&mut app, Err(Unanswered::Refused(elsewhere.into())));
    assert!(app.device_ui.open);
    assert_eq!(
        app.device_ui.notice.clone(),
        Some(format!(
            "recreate-test couldn't recreate reporting where it was: {elsewhere} Make it on \
                 a new branch below."
        ))
    );
    let source = app.device_ui.worktree_source.as_ref().unwrap();
    assert_eq!(
        (source.base.as_str(), source.branch.as_str()),
        ("feat/reporting", "")
    );
    app.device_ui.worktree_source = None;
    app.device_ui.open = false;
    // Git records it on another branch than the window knew: the dialog
    // starts from that one.
    recreate(&mut app);
    reply(
        &mut app,
        Err(Unanswered::Refused(format!(
            "Git records the worktree at {} on feat/report-v2, not feat/reporting.",
            linked.display()
        ))),
    );
    let source = app.device_ui.worktree_source.as_ref().unwrap();
    assert_eq!(
        (source.base.as_str(), source.branch.as_str()),
        ("feat/report-v2", "")
    );
    app.device_ui.worktree_source = None;
    app.device_ui.open = false;

    // An older device can't, and says to update it; meanwhile its
    // new-branch dialog starts from the worktree's branch, in its folder.
    recreate(&mut app);
    let outdated = crate::device_service::recreate_outdated(Some("recreate-test"));
    assert!(outdated.contains("cagents device update recreate-test"));
    assert!(outdated.ends_with("or make it on a new branch below."));
    reply(&mut app, Err(Unanswered::Outdated(outdated.clone())));
    assert!(app.device_ui.open);
    assert_eq!(app.device_ui.notice.as_deref(), Some(outdated.as_str()));
    let source = app
        .device_ui
        .worktree_source
        .as_ref()
        .expect("device dialog");
    assert_eq!(source.project_id, project_id);
    assert_eq!(source.main, main);
    assert_eq!(source.base, "feat/reporting");
    assert_eq!(source.branch, "", "the new branch is asked for");
    assert_eq!(source.folder, "reporting", "where the channel looks for it");
    assert_eq!(
        source
            .recreates
            .as_ref()
            .map(|recreation| recreation.name()),
        Some("reporting".into())
    );
    assert!(source.restores_channel());
    // Another folder can't be where the channel looks.
    drop(app.update_device(Action::WorktreeName("elsewhere".into())));
    assert!(
        !app.device_ui
            .worktree_source
            .as_ref()
            .unwrap()
            .restores_channel()
    );
    drop(app.update_device(Action::WorktreeName("reporting".into())));
    // Its own name and folder are kept from the creation it asks for.
    let create = |branch: &str, base: &str| {
        Some(Operation::Git {
            root: main.clone(),
            operation: GitOperation::CreateWorktreeFromBranch {
                repository: main.join(".git"),
                name: "reporting".into(),
                branch: branch.into(),
                base: base.into(),
            },
        })
    };
    drop(app.update_device(Action::CreateWorktreeFromBranch));
    assert_eq!(app.device_ui.pending, None, "a new branch is named first");
    drop(app.update_device(Action::WorktreeBranch("feat/reporting-2".into())));
    drop(app.update_device(Action::CreateWorktreeFromBranch));
    assert_eq!(
        app.device_ui.pending,
        create("feat/reporting-2", "feat/reporting")
    );
    // The device has deleted the branch too: the dialog starts from the
    // main checkout's branch instead, and says so.
    answer(
        &mut app,
        Err("The starting branch feat/reporting no longer exists on this device.".into()),
    );
    let source = app.device_ui.worktree_source.as_ref().unwrap();
    assert_eq!(source.base, "main");
    assert_eq!(source.branch, "feat/reporting-2", "what was typed stays");
    assert_eq!(
        app.device_ui.notice.as_deref(),
        Some(
            "feat/reporting no longer exists on the device, so the worktree starts from main instead."
        )
    );
    // Only once: a second refusal is shown as it is.
    drop(app.update_device(Action::CreateWorktreeFromBranch));
    assert_eq!(app.device_ui.pending, create("feat/reporting-2", "main"));
    let refusal = "The starting branch main no longer exists on this device.";
    answer(&mut app, Err(refusal.into()));
    assert_eq!(app.device_ui.notice.as_deref(), Some(refusal));
    assert_eq!(app.device_ui.worktree_source.as_ref().unwrap().base, "main");
    app.device_ui.worktree_source = None;
    app.device_ui.open = false;

    // The worktree's branch is gone from the device: the dialog starts
    // from the main checkout's branch, on a new one of the gone name.
    recreate(&mut app);
    reply(
        &mut app,
        Err(Unanswered::Refused(
            "The branch feat/reporting no longer exists.".into(),
        )),
    );
    assert_eq!(
        app.device_ui.notice.as_deref(),
        Some(
            "reporting's branch feat/reporting no longer exists on recreate-test. Make it on \
                 a new branch below."
        )
    );
    let source = app.device_ui.worktree_source.as_ref().unwrap();
    assert_eq!(
        (source.base.as_str(), source.branch.as_str()),
        ("main", "feat/reporting")
    );
    assert!(
        source
            .recreates
            .as_ref()
            .is_some_and(|recreation| recreation.fallback.is_none())
    );
    app.device_ui.worktree_source = None;
    app.device_ui.open = false;

    // With no branch the device listed, its Git's record names it: one
    // gone is still the new branch's name.
    app.channel_ui.known_branches.clear();
    recreate(&mut app);
    assert_eq!(app.device_ui.pending, in_place(None));
    reply(
        &mut app,
        Err(Unanswered::Refused(
            "The branch feat/old no longer exists.".into(),
        )),
    );
    let source = app.device_ui.worktree_source.as_ref().unwrap();
    assert_eq!(
        (source.base.as_str(), source.branch.as_str()),
        ("main", "feat/old")
    );
    app.device_ui.worktree_source = None;
    app.device_ui.open = false;
    // When the record is gone too, the dialog starts from the main
    // checkout's.
    recreate(&mut app);
    reply(
        &mut app,
        Err(Unanswered::Refused(
            crate::device_service::RECREATED_BRANCH_UNKNOWN.into(),
        )),
    );
    assert_eq!(
        app.device_ui.notice.as_deref(),
        Some(
            "recreate-test no longer records which branch reporting was on. Make it on a new \
                 branch below."
        )
    );
    let source = app
        .device_ui
        .worktree_source
        .as_ref()
        .expect("device dialog");
    assert_eq!((source.base.as_str(), source.branch.as_str()), ("main", ""));
    app.device_ui.worktree_source = None;
    app.device_ui.open = false;

    // A Work row's Open folder browses the device's files there.
    drop(
        app.update(Message::PullRequestUi(pull_request_ui::Action::OpenFolder(
            main.clone(),
        ))),
    );
    assert!(app.device_ui.open);
    assert!(app.device_ui.worktree_source.is_none());
    assert_eq!(app.device_ui.panel, Panel::Files);
    assert_eq!(app.device_ui.path, main.display().to_string());
}

#[test]
fn remote_sidebar_commands_create_channels_and_open_the_matching_device_tool() {
    const CHILD: &str = "CAGENTS_TEST_REMOTE_SIDEBAR_COMMANDS";
    const TEST: &str = "app::device_ui::tests::remote_sidebar_commands_create_channels_and_open_the_matching_device_tool";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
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
    crate::device::save(crate::device::Device {
        name: "sidebar-test".into(),
        host: "build-host".into(),
        executable: "cagents".into(),
    })
    .unwrap();
    crate::device::select(Some("sidebar-test")).unwrap();
    let mut app = super::super::tests::context_inspector_test_app(false);
    // Paths that exist only on the device.
    let main = PathBuf::from("/srv/device-only/demo");
    let linked = main.join(".worktrees/feature");
    let project_id = ProjectId::new();
    *app.sidebar_model.projects = vec![SidebarProject::new(
        project_id,
        RepositoryId(project_id.as_uuid()),
        "demo".into(),
        main.join(".git"),
        Vec::new(),
        Vec::new(),
    )];
    app.repository_load.generations.insert(project_id, 1);
    drop(app.device_project_loaded(
        project_id,
        1,
        Ok(crate::device_service::Navigation {
            repository: main.join(".git"),
            worktrees: vec![
                crate::device_service::NavigationWorktree {
                    path: main.clone(),
                    branch: Some("refs/heads/main".into()),
                    ..Default::default()
                },
                crate::device_service::NavigationWorktree {
                    path: linked.clone(),
                    branch: Some("refs/heads/feature".into()),
                    ..Default::default()
                },
            ],
        }),
    ));
    let worktrees = app
        .sidebar_model
        .project(project_id)
        .unwrap()
        .worktrees
        .clone();
    let linked_id = worktrees
        .iter()
        .find(|worktree| worktree.path == linked)
        .unwrap()
        .id;

    // The project menu's New channel asks for `NewChannel`, which the
    // test delivers itself, since it doesn't run the returned task.
    let channels = app.durable.channels.len();
    app.notices.clear();
    drop(app.update(Message::Sidebar(SidebarAction::ProjectCommand {
        project_id,
        worktree_id: None,
        command: sidebar::ProjectCommand::NewChannel,
    })));
    assert!(
        !app.device_ui.open,
        "New channel must not open the device tools"
    );
    assert_eq!(last_notice(&app), None);
    drop(app.update(Message::Sidebar(SidebarAction::NewChannel { project_id })));
    assert!(
        !app.device_ui.open,
        "New channel must not open the device tools"
    );
    assert_eq!(app.durable.channels.len(), channels + 1);
    let channel = app.durable.channels.last().unwrap();
    assert_eq!(channel.project_id, project_id);
    assert_eq!(app.durable.active_channel, Some(channel.id));

    // New terminal starts a terminal pane in the checkout.
    drop(app.update(Message::Sidebar(SidebarAction::ProjectCommand {
        project_id,
        worktree_id: Some(linked_id),
        command: sidebar::ProjectCommand::NewTerminal,
    })));
    assert!(!app.device_ui.open);
    assert_eq!(app.active_workspace.as_deref(), Some(linked.as_path()));
    let focused = app.durable.focused.expect("new terminal is focused");
    let card = app
        .durable
        .cards
        .iter()
        .find(|card| card.id == focused)
        .unwrap();
    assert!(
        matches!(&card.kind, CardKind::Terminal(session) if session.launch.working_directory == linked),
        "{:?}",
        card.kind
    );

    // Rename and delete the created channel through their own controls.
    let created = app.durable.channels.last().unwrap().id;
    drop(app.update(Message::Sidebar(SidebarAction::RenameChannel(created))));
    drop(
        app.update(Message::ChromeUi(chrome_ui::Action::RenameChanged(
            "Remote work".into(),
        ))),
    );
    drop(app.update(Message::ChromeUi(chrome_ui::Action::RenameSubmit)));
    assert!(!app.device_ui.open);
    assert_eq!(
        app.durable
            .channels
            .iter()
            .find(|channel| channel.id == created)
            .unwrap()
            .title,
        "Remote work"
    );
    drop(app.update(Message::Sidebar(SidebarAction::DeleteRow(
        sidebar::SelectionRow::Channel(created),
    ))));
    drop(app.update(Message::ChannelUi(channel_ui::Action::ConfirmDelete)));
    assert!(!app.device_ui.open);
    assert!(
        app.channel_ui.is_deleting(created)
            || !app
                .durable
                .channels
                .iter()
                .any(|channel| channel.id == created)
    );

    // Show in file manager browses the project's main checkout, not its
    // Git directory, and a worktree row's own checkout.
    drop(app.update(Message::Sidebar(SidebarAction::ProjectCommand {
        project_id,
        worktree_id: None,
        command: sidebar::ProjectCommand::Reveal,
    })));
    assert!(app.device_ui.open);
    assert_eq!(app.device_ui.path, main.display().to_string());
    let settle = |app: &mut Cagents| {
        let generation = app.device_ui.generation;
        drop(app.update_device(Action::Loaded {
            generation,
            result: Err("offline".into()),
        }));
        drop(app.update_device(Action::Close));
        assert!(!app.device_ui.open);
    };
    settle(&mut app);

    drop(app.update(Message::Sidebar(SidebarAction::ProjectCommand {
        project_id,
        worktree_id: Some(linked_id),
        command: sidebar::ProjectCommand::Reveal,
    })));
    assert!(app.device_ui.open);
    assert_eq!(app.device_ui.panel, Panel::Files);
    assert_eq!(app.device_ui.path, linked.display().to_string());
    settle(&mut app);

    // New worktree asks in the same dialog as on this computer. A device
    // too old for it offers its own worktree tools, at the main checkout.
    let outdated = |app: &mut Cagents| {
        assert!(!app.device_ui.open);
        let dialog = app.dialogs.worktree.as_ref().unwrap().id;
        drop(app.update(Message::WorktreeProjectLoaded {
            dialog,
            result: Err(crate::device_service::Unanswered::Outdated(
                "demo runs an older cagents.".into(),
            )),
        }));
        assert!(app.dialogs.worktree.is_none());
        assert!(app.device_ui.open);
        assert_eq!(
            app.device_ui.notice.as_deref(),
            Some("demo runs an older cagents.")
        );
    };
    drop(app.update(Message::Sidebar(SidebarAction::NewWorktree {
        project_id,
        repository: main.join(".git"),
    })));
    outdated(&mut app);
    assert_eq!(app.device_ui.panel, Panel::Worktrees);
    assert_eq!(app.device_ui.path, main.display().to_string());
    settle(&mut app);

    // The selected checkout supplies the base branch and the project
    // supplies its managed directory, independent of the file browser.
    drop(app.update(Message::Sidebar(SidebarAction::ProjectCommand {
        project_id,
        worktree_id: Some(linked_id),
        command: sidebar::ProjectCommand::NewWorktreeFromBranch,
    })));
    outdated(&mut app);
    app.device_ui.directory = PathBuf::from("/unrelated");
    assert!(app.device_ui.open);
    drop(app.update_device(Action::WorktreeBranch("topic/derived".into())));
    drop(app.update_device(Action::CreateWorktreeFromBranch));
    assert_eq!(
        app.device_ui.pending,
        Some(Operation::Git {
            root: main.clone(),
            operation: GitOperation::CreateWorktreeFromBranch {
                repository: main.join(".git"),
                name: "topic-derived".into(),
                branch: "topic/derived".into(),
                base: "feature".into(),
            },
        })
    );
    let generation = app.device_ui.generation;
    drop(app.update_device(Action::Loaded {
        generation,
        result: Err("The starting branch no longer exists.".into()),
    }));
    assert!(app.device_ui.open);
    assert_eq!(
        app.device_ui.worktree_source.as_ref().unwrap().branch,
        "topic/derived"
    );
    assert!(
        app.device_ui
            .notice
            .as_deref()
            .unwrap()
            .contains("starting branch")
    );
    drop(app.update_device(Action::Close));
    assert!(!app.device_ui.open);
    assert!(app.device_ui.worktree_source.is_none());

    // Deleting a linked worktree asks first, in the same confirmation
    // as a local one, rather than sending the user to the device tools.
    let dismiss = |app: &mut Cagents| {
        drop(app.update(Message::ProjectUi(project_ui::Action::Dismiss)));
        assert!(!app.project_ui.modal_open());
    };
    for action in [
        SidebarAction::DeleteRow(sidebar::SelectionRow::Worktree(project_id, linked_id)),
        SidebarAction::ProjectCommand {
            project_id,
            worktree_id: Some(linked_id),
            command: sidebar::ProjectCommand::Delete,
        },
    ] {
        drop(app.update(Message::Sidebar(action.clone())));
        assert!(!app.device_ui.open, "{action:?}");
        assert!(app.project_ui.modal_open(), "{action:?}");
        dismiss(&mut app);
    }
    // So does Device worktrees' own Remove, for a checkout the sidebar
    // lists; the dialog gives way to the confirmation.
    drop(app.update_device(Action::OpenIn {
        path: Some(main.clone()),
        panel: Panel::Worktrees,
    }));
    app.device_ui.busy = false;
    app.device_ui.directory = main.clone();
    drop(app.update_device(Action::Git(GitOperation::RemoveWorktree {
        name: "feature".into(),
    })));
    assert!(!app.device_ui.open);
    assert!(app.project_ui.modal_open());
    dismiss(&mut app);
    drop(app.update(Message::Sidebar(SidebarAction::ProjectCommand {
        project_id,
        worktree_id: None,
        command: sidebar::ProjectCommand::NewWorktree,
    })));
    // The menu command asks for what the row's own button does.
    drop(app.update(Message::Sidebar(SidebarAction::NewWorktree {
        project_id,
        repository: main.join(".git"),
    })));
    outdated(&mut app);
    assert!(app.device_ui.worktree_name.is_empty());
    settle(&mut app);

    // Selecting the main checkout with one linked worktree leaves the main
    // checkout out and opens the single-worktree confirmation noting that it
    // stays; two linked worktrees still open the group confirmation.
    let main_id = app.sidebar_model.project(project_id).unwrap().worktrees[0].id;
    let second_id = crate::model::WorktreeId::new();
    app.sidebar_model.projects[0]
        .worktrees
        .push(crate::sidebar::SidebarWorktree::from_durable(
            second_id,
            main.join(".worktrees/second"),
            None,
        ));
    app.status = None;
    crate::app::tests::offer_sidebar_checkouts(&mut app);
    drop(
        app.update(Message::Sidebar(SidebarAction::SetWorktreeDisplay {
            project_id,
            mode: Some(crate::settings::SidebarWorktrees::Expanded),
        })),
    );
    drop(app.update(Message::Sidebar(SidebarAction::ClearRowSelection)));
    for worktree in [main_id, linked_id] {
        drop(app.update(Message::Sidebar(SidebarAction::SelectRows {
            row: sidebar::SelectionRow::Worktree(project_id, worktree),
            intent: sidebar::SelectionIntent::Toggle,
        })));
    }
    drop(app.update(Message::Sidebar(SidebarAction::DeleteSelectedRows)));
    assert!(!app.device_ui.open);
    assert!(app.sidebar_selection_ui.dialog.is_none());
    assert!(app.project_ui.modal_open());
    {
        let mut dialog = app
            .project_dialog_view()
            .expect("single worktree deletion dialog");
        let text: Vec<String> = super::super::tests::accessible_nodes(
            &mut dialog,
            &super::super::tests::headless_renderer(),
            iced::Size::new(600.0, 400.0),
        )
        .into_iter()
        .filter_map(|entry| entry.node().label().map(str::to_owned))
        .collect();
        assert!(
            text.iter().any(|line| line.contains("feature")),
            "expected linked worktree name in dialog: {text:?}"
        );
        assert!(
            text.iter()
                .any(|line| line.contains("The selected main checkout stays")),
            "expected left-out main checkout note in dialog: {text:?}"
        );
    }
    dismiss(&mut app);
    drop(app.update(Message::Sidebar(SidebarAction::ClearRowSelection)));
    for worktree in [linked_id, second_id] {
        drop(app.update(Message::Sidebar(SidebarAction::SelectRows {
            row: sidebar::SelectionRow::Worktree(project_id, worktree),
            intent: sidebar::SelectionIntent::Toggle,
        })));
    }
    drop(app.update(Message::Sidebar(SidebarAction::DeleteSelectedRows)));
    assert!(!app.device_ui.open);
    assert!(
        app.sidebar_selection_ui.dialog.is_some(),
        "{:?}",
        app.status
    );
    drop(app.update(Message::SidebarSelection(
        sidebar_selection_ui::Action::Dismiss,
    )));
    drop(app.update(Message::Sidebar(SidebarAction::ClearRowSelection)));

    // A routed command waits behind an open dialog, as it does locally.
    drop(app.update_device(Action::OpenIn {
        path: Some(main.clone()),
        panel: Panel::Files,
    }));
    drop(app.update(Message::Sidebar(SidebarAction::ProjectCommand {
        project_id,
        worktree_id: None,
        command: sidebar::ProjectCommand::NewWorktree,
    })));
    assert_eq!(app.device_ui.panel, Panel::Files);
    assert!(app.dialogs.worktree.is_none());
    settle(&mut app);

    // Before its checkouts load, a project's worktree tools still open in
    // its main checkout, never its Git directory.
    let unloaded = ProjectId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        unloaded,
        RepositoryId(unloaded.as_uuid()),
        "other".into(),
        PathBuf::from("/srv/device-only/other/.git"),
        Vec::new(),
        Vec::new(),
    ));
    drop(app.update(Message::Sidebar(SidebarAction::NewWorktree {
        project_id: unloaded,
        repository: "/srv/device-only/other/.git".into(),
    })));
    outdated(&mut app);
    assert_eq!(app.device_ui.path, "/srv/device-only/other");
    settle(&mut app);

    // Confirming a worktree's deletion passes the device window's gate
    // rather than being refused as local work. Here, without session
    // storage, the dialog's own first check then declines it.
    drop(app.update(Message::Sidebar(SidebarAction::ProjectCommand {
        project_id,
        worktree_id: Some(linked_id),
        command: sidebar::ProjectCommand::Delete,
    })));
    assert!(app.project_ui.modal_open());
    app.status = None;
    app.notices.clear();
    app.project_ui.let_deletion_question_be_read();
    drop(app.update(Message::ProjectUi(project_ui::Action::ConfirmDelete)));
    assert_eq!(last_notice(&app), None);
    assert!(
        format!("{:?}", app.project_ui).contains("cagents can't save right now"),
        "{:?}",
        app.project_ui
    );
    dismiss(&mut app);

    // Remove project asks first, as locally, and says the files stay
    // on the device; nothing opens the device tools.
    app.status = None;
    app.notices.clear();
    drop(app.update(Message::Sidebar(SidebarAction::ProjectCommand {
        project_id,
        worktree_id: None,
        command: sidebar::ProjectCommand::Remove,
    })));
    assert!(!app.device_ui.open);
    assert_eq!(last_notice(&app), None);
    assert!(app.project_ui.modal_open());
    assert_eq!(
        project_ui::files_stay(),
        "on sidebar-test",
        "the confirmation names where the files stay"
    );
    // Its buttons answer it here rather than being refused as local work.
    drop(app.update(Message::ProjectUi(project_ui::Action::Dismiss)));
    assert!(!app.project_ui.modal_open());
    assert_eq!(last_notice(&app), None);
    // So does Delete on a selected project row.
    drop(app.update(Message::Sidebar(SidebarAction::DeleteRow(
        sidebar::SelectionRow::Project(project_id),
    ))));
    assert!(!app.device_ui.open);
    assert!(app.project_ui.modal_open());
    drop(app.update(Message::ProjectUi(project_ui::Action::Dismiss)));
    assert!(!app.project_ui.modal_open());

    // Confirming starts the removal rather than being refused as local
    // work; the device's answer arrives later.
    drop(app.update(Message::Sidebar(SidebarAction::ProjectCommand {
        project_id,
        worktree_id: None,
        command: sidebar::ProjectCommand::Remove,
    })));
    drop(app.update(Message::ProjectUi(project_ui::Action::ConfirmRemove)));
    assert!(!app.project_ui.modal_open());
    assert_eq!(last_notice(&app), None);
    assert!(app.project_ui.removing.contains_key(&main.join(".git")));

    // Removing it compares the device's paths as the device reported
    // them, never resolving one on this computer's disk.
    let resolutions = project_ui::scope_resolutions();
    assert!(
        project_ui::device_aware_scope_contains(&[main.clone()], &linked),
        "device paths compare as the device reported them"
    );
    assert_eq!(project_ui::scope_resolutions(), resolutions);
}

#[test]
fn linked_coordinates_preserve_unicode_boundaries_and_clamp_to_the_file() {
    let mut state = State {
        content: text_editor::Content::with_text("first\néx"),
        ..State::default()
    };
    state.jump_to_fragment("L2:2");
    assert_eq!(
        state.content.cursor().position,
        text_editor::Position { line: 1, column: 2 }
    );
    state.jump_to_fragment("L99:99");
    assert_eq!(
        state.content.cursor().position,
        text_editor::Position { line: 1, column: 3 }
    );
    state.jump_to_fragment("L1-L2");
    assert_eq!(
        state.content.cursor().position,
        text_editor::Position { line: 0, column: 0 }
    );
    assert_eq!(state.notice, None);
}

fn editor_revision(inode: u64) -> FileRevision {
    serde_json::from_value(serde_json::json!({
        "device": 3, "inode": inode, "changed_seconds": 7, "changed_nanoseconds": 9,
    }))
    .unwrap()
}

fn acknowledge_editor_save(app: &mut Cagents, durability_error: Option<&str>) {
    let generation = app.device_ui.generation;
    drop(app.update_device(Action::EditorLoaded {
        generation,
        result: Ok(editor::Reply::Saved(editor::Saved {
            revision: Some(editor_revision(generation + 10)),
            durability_error: durability_error.map(str::to_owned),
        })),
        unsaved: None,
    }));
}

fn loaded_file() -> Cagents {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.device_ui.open = true;
    app.device_ui.directory = "/remote/project".into();
    app.device_ui.path = "/remote/project".into();
    drop(app.update_device(Action::Read("first".into())));
    drop(app.update_device(Action::EditorLoaded {
        generation: app.device_ui.generation,
        result: Ok(editor::Reply::Read(editor::Loaded {
            text: "original".into(),
            revision: Some(editor_revision(1)),
        })),
        unsaved: None,
    }));
    assert!(!app.device_ui.dirty());
    app.device_ui.replace_content_text("unsaved draft");
    app
}

/// Files shows a file a copy saved again however it names it: from the
/// file's own folder, or from a folder above it as a project or a chat
/// link opens it. A different file, or one with edits in Files, stays.
#[test]
fn files_reloads_the_file_a_copy_saved_by_its_whole_path() {
    for (directory, file) in [
        ("/remote/project/docs", "notes.md"),
        ("/remote/project", "docs/notes.md"),
    ] {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.device_ui.open = true;
        app.device_ui.directory = directory.into();
        app.device_ui.path = directory.into();
        drop(app.update_device(Action::Read(file.into())));
        drop(app.update_device(Action::EditorLoaded {
            generation: app.device_ui.generation,
            result: Ok(editor::Reply::Read(editor::Loaded {
                text: "notes".into(),
                revision: Some(editor_revision(1)),
            })),
            unsaved: None,
        }));
        assert!(!app.device_ui.busy);

        drop(app.reload_device_file_saved_elsewhere(
            Path::new("/remote/project/docs"),
            Path::new("other.md"),
        ));
        assert!(!app.device_ui.busy, "another file stays");

        app.device_ui.replace_content_text("edited in Files");
        drop(app.reload_device_file_saved_elsewhere(
            Path::new("/remote/project/docs"),
            Path::new("notes.md"),
        ));
        assert!(!app.device_ui.busy, "edits in Files stay");

        app.device_ui.replace_content_text("notes");
        drop(app.reload_device_file_saved_elsewhere(
            Path::new("/remote/project/docs"),
            Path::new("notes.md"),
        ));
        assert!(
            matches!(
                &app.device_ui.pending,
                Some(Operation::Read { root, path })
                    if root == Path::new(directory) && path == Path::new(file)
            ),
            "{directory} {file}: {:?}",
            app.device_ui.pending
        );
    }
}

#[test]
fn markdown_opens_rendered_and_toggles_to_its_text_and_back() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.device_ui.open = true;
    app.device_ui.directory = "/remote/project".into();
    app.device_ui.path = "/remote/project".into();
    drop(app.update_device(Action::Read("notes.md".into())));
    drop(app.update_device(Action::Loaded {
        generation: app.device_ui.generation,
        result: Ok(Reply::Text("# Plan\n\nFirst".into())),
    }));
    assert!(app.device_ui.preview.is_some(), "Markdown opens rendered");

    drop(app.update_device(Action::Preview(false)));
    assert!(app.device_ui.preview.is_none());
    app.device_ui.replace_content_text("# Plan\n\nSecond");
    drop(app.update_device(Action::Preview(true)));
    let rendered = |app: &Cagents| format!("{:?}", app.device_ui.preview.as_ref().unwrap().items);
    assert!(
        rendered(&app).contains("Second"),
        "the preview shows the draft"
    );

    drop(app.update_device(Action::DiscardChanges));
    assert!(app.device_ui.preview.is_some(), "discarding keeps the mode");
    assert!(
        rendered(&app).contains("First"),
        "and renders the saved text"
    );
}

#[test]
fn plain_text_and_markdown_opened_at_a_place_show_their_text() {
    let mut app = loaded_file();
    assert!(
        app.device_ui.preview.is_none(),
        "a plain file has no preview"
    );
    drop(app.update_device(Action::Preview(true)));
    assert!(app.device_ui.preview.is_none());

    drop(app.update_device(Action::DiscardChanges));
    drop(app.update_device(Action::OpenFile {
        path: "/remote/project/notes.md".into(),
        fragment: Some("L2".into()),
    }));
    if matches!(&app.device_ui.pending, Some(Operation::List { .. })) {
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Directory {
                path: "/remote/project".into(),
                entries: vec![],
            }),
        }));
    }
    assert!(matches!(
        &app.device_ui.pending,
        Some(Operation::Read { .. })
    ));
    drop(app.update_device(Action::Loaded {
        generation: app.device_ui.generation,
        result: Ok(Reply::Text("# Plan\n\nFirst".into())),
    }));
    assert_eq!(app.device_ui.file, Some("notes.md".into()));
    assert!(
        app.device_ui.preview.is_none(),
        "a link to a line opens the text, where the line is"
    );
}

#[test]
fn git_output_and_back_preserve_the_loaded_file_and_unsaved_draft() {
    let mut app = loaded_file();
    drop(app.update_device(Action::Git(GitOperation::Status)));
    assert_eq!(app.device_ui.panel, Panel::Changes);
    drop(app.update_device(Action::Loaded {
        generation: app.device_ui.generation,
        result: Ok(Reply::Text("git status output".into())),
    }));
    assert_eq!(app.device_ui.output, "git status output");
    drop(app.update_device(Action::BackToFile));
    assert_eq!(app.device_ui.panel, Panel::Files);
    assert_eq!(app.device_ui.file, Some("first".into()));
    assert_eq!(app.device_ui.directory, PathBuf::from("/remote/project"));
    assert_eq!(app.device_ui.original, "original");
    assert_eq!(app.device_ui.content.text(), "unsaved draft");
    drop(app.update_device(Action::Save));
    assert!(
        matches!(&app.device_ui.pending, Some(Operation::Write { path, expected, content, .. })
        if path == &PathBuf::from("first") && expected == "original" && content == "unsaved draft")
    );
}

#[test]
fn derived_stage_path_follows_selection_but_keeps_an_explicit_path_within_its_root() {
    let mut app = loaded_file();
    drop(app.update_device(Action::DiscardChanges));
    drop(app.update_device(Action::Read("second".into())));
    drop(app.update_device(Action::Loaded {
        generation: app.device_ui.generation,
        result: Ok(Reply::Text("second content".into())),
    }));
    assert_eq!(app.device_ui.pathspec, "second");
    drop(app.update_device(Action::Pathspec("explicit".into())));
    drop(app.update_device(Action::Read("third".into())));
    drop(app.update_device(Action::Loaded {
        generation: app.device_ui.generation,
        result: Ok(Reply::Text("third content".into())),
    }));
    assert_eq!(app.device_ui.pathspec, "explicit");
    app.device_ui.path = "/another/project".into();
    drop(app.update_device(Action::Browse));
    drop(app.update_device(Action::Loaded {
        generation: app.device_ui.generation,
        result: Ok(Reply::Directory {
            path: "/another/project".into(),
            entries: Vec::new(),
        }),
    }));
    assert!(app.device_ui.pathspec.is_empty());
    assert!(app.device_ui.pathspec_auto);
}

#[test]
fn opening_source_control_browses_the_requested_root_before_loading_status() {
    for (panel, expected) in [
        (Panel::Changes, GitOperation::Status),
        (Panel::Worktrees, GitOperation::Worktrees),
    ] {
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.update_device(Action::OpenIn {
            path: Some("/remote/project".into()),
            panel,
        }));
        assert!(
            matches!(&app.device_ui.pending, Some(Operation::List { path }) if path == &PathBuf::from("/remote/project"))
        );
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Directory {
                path: "/remote/project".into(),
                entries: Vec::new(),
            }),
        }));
        assert_eq!(app.device_ui.panel, panel);
        assert!(
            matches!(&app.device_ui.pending, Some(Operation::Git { root, operation }) if root == &PathBuf::from("/remote/project") && operation == &expected)
        );
    }
}

#[test]
fn changes_keeps_drafts_typed_while_loading_the_root_and_git_status() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    drop(app.update_device(Action::OpenIn {
        path: Some("/remote/project".into()),
        panel: Panel::Changes,
    }));
    drop(app.update_device(Action::Pathspec("src/lib.rs".into())));
    drop(app.update_device(Action::CommitMessage("Fix startup".into())));
    drop(app.update_device(Action::Loaded {
        generation: app.device_ui.generation,
        result: Ok(Reply::Directory {
            path: "/remote/project".into(),
            entries: Vec::new(),
        }),
    }));
    assert_eq!(app.device_ui.pathspec, "src/lib.rs");
    assert!(!app.device_ui.pathspec_auto);
    assert_eq!(app.device_ui.commit_message, "Fix startup");

    let generation = app.device_ui.generation;
    drop(app.update_device(Action::CommitMessage("Fix startup ordering".into())));
    drop(app.update_device(Action::Git(GitOperation::Commit {
        message: app.device_ui.commit_message.clone(),
    })));
    assert_eq!(app.device_ui.generation, generation);
    drop(app.update_device(Action::Loaded {
        generation,
        result: Ok(Reply::Text("Git status".into())),
    }));
    assert_eq!(app.device_ui.output, "Git status");
    assert_eq!(app.device_ui.commit_message, "Fix startup ordering");
}

/// A saved commit message comes back in the folder it was typed for, and in no
/// other, where it could be committed to the wrong repository.
#[test]
fn a_saved_commit_message_comes_back_only_in_its_folder() {
    let open = |app: &mut Cagents, asked: &str, path: &str| {
        drop(app.update_device(Action::OpenIn {
            path: Some(asked.into()),
            panel: Panel::Files,
        }));
        path.to_owned()
    };
    let listed = |app: &mut Cagents, path: String| {
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result: Ok(Reply::Directory {
                path: path.into(),
                entries: Vec::new(),
            }),
        }));
    };
    let mut app = super::super::tests::context_inspector_test_app(false);
    let path = open(&mut app, "/remote/link", "/remote/project");
    drop(app.update_device(Action::CommitMessage("Fix startup".into())));
    listed(&mut app, path);
    let saved = app.device_ui.unsent_commits();
    assert_eq!(
        saved,
        [crate::model::UnsentDeviceCommit {
            device: None,
            directory: "/remote/project".into(),
            message: "Fix startup".into(),
        }]
    );

    let mut back = super::super::tests::context_inspector_test_app(false);
    let mut elsewhere = saved.clone();
    elsewhere[0].device = Some("workstation".into());
    elsewhere.extend(saved);
    back.device_ui.restore_unsent_commits(elsewhere.clone());
    let path = open(&mut back, "/remote/other", "/remote/other");
    listed(&mut back, path);
    assert_eq!(back.device_ui.commit_message, "");
    assert_eq!(back.device_ui.unsent_commits(), elsewhere, "still saved");

    // One being written here isn't replaced, and neither is lost.
    drop(back.update_device(Action::CommitMessage("Other".into())));
    let path = open(&mut back, "/remote/project", "/remote/project");
    listed(&mut back, path);
    assert_eq!(back.device_ui.commit_message, "Other");
    assert_eq!(back.device_ui.unsent_commits().len(), 3);

    drop(back.update_device(Action::CommitMessage(String::new())));
    let path = open(&mut back, "/remote/project", "/remote/project");
    listed(&mut back, path);
    assert_eq!(back.device_ui.commit_message, "Fix startup");
    assert_eq!(back.device_ui.unsent_commits(), elsewhere);
}

#[test]
fn committing_clears_only_an_unedited_message_on_success() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.device_ui.directory = "/remote/project".into();
    drop(app.update_device(Action::CommitMessage("Fix startup".into())));
    for (edit, result, expected) in [
        (None, Err("Commit rejected".into()), "Fix startup"),
        (
            Some("Next change"),
            Ok(Reply::Text("Committed".into())),
            "Next change",
        ),
        (None, Ok(Reply::Text("Committed again".into())), ""),
    ] {
        drop(app.update_device(Action::Git(GitOperation::Commit {
            message: app.device_ui.commit_message.clone(),
        })));
        if let Some(edit) = edit {
            drop(app.update_device(Action::CommitMessage(edit.into())));
        }
        drop(app.update_device(Action::Loaded {
            generation: app.device_ui.generation,
            result,
        }));
        assert_eq!(app.device_ui.commit_message, expected);
        assert!(!app.device_ui.busy);
    }
}

#[test]
fn worktrees_keeps_drafts_typed_while_listing_worktrees() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.device_ui.directory = "/remote/project".into();
    drop(app.update_device(Action::Panel(Panel::Worktrees)));
    let generation = app.device_ui.generation;
    drop(app.update_device(Action::WorktreeName("fix-startup".into())));
    drop(app.update_device(Action::WorktreeBranch("fix/startup".into())));
    drop(app.update_device(Action::Git(GitOperation::CreateWorktree {
        name: app.device_ui.worktree_name.clone(),
        branch: app.device_ui.worktree_branch.clone(),
    })));
    assert_eq!(app.device_ui.generation, generation);
    drop(app.update_device(Action::Loaded {
        generation,
        result: Ok(Reply::Text("Existing worktrees".into())),
    }));
    assert_eq!(app.device_ui.worktree_output, "Existing worktrees");
    assert_eq!(app.device_ui.worktree_name, "fix-startup");
    assert_eq!(app.device_ui.worktree_branch, "fix/startup");
}

#[test]
fn tool_modes_request_their_context_without_losing_an_unsaved_editor() {
    let mut app = loaded_file();
    app.device_ui.output = "Old output".into();
    drop(app.update_device(Action::Panel(Panel::Changes)));
    assert_eq!(app.device_ui.panel, Panel::Changes);
    assert_eq!(app.device_ui.pathspec, "first");
    assert_eq!(app.device_ui.output, "Old output");
    assert!(matches!(
        app.device_ui.pending,
        Some(Operation::Git {
            operation: GitOperation::Status,
            ..
        })
    ));
    drop(app.update_device(Action::Loaded {
        generation: app.device_ui.generation,
        result: Ok(Reply::Text("Git status".into())),
    }));
    drop(app.update_device(Action::Panel(Panel::Worktrees)));
    assert_eq!(app.device_ui.panel, Panel::Worktrees);
    assert_eq!(app.device_ui.output, "Git status");
    assert!(app.device_ui.worktree_output.is_empty());
    assert!(matches!(
        app.device_ui.pending,
        Some(Operation::Git {
            operation: GitOperation::Worktrees,
            ..
        })
    ));
    drop(app.update_device(Action::Loaded {
        generation: app.device_ui.generation,
        result: Ok(Reply::Text("Worktrees".into())),
    }));
    drop(app.update_device(Action::Panel(Panel::Files)));
    assert_eq!(app.device_ui.panel, Panel::Files);
    assert_eq!(app.device_ui.content.text(), "unsaved draft");
    assert_eq!(app.device_ui.output, "Git status");
    assert_eq!(app.device_ui.worktree_output, "Worktrees");
    assert!(app.device_ui.pending.is_none());
}

#[test]
fn window_close_preserves_device_edits_until_explicit_resolution() {
    let mut app = loaded_file();
    let window = cosmic::iced::window::Id::unique();
    app.core.set_main_window_id(Some(window));
    drop(app.update(Message::WindowCloseRequested(window)));
    assert!(app.window_exit.exit.is_none());
    assert_eq!(app.dialogs.transient_work_close, Some(window));
    assert_eq!(app.device_ui.content.text(), "unsaved draft");
    drop(app.update(Message::ReturnToDeviceBeforeClose));
    assert!(app.dialogs.transient_work_close.is_none());
    assert!(app.device_ui.open);
    drop(app.update_device(Action::Save));
    drop(app.update(Message::WindowCloseRequested(window)));
    assert!(
        app.window_exit.exit.is_none(),
        "an in-flight save must keep the UI alive"
    );
    drop(app.update_device(Action::Loaded {
        generation: app.device_ui.generation,
        result: Err("write failed".into()),
    }));
    drop(app.update(Message::CancelTransientWorkClose));
    assert!(
        app.device_ui.dirty(),
        "failed save must not clear the dirty buffer"
    );
    drop(app.update(Message::WindowCloseRequested(window)));
    assert!(app.window_exit.exit.is_none());
    drop(app.update(Message::CancelTransientWorkClose));
    drop(app.update_device(Action::DiscardChanges));
    drop(app.update(Message::WindowCloseRequested(window)));
    assert!(app.window_exit.exit.is_some());
}

#[test]
fn unsaved_file_blocks_navigation_and_close_until_explicit_save_or_discard() {
    for action in [
        Action::Close,
        Action::Open,
        Action::OpenFile {
            path: "/other/file.rs".into(),
            fragment: Some("L2".into()),
        },
        Action::OpenIn {
            path: Some("/other".into()),
            panel: Panel::Changes,
        },
        Action::Configure,
        Action::Browse,
        Action::Visit("/elsewhere".into()),
        Action::Read("second".into()),
        Action::OpenProject,
        Action::ChooseProject,
    ] {
        let mut app = loaded_file();
        let generation = app.device_ui.generation;
        drop(app.update_device(action));
        assert_eq!(app.device_ui.generation, generation);
        assert!(!app.device_ui.busy);
        assert!(app.device_ui.open);
        assert_eq!(app.device_ui.file, Some("first".into()));
        assert_eq!(app.device_ui.content.text(), "unsaved draft");
        assert!(
            app.device_ui
                .notice
                .as_deref()
                .unwrap()
                .contains("Unsaved changes")
        );
    }
    let mut app = loaded_file();
    // Escape follows the application's shared modal cancellation path.
    drop(app.dismiss_top_modal());
    assert!(app.device_ui.open);
    assert_eq!(app.device_ui.content.text(), "unsaved draft");
    drop(app.update_device(Action::DiscardChanges));
    assert_eq!(app.device_ui.content.text(), "original");
    assert!(!app.device_ui.dirty());
    drop(app.update_device(Action::Close));
    assert!(!app.device_ui.open);
    let mut app = loaded_file();
    drop(app.update_device(Action::Save));
    acknowledge_editor_save(&mut app, None);
    assert!(!app.device_ui.dirty());
    drop(app.update_device(Action::Read("second".into())));
    assert!(
        matches!(&app.device_ui.pending, Some(Operation::Read { path, .. }) if path == &PathBuf::from("second"))
    );
}

#[test]
fn save_acknowledgement_leaves_edits_made_during_the_write_dirty() {
    for (durability_error, notice) in [
        // The later edits aren't on the device, so it doesn't say saved.
        (None, None),
        (
            Some("directory sync failed"),
            Some(
                "Saved on the device, but it might not survive a power cut there, because its disk didn't confirm it: directory sync failed",
            ),
        ),
    ] {
        let mut app = loaded_file();
        drop(app.update_device(Action::Save));
        let generation = app.device_ui.generation;
        drop(app.update_device(Action::Edit(text_editor::Action::Move(
            text_editor::Motion::DocumentEnd,
        ))));
        drop(app.update_device(Action::Edit(text_editor::Action::Edit(
            text_editor::Edit::Insert('!'),
        ))));
        assert_eq!(app.device_ui.content.text(), "unsaved draft!");

        drop(app.update_device(Action::Save));
        assert_eq!(app.device_ui.generation, generation);
        assert!(matches!(&app.device_ui.pending,
            Some(Operation::Write { expected, content, .. })
                if expected == "original" && content == "unsaved draft"
        ));
        acknowledge_editor_save(&mut app, durability_error);
        assert!(!app.device_ui.busy);
        assert_eq!(app.device_ui.notice.as_deref(), notice);
        assert_eq!(app.device_ui.content.text(), "unsaved draft!");
        assert!(app.device_ui.dirty());

        drop(app.update_device(Action::Save));
        assert!(matches!(&app.device_ui.pending,
            Some(Operation::Write { expected, content, .. })
                if expected == "unsaved draft" && content == "unsaved draft!"
        ));
        acknowledge_editor_save(&mut app, None);
        assert_eq!(app.device_ui.content.text(), "unsaved draft!");
        assert!(!app.device_ui.dirty());
    }
}

/// Files opens the open file in this computer's app from the device's
/// path while its dialog covers the workspace. The copy's progress, its
/// failure and the opener's go to the dialog while it is open, since
/// the window's notices can't be opened over it; what the copy is, saving
/// back to the device or read-only and with or without the unsaved edits,
/// is said once it has opened.
#[test]
fn files_opens_the_saved_file_in_this_computers_app() {
    let opening = |app: &Cagents| {
        app.external_opens
            .device_file_opens
            .values()
            .map(|open| open.source.path().to_owned())
            .collect::<Vec<_>>()
    };
    // What the window's notices hold, which `update` reports `status` to.
    let in_window = |app: &Cagents, message: &str| {
        app.status
            .iter()
            .chain(app.notices.recent().map(|entry| &entry.notice))
            .any(|notice| notice.message == message)
    };
    let only = |app: &Cagents| {
        let mut ids = app.external_opens.device_file_opens.keys().copied();
        let id = ids.next().unwrap();
        assert!(ids.next().is_none());
        id
    };
    let mut app = loaded_file();
    app.status = None;
    drop(app.update_device(Action::OpenInSystemApp));
    assert_eq!(opening(&app), [PathBuf::from("/remote/project/first")]);
    assert_eq!(
        app.device_ui.notice.as_deref(),
        Some("Opening first from the device…")
    );
    assert!(app.status.is_none(), "the dialog says it, not the window");
    assert!(app.device_ui.open && !app.device_ui.busy);
    assert_eq!(app.device_ui.content.text(), "unsaved draft");
    drop(app.update_device(Action::OpenInSystemApp));
    assert_eq!(
        opening(&app).len(),
        1,
        "a copy under way isn't started twice"
    );

    let id = only(&app);
    drop(app.update(Message::DeviceFileFetched(
        id,
        Ok(Box::new(super::file_ui::Fetched {
            copy: "/cache/first".into(),
            save_back: Some(Err(super::file_ui::ReadOnly::Outdated)),
        })),
    )));
    assert_eq!(
        app.device_ui.notice.as_deref(),
        Some(
            "Opened first as saved on the device, without your unsaved edits here; \
                 save first to include them. The copy is read-only: the device runs an older \
                 cagents that can't take edits back; update it from the device banner."
        )
    );
    assert!(
        app.external_opens.device_copies.is_empty(),
        "a read-only copy isn't watched"
    );
    drop(app.update(Message::SystemFileOpened {
        name: "first".into(),
        in_dialog: true,
        result: Err(super::file_ui::NotOpened::Failed(
            "no application handles it".into(),
        )),
    }));
    assert_eq!(
        app.device_ui.notice.as_deref(),
        Some("Couldn't open first in its default app.\nno application handles it")
    );
    assert!(!in_window(&app, "Couldn't open first in its default app."));

    // A press after a save copies the saved file again rather than
    // joining the copy of what was saved before.
    let mut app = loaded_file();
    drop(app.update_device(Action::OpenInSystemApp));
    drop(app.update_device(Action::Save));
    drop(app.update_device(Action::Loaded {
        generation: app.device_ui.generation,
        result: Ok(Reply::Saved),
    }));
    assert!(!app.device_ui.dirty());
    drop(app.update_device(Action::OpenInSystemApp));
    assert_eq!(opening(&app).len(), 2);
    let saved = blake3::hash(b"unsaved draft");
    let (&id, _) = app
        .external_opens
        .device_file_opens
        .iter()
        .find(|(_, open)| open.dialog.as_ref().unwrap().saved == Some(saved))
        .unwrap();
    let test = super::device_copy::tests::writable("/remote/project", "first", "unsaved draft");
    let copy = test.copy.clone();
    drop(app.update(Message::DeviceFileFetched(
        id,
        Ok(Box::new(super::file_ui::Fetched {
            copy: copy.clone(),
            save_back: Some(Ok(test.writable.clone())),
        })),
    )));
    assert_eq!(
        app.device_ui.notice.as_deref(),
        Some("Opened first in this computer's app. Saves there go back to the device.")
    );
    assert!(
        app.external_opens
            .device_copies
            .values()
            .any(|watched| watched.copy == copy),
        "a writable copy is watched"
    );

    // A failed copy says why in the dialog, or in the window's notices
    // once the dialog has closed.
    for close in [false, true] {
        let mut app = loaded_file();
        app.status = None;
        drop(app.update_device(Action::DiscardChanges));
        drop(app.update_device(Action::OpenInSystemApp));
        let id = only(&app);
        if close {
            drop(app.update_device(Action::Close));
            assert!(!app.device_ui.open);
        }
        drop(app.update(Message::DeviceFileFetched(
            id,
            Err("first isn't on the device any more.".into()),
        )));
        let error = "first isn't on the device any more.";
        assert_eq!(in_window(&app, error), close);
        if !close {
            assert_eq!(app.device_ui.notice.as_deref(), Some(error));
        }
    }

    let mut app = loaded_file();
    app.device_ui.busy = true;
    drop(app.update_device(Action::OpenInSystemApp));
    assert!(
        opening(&app).is_empty(),
        "nothing opens while the dialog is busy"
    );
    let mut app = loaded_file();
    app.device_ui.open = false;
    drop(app.update_device(Action::OpenInSystemApp));
    assert!(opening(&app).is_empty(), "only the open dialog asks");
}

/// A dialog on `/remote/project` listing a PDF, a text file, a linked
/// file and a folder.
fn listed_files() -> Cagents {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.device_ui.open = true;
    app.device_ui.directory = "/remote/project".into();
    app.device_ui.path = "/remote/project".into();
    let entry = |name: &str, directory, symlink| crate::device_service::Entry {
        name: name.into(),
        directory,
        symlink,
    };
    app.device_ui.entries = vec![
        entry("docs", true, false),
        entry("linked.pdf", false, true),
        entry("notes.txt", false, false),
        entry("report.pdf", false, false),
    ];
    app
}

/// What the dialog is copying here, by device path, and whether each
/// copy started from loaded text.
fn dialog_opens(app: &Cagents) -> Vec<(PathBuf, Option<blake3::Hash>)> {
    app.external_opens
        .device_file_opens
        .values()
        .map(|open| {
            (
                open.source.path().to_owned(),
                open.dialog.as_ref().unwrap().saved,
            )
        })
        .collect()
}

/// A file Read refuses as binary, not UTF-8 or too large takes the open
/// file's place, saying why and offering this computer's app, which
/// copies the device's file at its absolute path. Any other failure
/// stays a failure.
#[test]
fn a_file_files_cannot_show_offers_this_computers_app() {
    use crate::device_service::ReadRefusal;
    for refusal in [
        ReadRefusal::Binary,
        ReadRefusal::NotUtf8,
        ReadRefusal::TooLarge,
    ] {
        let mut app = listed_files();
        drop(app.update_device(Action::Read("notes.txt".into())));
        drop(app.update_device(Action::EditorLoaded {
            generation: app.device_ui.generation,
            result: Ok(editor::Reply::Read(editor::Loaded {
                text: "notes".into(),
                revision: Some(editor_revision(1)),
            })),
            unsaved: None,
        }));
        drop(app.update_device(Action::Read("report.pdf".into())));
        // An editor read reports the daemon's refusal as its message
        // alone, from the editor operation or an older daemon's Read.
        drop(app.update_device(Action::EditorLoaded {
            generation: app.device_ui.generation,
            result: Err(refusal.message().into()),
            unsaved: None,
        }));
        let refused = app.device_ui.refused.as_ref().expect("shown as refused");
        assert_eq!(refused.name, Path::new("report.pdf"));
        assert_eq!(refused.refusal, refusal);
        assert!(
            app.device_ui.file.is_none(),
            "nothing is left to edit or save"
        );
        assert!(app.device_ui.file_revision.is_none());
        assert!(!app.device_ui.dirty());
        assert_eq!(app.device_ui.content.text(), "");
        assert!(app.device_ui.notice.is_none(), "the placeholder says why");

        drop(app.update_device(Action::OpenListedInSystemApp("report.pdf".into())));
        assert_eq!(
            dialog_opens(&app),
            [(PathBuf::from("/remote/project/report.pdf"), None)]
        );
        assert_eq!(
            app.device_ui.notice.as_deref(),
            Some("Opening report.pdf from the device…")
        );
        let id = *app.external_opens.device_file_opens.keys().next().unwrap();
        drop(app.update(Message::DeviceFileFetched(
            id,
            Ok(Box::new(super::file_ui::Fetched {
                copy: "/cache/report.pdf".into(),
                save_back: Some(Err(super::file_ui::ReadOnly::NotText)),
            })),
        )));
        // Files can't save it either, so the notice offers no way back.
        assert_eq!(
            app.device_ui.notice.as_deref(),
            Some(
                "Opened a read-only copy of report.pdf: the device runs an older cagents that \
                     takes back only text files up to 512 KiB; update it from the device banner."
            )
        );

        // A text file read next replaces it.
        drop(app.update_device(Action::Read("notes.txt".into())));
        drop(app.update_device(Action::EditorLoaded {
            generation: app.device_ui.generation,
            result: Ok(editor::Reply::Read(editor::Loaded {
                text: "notes".into(),
                revision: Some(editor_revision(1)),
            })),
            unsaved: None,
        }));
        assert!(app.device_ui.refused.is_none());
        assert_eq!(app.device_ui.file.as_deref(), Some(Path::new("notes.txt")));
    }

    let mut app = listed_files();
    drop(app.update_device(Action::Read("report.pdf".into())));
    drop(app.update_device(Action::EditorLoaded {
        generation: app.device_ui.generation,
        result: Err("No such file or directory (os error 2)".into()),
        unsaved: None,
    }));
    assert!(app.device_ui.refused.is_none());
    assert_eq!(
        app.device_ui.notice.as_deref(),
        Some("No such file or directory (os error 2)")
    );
}

/// A listed file's menu opens it in this computer's app without reading
/// it first; the open file opens as saved, as the header's button does.
/// Folders, linked files and names the listing doesn't show open nothing.
#[test]
fn a_listed_files_menu_opens_it_in_this_computers_app() {
    let mut app = listed_files();
    for name in ["docs", "linked.pdf", "elsewhere.pdf"] {
        drop(app.update_device(Action::OpenListedInSystemApp(name.into())));
    }
    assert!(app.external_opens.device_file_opens.is_empty());
    drop(app.update_device(Action::OpenListedInSystemApp("report.pdf".into())));
    assert_eq!(
        dialog_opens(&app),
        [(PathBuf::from("/remote/project/report.pdf"), None)]
    );
    assert!(app.status.is_none(), "the dialog says it, not the window");

    // A text file opened from its menu saves back as one Files read.
    let mut app = listed_files();
    drop(app.update_device(Action::OpenListedInSystemApp("notes.txt".into())));
    let id = *app.external_opens.device_file_opens.keys().next().unwrap();
    let test = super::device_copy::tests::writable("/remote/project", "notes.txt", "notes");
    drop(app.update(Message::DeviceFileFetched(
        id,
        Ok(Box::new(super::file_ui::Fetched {
            copy: test.copy.clone(),
            save_back: Some(Ok(test.writable.clone())),
        })),
    )));
    assert_eq!(
        app.device_ui.notice.as_deref(),
        Some("Opened notes.txt in this computer's app. Saves there go back to the device.")
    );
    assert!(
        app.external_opens
            .device_copies
            .values()
            .any(|watched| watched.copy == test.copy),
        "a writable copy is watched"
    );

    let mut app = loaded_file();
    drop(app.update_device(Action::OpenListedInSystemApp("first".into())));
    assert_eq!(
        dialog_opens(&app),
        [(
            PathBuf::from("/remote/project/first"),
            Some(blake3::hash(b"original"))
        )]
    );

    let mut app = listed_files();
    app.device_ui.busy = true;
    drop(app.update_device(Action::OpenListedInSystemApp("report.pdf".into())));
    assert!(
        app.external_opens.device_file_opens.is_empty(),
        "nothing opens while busy"
    );
    let mut app = listed_files();
    app.device_ui.open = false;
    drop(app.update_device(Action::OpenListedInSystemApp("report.pdf".into())));
    assert!(
        app.external_opens.device_file_opens.is_empty(),
        "only the open dialog asks"
    );
}

/// A copy whose progress went to the window while the dialog was closed
/// leaves no progress notice behind when it fails after the dialog
/// reopened; the failure goes to the dialog.
#[test]
fn a_failed_copy_withdraws_its_progress_from_the_window() {
    let mut app = listed_files();
    drop(app.update_device(Action::OpenListedInSystemApp("report.pdf".into())));
    let id = *app.external_opens.device_file_opens.keys().next().unwrap();
    drop(app.update_device(Action::Close));
    let part = crate::device_service::file_download::PART_BYTES as u64;
    drop(app.update(Message::DeviceFileProgress(id, 2 * part, 4 * part)));
    let key = NoticeKey::DeviceFileOpen(id);
    assert!(
        app.notices.has(key.clone())
            || app
                .status
                .as_ref()
                .is_some_and(|notice| notice.key == Some(key.clone())),
        "the closed dialog's copy reports to the window"
    );
    app.device_ui.open = true;
    drop(app.update(Message::DeviceFileFetched(
        id,
        Err("report.pdf isn't on the device any more.".into()),
    )));
    assert!(!app.notices.has(key.clone()));
    assert!(
        !app.status
            .as_ref()
            .is_some_and(|notice| notice.key == Some(key.clone())),
        "no progress is left standing in the window"
    );
    assert_eq!(
        app.device_ui.notice.as_deref(),
        Some("report.pdf isn't on the device any more.")
    );
}

/// A page on another computer can't be read by the integrated browser, so it is
/// copied here for the system's, and the button is there all the same.
#[test]
fn a_page_opens_in_the_browser_whichever_computer_has_it() {
    use crate::repository_widget::{FileHost, RepositoryRuntime, SelectedDevice};

    for (name, remote, offered) in [
        ("report.html", true, true),
        ("report.HTM", false, true),
        ("report.rs", true, false),
    ] {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let (mut runtime, _) = RepositoryRuntime::selection_fixture(card, name);
        if remote {
            runtime.set_file_host(FileHost::Device(Arc::new(SelectedDevice)));
        }
        app.cards
            .insert(card, CardRuntime::Repository(Box::new(runtime)));
        let names =
            super::super::context_sections::tests::names_in(app.card_view(card, true, false));
        assert_eq!(
            names.iter().any(|drawn| drawn == "Open in browser"),
            offered,
            "{name}: {names:?}"
        );
        if !offered {
            continue;
        }
        drop(app.update(Message::OpenPageInBrowser(card)));
        let copied: Vec<_> = app
            .external_opens
            .device_file_opens
            .values()
            .map(|open| open.source.path().to_owned())
            .collect();
        if remote {
            assert_eq!(copied, [Path::new("/repo").join(name)]);
        } else {
            assert!(copied.is_empty(), "this computer's page is opened in place");
            #[cfg(target_os = "linux")]
            assert!(app.durable.cards.iter().any(|card| matches!(
                &card.kind,
                CardKind::Browser(page) if page.current_url.as_str() == "file:///repo/report.HTM"
            )));
        }
    }

    // What a copy would show isn't what the editor does until it is saved.
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let mut runtime = RepositoryRuntime::dirty_fixture(card);
    runtime.set_file_host(FileHost::Device(Arc::new(SelectedDevice)));
    app.cards
        .insert(card, CardRuntime::Repository(Box::new(runtime)));
    drop(app.update(Message::OpenPageInBrowser(card)));
    assert!(app.external_opens.device_file_opens.is_empty());
    let said: Vec<_> = app
        .notices
        .recent()
        .map(|entry| entry.notice.message.as_str())
        .collect();
    assert_eq!(said, ["Save the file before opening it in the browser"]);
}

/// The process waits for a copy's read of the device, which can take half an
/// hour for a large file, so closing the pane it was opened from ends that one
/// and leaving the window ends them all.
#[test]
fn a_copy_ends_with_the_pane_that_asked_and_with_the_window() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    drop(app.open_utility_card(CardKind::Automations));
    let first = app.workspace.focused().unwrap();
    drop(app.open_utility_card(CardKind::Work));
    let second = app.workspace.focused().unwrap();
    assert_ne!(first, second);
    for (path, askers) in [
        ("/remote/first.mkv", vec![first]),
        ("/remote/both.mkv", vec![first, second]),
        ("/remote/second.mkv", vec![second]),
    ] {
        for asker in askers {
            drop(app.open_device_file_in_system(path.into(), Some(asker)));
        }
    }
    let opened = |app: &Cagents, name: &str| {
        let (id, open) = app
            .external_opens
            .device_file_opens
            .iter()
            .find(|(_, open)| open.source.path().ends_with(name))
            .unwrap();
        (*id, open.fetch.token())
    };
    let (closed, closed_read) = opened(&app, "first.mkv");
    let (_, shared_read) = opened(&app, "both.mkv");
    let (_, other_read) = opened(&app, "second.mkv");
    let refresh = app.external_opens.copy_refreshes.token();

    drop(app.update(Message::CloseCard(first)));
    drop(app.update(Message::CommitClose(first)));
    assert!(
        !app.card_state(first)
            .is_some_and(|state| state.existence.is_open())
    );
    assert!(closed_read.is_cancelled());
    assert!(
        !app.external_opens.device_file_opens.contains_key(&closed)
            && !app.notices.has(NoticeKey::DeviceFileOpen(closed)),
        "nothing says it is still on its way"
    );
    assert!(!shared_read.is_cancelled(), "the other pane asked too");
    assert!(!other_read.is_cancelled() && !refresh.is_cancelled());

    drop(app.close_application(None));
    assert!(shared_read.is_cancelled() && other_read.is_cancelled());
    assert!(refresh.is_cancelled());
}

/// A copy whose pane closes just as it arrives has nobody to open it, so it
/// doesn't stay in the cache.
#[tokio::test]
async fn a_copy_that_arrives_after_its_pane_closed_is_removed() {
    use cosmic::iced::futures::StreamExt as _;
    let mut app = super::super::tests::context_inspector_test_app(false);
    let cache = tempfile::tempdir().unwrap();
    let folder = cache.path().join("copy");
    std::fs::create_dir(&folder).unwrap();
    let copy = folder.join("video.mkv");
    std::fs::write(&copy, "video").unwrap();
    let task = app.device_file_fetched(
        uuid::Uuid::new_v4(),
        Ok(Box::new(super::file_ui::Fetched {
            copy,
            save_back: None,
        })),
    );
    let mut stream = iced::runtime::task::into_stream(task).expect("the copy is removed");
    while stream.next().await.is_some() {}
    assert!(!folder.exists());
    assert!(cache.path().exists());
}

fn fail_device_save(app: &mut Cagents, message: &str, outcome_unknown: bool) {
    drop(app.update_device(Action::SaveFailed {
        generation: app.device_ui.generation,
        failure: FileSaveFailure {
            message: message.into(),
            outcome_unknown,
        },
    }));
}

#[test]
fn a_legacy_file_keeps_selection_but_cannot_be_edited_until_reopened() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.device_ui.directory = "/remote/project".into();
    drop(app.update_device(Action::Read("notes".into())));
    drop(app.update_device(Action::EditorLoaded {
        generation: app.device_ui.generation,
        result: Ok(editor::Reply::Read(editor::Loaded {
            text: "legacy text".into(),
            revision: None,
        })),
        unsaved: None,
    }));
    drop(app.update_device(Action::Edit(text_editor::Action::SelectAll)));
    assert_eq!(
        app.device_ui.content.selection().as_deref(),
        Some("legacy text")
    );
    drop(app.update_device(Action::Edit(text_editor::Action::Edit(
        text_editor::Edit::Insert('!'),
    ))));
    drop(app.update_device(Action::Save));
    assert_eq!(app.device_ui.content.text(), "legacy text");
    assert!(!app.device_ui.dirty());
    assert!(app.device_ui.pending.is_none());

    drop(app.update_device(Action::Read("notes".into())));
    drop(app.update_device(Action::EditorLoaded {
        generation: app.device_ui.generation,
        result: Ok(editor::Reply::Read(editor::Loaded {
            text: "after upgrade".into(),
            revision: Some(editor_revision(1)),
        })),
        unsaved: None,
    }));
    drop(app.update_device(Action::Edit(text_editor::Action::SelectAll)));
    drop(app.update_device(Action::Edit(text_editor::Action::Edit(
        text_editor::Edit::Insert('!'),
    ))));
    assert!(app.device_ui.dirty());
    assert_eq!(app.device_ui.content.text(), "!");
}

#[test]
fn a_legacy_read_cannot_resolve_an_unconfirmed_device_save() {
    let mut app = loaded_file();
    drop(app.update_device(Action::Save));
    fail_device_save(&mut app, "connection closed before replying", true);
    drop(app.update_device(Action::Save));
    drop(app.update_device(Action::SaveVerified {
        generation: app.device_ui.generation,
        result: Ok(editor::Loaded {
            text: "unsaved draft".into(),
            revision: None,
        }),
    }));
    assert!(app.device_ui.pending.is_none());
    assert!(app.device_ui.unconfirmed_save.is_some());
    assert_eq!(app.device_ui.file_revision, Some(editor_revision(1)));
    assert_eq!(app.device_ui.original, "original");
    assert_eq!(app.device_ui.content.text(), "unsaved draft");
    assert!(app.device_ui.dirty());
}

#[test]
fn a_lost_device_save_reply_reconciles_the_submitted_bytes_before_writing_new_edits() {
    for observed in ["unsaved draft", "original"] {
        let mut app = loaded_file();
        drop(app.update_device(Action::Save));
        fail_device_save(&mut app, "connection closed before replying", true);
        assert_eq!(app.device_ui.original, "original");

        app.device_ui.replace_content_text("second draft");
        drop(app.update_device(Action::Save));
        let verifying = app.device_ui.generation;
        assert!(!app.device_ui.can_close());
        app.device_ui.replace_content_text("third draft");
        drop(app.update_device(Action::SaveVerified {
            generation: verifying,
            result: Ok(editor::Loaded {
                text: observed.into(),
                revision: Some(editor_revision(if observed == "original" { 1 } else { 2 })),
            }),
        }));
        assert_ne!(app.device_ui.generation, verifying);
        assert_eq!(app.device_ui.original, observed);
        assert!(matches!(&app.device_ui.pending,
            Some(Operation::Write { expected, content, .. })
                if expected == observed && content == "second draft"
        ));

        acknowledge_editor_save(&mut app, None);
        assert_eq!(app.device_ui.original, "second draft");
        assert_eq!(app.device_ui.content.text(), "third draft");
        assert!(app.device_ui.dirty());
    }
}

#[test]
fn verification_can_recognize_a_prior_save_that_published_while_a_retry_was_waiting() {
    let mut app = loaded_file();
    drop(app.update_device(Action::Save));
    fail_device_save(&mut app, "connection closed before replying", true);

    app.device_ui.replace_content_text("second draft");
    drop(app.update_device(Action::Save));
    drop(app.update_device(Action::SaveVerified {
        generation: app.device_ui.generation,
        result: Ok(editor::Loaded {
            text: "original".into(),
            revision: Some(editor_revision(1)),
        }),
    }));
    assert!(matches!(&app.device_ui.pending,
        Some(Operation::Write { expected, content, .. })
            if expected == "original" && content == "second draft"
    ));
    fail_device_save(&mut app, "file changed on the device", false);

    assert_eq!(
        app.device_ui.unconfirmed_save.as_ref().unwrap().submissions,
        [blake3::hash(b"unsaved draft")]
    );

    drop(app.update_device(Action::Save));
    drop(app.update_device(Action::SaveVerified {
        generation: app.device_ui.generation,
        result: Ok(editor::Loaded {
            text: "unsaved draft".into(),
            revision: Some(editor_revision(2)),
        }),
    }));
    assert!(matches!(&app.device_ui.pending,
        Some(Operation::Write { expected, content, .. })
            if expected == "unsaved draft" && content == "second draft"
    ));
    acknowledge_editor_save(&mut app, None);
    assert_eq!(app.device_ui.original, "second draft");
    assert!(!app.device_ui.dirty());
}

#[test]
fn a_lost_device_save_reply_keeps_an_edit_back_to_the_original_dirty() {
    let mut app = loaded_file();
    drop(app.update_device(Action::Save));
    drop(app.update_device(Action::Edit(text_editor::Action::SelectAll)));
    drop(app.update_device(Action::Edit(text_editor::Action::Edit(
        text_editor::Edit::Paste(std::sync::Arc::new("original".into())),
    ))));
    assert_eq!(app.device_ui.content.text(), "original");

    fail_device_save(&mut app, "connection closed before replying", true);
    assert!(app.device_ui.dirty());
    drop(app.update_device(Action::Close));
    assert!(app.device_ui.open);

    drop(app.update_device(Action::Save));
    drop(app.update_device(Action::SaveVerified {
        generation: app.device_ui.generation,
        result: Ok(editor::Loaded {
            text: "unsaved draft".into(),
            revision: Some(editor_revision(2)),
        }),
    }));
    assert!(matches!(
        &app.device_ui.pending,
        Some(Operation::Write { expected, content, .. })
            if expected == "unsaved draft" && content == "original"
    ));
    fail_device_save(&mut app, "connection closed before replying again", true);
    assert!(app.device_ui.dirty());
    drop(app.update_device(Action::DiscardChanges));
    assert!(!app.device_ui.dirty());
    drop(app.update_device(Action::Close));
    assert!(!app.device_ui.open);
}

#[test]
fn verification_of_a_lost_device_save_reply_never_reloads_a_dirty_editor() {
    let mut app = loaded_file();
    drop(app.update_device(Action::Save));
    fail_device_save(&mut app, "connection closed before replying", true);
    app.device_ui.replace_content_text("new edits");

    drop(app.update_device(Action::Save));
    let generation = app.device_ui.generation;
    drop(app.update_device(Action::SaveVerified {
        generation: generation.wrapping_sub(1),
        result: Ok(editor::Loaded {
            text: "unsaved draft".into(),
            revision: Some(editor_revision(2)),
        }),
    }));
    assert!(app.device_ui.busy());
    drop(app.update_device(Action::SaveVerified {
        generation,
        result: Err("device offline".into()),
    }));
    assert!(!app.device_ui.busy());

    drop(app.update_device(Action::Save));
    drop(app.update_device(Action::SaveVerified {
        generation: app.device_ui.generation,
        result: Ok(editor::Loaded {
            text: "other person's edits".into(),
            revision: Some(editor_revision(3)),
        }),
    }));
    assert!(!app.device_ui.busy());
    assert!(app.device_ui.pending.is_none());
    assert_eq!(app.device_ui.original, "original");
    assert_eq!(app.device_ui.content.text(), "new edits");
    assert!(app.device_ui.dirty());
    assert!(
        app.device_ui
            .notice
            .as_deref()
            .unwrap()
            .contains("changed on the device")
    );

    app.device_ui.replace_content_text("unsaved draft");
    drop(app.update_device(Action::Save));
    drop(app.update_device(Action::SaveVerified {
        generation: app.device_ui.generation,
        result: Ok(editor::Loaded {
            text: "unsaved draft".into(),
            revision: Some(editor_revision(2)),
        }),
    }));
    assert!(!app.device_ui.busy());
    assert!(app.device_ui.pending.is_none());
    assert!(!app.device_ui.dirty());
}

#[test]
fn device_save_verification_checks_the_revision_even_when_the_bytes_match() {
    for submitted_baseline in [false, true] {
        let mut app = loaded_file();
        let original = editor_revision(4);
        let replacement = editor_revision(5);
        app.device_ui.file_revision = Some(original);
        if submitted_baseline {
            app.device_ui.replace_content_text("original");
        }
        drop(app.update_device(Action::Save));
        fail_device_save(&mut app, "connection closed before replying", true);
        drop(app.update_device(Action::Save));
        drop(app.update_device(Action::SaveVerified {
            generation: app.device_ui.generation,
            result: Ok(editor::Loaded {
                text: "original".into(),
                revision: Some(replacement),
            }),
        }));
        assert!(app.device_ui.pending.is_none());
        if submitted_baseline {
            assert_eq!(app.device_ui.file_revision, Some(replacement));
            assert!(!app.device_ui.dirty());
        } else {
            assert_eq!(app.device_ui.file_revision, Some(original));
            assert_eq!(app.device_ui.content.text(), "unsaved draft");
            assert!(
                app.device_ui
                    .notice
                    .as_deref()
                    .unwrap()
                    .contains("changed on the device")
            );
        }
    }
}

#[test]
fn queued_reads_cannot_rebind_a_pending_file_or_accept_a_stale_reply() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.device_ui.directory = "/remote/project".into();
    drop(app.update_device(Action::Read("first".into())));
    let generation = app.device_ui.generation;
    drop(app.update_device(Action::Read("second".into())));
    drop(app.update_device(Action::Path("/remote/other".into())));
    assert!(!app.device_ui.can_browse());
    drop(app.update_device(Action::Browse));
    assert_eq!(app.device_ui.generation, generation);
    assert!(app.device_ui.queued_browse_caption().is_none());
    assert!(app.device_ui.file.is_none());
    drop(app.update_device(Action::Loaded {
        generation: generation.wrapping_add(1),
        result: Ok(Reply::Text("wrong".into())),
    }));
    assert!(app.device_ui.busy);
    drop(app.update_device(Action::Loaded {
        generation,
        result: Ok(Reply::Text("first content".into())),
    }));
    assert_eq!(app.device_ui.file, Some("first".into()));
    assert_eq!(app.device_ui.original, "first content");
    assert!(!app.device_ui.busy);
    assert_eq!(app.device_ui.path, "/remote/other");
    drop(app.update_device(Action::Read("second".into())));
    let generation = app.device_ui.generation;
    drop(app.update_device(Action::Loaded {
        generation,
        result: Err("unreadable".into()),
    }));
    assert_eq!(app.device_ui.file, Some("first".into()));
    assert_eq!(app.device_ui.original, "first content");
}

#[test]
fn device_windows_offer_to_resume_the_devices_conversations() {
    const CHILD: &str = "CAGENTS_TEST_REMOTE_RESUME";
    const TEST: &str =
        "app::device_ui::tests::device_windows_offer_to_resume_the_devices_conversations";
    let resume = |entries: &[(String, String, Message)]| {
        entries
            .iter()
            .any(|(_, _, message)| matches!(message, Message::ResumeConversation(_)))
    };
    let device_only = std::path::Path::new("/srv/cagents-test-only-on-the-device");
    if std::env::var_os(CHILD).is_none() {
        // A local window offers it everywhere, and finds a folder gone
        // by looking for it here.
        let app = super::super::tests::context_inspector_test_app(false);
        assert!(app.directory_gone(device_only));
        assert!(resume(&app.palette_entries()));
        assert!(
            chrome_ui::new_tab_choices()
                .any(|(_, kind, _)| matches!(kind, chrome_ui::NewTab::Resume))
        );
        let root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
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
    crate::device::save(crate::device::Device {
        name: "resume-test".into(),
        host: "build-host".into(),
        executable: "cagents".into(),
    })
    .unwrap();
    crate::device::select(Some("resume-test")).unwrap();
    // The device's daemon reads its histories (#688), so a device window
    // offers Resume conversation wherever a local one does.
    let mut app = super::super::tests::context_inspector_test_app(false);
    assert!(resume(&app.palette_entries()));
    assert!(
        chrome_ui::new_tab_choices().any(|(_, kind, _)| matches!(kind, chrome_ui::NewTab::Resume))
    );
    // A device's folder exists there, not here: it is gone only once the
    // device says so.
    let mut recipe = super::super::tests::launch_recipe("/var/tmp");
    recipe.working_directory = device_only.to_path_buf();
    let launch = crate::chat::Launch {
        provider: crate::agent::Provider::Claude,
        recipe,
        session_id: Some("a1b2c3d4-1111-4111-8111-123456789abc".into()),
        draft_model: None,
    };
    // Missing here too, yet its Claude history stays live until the
    // device reports the folder gone.
    assert!(launch.needs_read_only_history());
    assert!(!app.directory_gone(device_only));
    assert!(!app.reads_history_only(&launch));
    app.resume_ui.missing.insert(device_only.to_path_buf());
    assert!(app.directory_gone(device_only));
    assert!(app.reads_history_only(&launch));
}

#[test]
fn device_project_discovery_waits_for_the_writer_and_can_be_cancelled() {
    for cancel in [false, true] {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (send, queued) = workspace_model_sync::test_model_channel();
        app.workspace_model_tx = send;
        app.workspace_model.identity = uuid::Uuid::new_v4();
        let path = PathBuf::from("/srv/project");
        let key = path.join(".git");
        app.device_ui.generation = 1;
        app.device_ui.open = true;
        app.device_ui.choosing = true;
        app.device_ui.busy = true;
        app.device_ui.pending = Some(Operation::Discover { path: path.clone() });
        app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));

        drop(app.update_device(Action::Loaded {
            generation: 1,
            result: Ok(Reply::Project {
                path,
                key: key.clone(),
                kind: ProjectKind::Git,
            }),
        }));
        assert!(app.device_ui.open && app.device_ui.choosing);
        assert!(app.device_ui.entering.is_none());
        assert!(queued.try_recv().is_err());
        assert_eq!(
            app.device_ui.opening_caption().as_deref(),
            Some("Opening project…")
        );
        if cancel {
            drop(app.update_device(Action::Close));
            assert_eq!(app.device_ui.opening_caption(), None);
        }

        app.set_workspace_reopening(None);
        drop(app.resume_device_workspace_open());
        if cancel {
            assert!(!app.device_ui.open && !app.device_ui.choosing);
        } else {
            let request = queued.try_recv_request().unwrap();
            assert!(
                matches!(&request.edit, crate::workspace_model::ModelEdit::OpenProject { repository, .. } if *repository == key)
            );
            assert!(request.reopen.is_none());
            assert!(app.device_ui.open && app.device_ui.choosing && app.device_ui.busy);
            accept_device_project_pick(&mut app, request);
            assert!(!app.device_ui.open && !app.device_ui.choosing);
        }
        drop(app.resume_device_workspace_open());
        assert!(queued.try_recv().is_err());
    }
}

#[test]
fn device_discovery_keeps_the_close_seen_before_waiting_for_the_writer() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let (send, queued) = workspace_model_sync::test_model_channel();
    app.workspace_model_tx = send;
    let registry = uuid::Uuid::new_v4();
    let path = PathBuf::from("/srv/project");
    let key = path.join(".git");
    let first = crate::workspace_model::WorkspaceModel {
        identity: registry,
        sequence: 3,
        closed_projects: vec![key.clone()],
        ..Default::default()
    };
    assert!(app.install_workspace_model_snapshot(first.clone()));
    app.device_ui.open = true;
    app.device_ui.choosing = true;
    app.device_ui.path = path.display().to_string();
    drop(app.update_device(Action::OpenProject));
    let generation = app.device_ui.generation;
    app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));
    drop(app.update_device(Action::Loaded {
        generation,
        result: Ok(Reply::Project {
            path,
            key: key.clone(),
            kind: ProjectKind::Git,
        }),
    }));
    assert!(queued.try_recv().is_err());

    assert!(
        app.install_workspace_model_snapshot(crate::workspace_model::WorkspaceModel {
            sequence: 10,
            ..first
        })
    );
    app.set_workspace_reopening(None);
    drop(app.resume_device_workspace_open());
    let request = queued.try_recv_request().unwrap();
    assert!(
        matches!(request.edit, crate::workspace_model::ModelEdit::ReopenProject { repository, .. } if repository == key)
    );
    assert_eq!(
        request.reopen.unwrap().observed_close,
        crate::workspace_model::ProjectCloseObservation {
            registry,
            through: 3
        },
    );
}

#[test]
fn chooser_keeps_folder_edits_when_the_home_listing_arrives() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    drop(app.update_device(Action::ChooseProject));
    assert!(app.device_ui.choosing && app.device_ui.busy);
    drop(app.update_device(Action::Path("/remote/my project/".into())));
    drop(app.update_device(Action::Loaded {
        generation: app.device_ui.generation,
        result: Ok(Reply::Directory {
            path: "/remote/home".into(),
            entries: vec![crate::device_service::Entry {
                name: "projects".into(),
                directory: true,
                symlink: false,
            }],
        }),
    }));
    assert_eq!(app.device_ui.directory, Path::new("/remote/home"));
    assert_eq!(app.device_ui.entries[0].name, "projects");
    assert_eq!(app.device_ui.path, "/remote/my project/");
    assert!(!app.device_ui.busy);
}

#[test]
fn chooser_and_files_browse_the_latest_submitted_folder_after_a_directory_read() {
    for (open, first_result) in [
        (Action::ChooseProject, Err("Home unavailable".into())),
        (
            Action::Open,
            Ok(Reply::Directory {
                path: "/remote/home".into(),
                entries: Vec::new(),
            }),
        ),
    ] {
        let mut app = super::super::tests::context_inspector_test_app(false);
        drop(app.update_device(open));
        assert!(app.device_ui.can_browse());
        let home_generation = app.device_ui.generation;
        for path in ["/remote/first", "/remote/second/"] {
            drop(app.update_device(Action::Path(path.into())));
            drop(app.update_device(Action::Browse));
            assert_eq!(app.device_ui.generation, home_generation);
        }
        drop(app.update_device(Action::Path("/remote/third".into())));
        drop(app.update_device(Action::Loaded {
            generation: home_generation,
            result: first_result,
        }));
        let browse_generation = app.device_ui.generation;
        assert_ne!(browse_generation, home_generation);
        assert!(
            matches!(&app.device_ui.pending, Some(Operation::List { path })
            if path.as_os_str() == "/remote/second/")
        );
        assert!(app.device_ui.notice.is_none());
        assert_eq!(app.device_ui.path, "/remote/third");

        drop(app.update_device(Action::Loaded {
            generation: browse_generation,
            result: Ok(Reply::Directory {
                path: "/remote/second".into(),
                entries: Vec::new(),
            }),
        }));
        assert_eq!(app.device_ui.directory, Path::new("/remote/second"));
        assert_eq!(app.device_ui.path, "/remote/third");
        assert!(!app.device_ui.busy);
    }
}

#[test]
fn a_late_window_reply_cannot_let_browse_swallow_a_commit_result() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.device_ui.directory = "/remote/project".into();
    drop(app.update_device(Action::OpenIn {
        path: Some("/remote/project".into()),
        panel: Panel::Changes,
    }));
    let listing = app.device_ui.generation;
    // Replay the reply independently of the window-open admission guard.
    drop(app.update_device(Action::DeviceOpened {
        device: "other-device".into(),
        result: Ok(None),
        replace: false,
        source_token: None,
    }));
    drop(app.update_device(Action::CommitMessage("Fix startup".into())));
    let commit = Action::Git(GitOperation::Commit {
        message: "Fix startup".into(),
    });
    drop(app.update_device(commit.clone()));
    drop(app.update_device(Action::Path("/remote/queued".into())));
    drop(app.update_device(Action::Browse));
    drop(app.update_device(Action::Loaded {
        generation: listing,
        result: Ok(Reply::Directory {
            path: "/remote/project".into(),
            entries: Vec::new(),
        }),
    }));
    assert!(
        matches!(&app.device_ui.pending, Some(Operation::List { path })
        if path == Path::new("/remote/queued"))
    );
    drop(app.update_device(Action::Loaded {
        generation: app.device_ui.generation,
        result: Ok(Reply::Directory {
            path: "/remote/queued".into(),
            entries: Vec::new(),
        }),
    }));
    drop(app.update_device(Action::Loaded {
        generation: app.device_ui.generation,
        result: Ok(Reply::Text("Git status".into())),
    }));

    drop(app.update_device(commit));
    let committing = app.device_ui.generation;
    drop(app.update_device(Action::Path("/remote/later".into())));
    drop(app.update_device(Action::Browse));
    drop(app.update_device(Action::Loaded {
        generation: committing,
        result: Ok(Reply::Text("Committed".into())),
    }));
    assert_eq!(app.device_ui.output, "Committed");
    assert!(app.device_ui.commit_message.is_empty());
    assert!(!app.device_ui.busy);
    assert!(app.device_ui.pending.is_none());
}

#[test]
fn a_device_configuration_reply_does_not_unlock_a_pending_operation() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    drop(app.update_device(Action::OpenAt("/remote/project".into())));
    drop(app.update_device(Action::ConfigSaved(Err("Save failed".into()))));
    assert!(app.device_ui.busy);
    assert_eq!(app.device_ui.notice.as_deref(), Some("Save failed"));
}

#[test]
fn reopening_the_chooser_clears_old_folders_during_home_and_queued_reads() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    drop(app.update_device(Action::ChooseProject));
    drop(app.update_device(Action::Loaded {
        generation: app.device_ui.generation,
        result: Ok(Reply::Directory {
            path: "/remote/old".into(),
            entries: vec![crate::device_service::Entry {
                name: "old-folder".into(),
                directory: true,
                symlink: false,
            }],
        }),
    }));
    drop(app.update_device(Action::Close));
    drop(app.update_device(Action::ChooseProject));
    assert!(app.device_ui.entries.is_empty());
    drop(app.update_device(Action::Path("/remote/new".into())));
    drop(app.update_device(Action::Browse));
    drop(app.update_device(Action::Loaded {
        generation: app.device_ui.generation,
        result: Ok(Reply::Directory {
            path: "/remote/home".into(),
            entries: vec![crate::device_service::Entry {
                name: "home-folder".into(),
                directory: true,
                symlink: false,
            }],
        }),
    }));
    assert!(app.device_ui.busy);
    assert!(app.device_ui.entries.is_empty());
}

#[test]
fn a_failed_home_read_leaves_no_parent_in_a_reopened_chooser() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.device_ui.directory = "/remote/old/folder".into();
    drop(app.update_device(Action::ChooseProject));
    drop(app.update_device(Action::Loaded {
        generation: app.device_ui.generation,
        result: Err("Home unavailable".into()),
    }));
    assert!(app.device_ui.directory.parent().is_none());
    assert_eq!(app.device_ui.notice.as_deref(), Some("Home unavailable"));
}

#[test]
fn submitting_the_folder_already_loading_drops_the_queued_browse() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    drop(app.update_device(Action::OpenAt("/remote/loading".into())));
    let generation = app.device_ui.generation;
    drop(app.update_device(Action::Path("/remote/queued".into())));
    drop(app.update_device(Action::Browse));
    assert_eq!(
        app.device_ui.queued_browse_caption().as_deref(),
        Some("Waiting to go to queued…")
    );
    drop(app.update_device(Action::Path("/remote/loading/".into())));
    drop(app.update_device(Action::Browse));
    drop(app.update_device(Action::Loaded {
        generation,
        result: Ok(Reply::Directory {
            path: "/remote/loading".into(),
            entries: Vec::new(),
        }),
    }));
    assert_eq!(app.device_ui.generation, generation);
    assert_eq!(app.device_ui.path, "/remote/loading");
    assert!(!app.device_ui.busy);
}

#[test]
fn an_empty_files_path_does_not_replace_a_queued_browse_or_start_a_read() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    drop(app.update_device(Action::Open));
    drop(app.update_device(Action::Path("/remote/projects".into())));
    drop(app.update_device(Action::Browse));
    drop(app.update_device(Action::Path(String::new())));
    drop(app.update_device(Action::Browse));
    assert_eq!(
        app.device_ui.queued_browse_caption().as_deref(),
        Some("Waiting to go to projects…")
    );

    drop(app.update_device(Action::Close));
    drop(app.update_device(Action::Browse));
    assert!(app.device_ui.pending.is_none());
}

#[test]
fn cancelling_the_chooser_abandons_its_queued_browse() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    drop(app.update_device(Action::ChooseProject));
    let home_generation = app.device_ui.generation;
    drop(app.update_device(Action::Path("/remote/queued".into())));
    drop(app.update_device(Action::Browse));
    drop(app.update_device(Action::Close));
    drop(app.update_device(Action::Loaded {
        generation: home_generation,
        result: Ok(Reply::Directory {
            path: "/remote/home".into(),
            entries: Vec::new(),
        }),
    }));
    assert!(!app.device_ui.open && !app.device_ui.busy);
    assert!(app.device_ui.pending.is_none() && app.device_ui.directory_read.is_none());
}

/// Closes the open dialog and returns the device project entry its
/// closing releases.
/// The one device project entry `task` releases.
fn released_entry(task: Task<Message>) -> Message {
    let entries = super::super::tests::ready_app_messages(task)
        .into_iter()
        .filter(|message| matches!(message, Message::EnterDeviceProject))
        .collect::<Vec<_>>();
    let [entry] = <[Message; 1]>::try_from(entries).expect("the entry is released once");
    entry
}

/// The entry closing the open dialog releases.
fn released_device_entry(app: &mut Cagents) -> Message {
    released_entry(app.update(Message::CancelDialog))
}

/// A device project, `demo`, whose main checkout the device has listed.
struct ListedProject {
    id: ProjectId,
    key: PathBuf,
    main: PathBuf,
}

impl ListedProject {
    fn install(app: &mut Cagents) -> Self {
        let key = PathBuf::from("/srv/device-only/demo/.git");
        let main = PathBuf::from("/srv/device-only/demo");
        let id = ProjectId::new();
        let mut project = SidebarProject::new(
            id,
            RepositoryId(id.as_uuid()),
            "demo".into(),
            key.clone(),
            Vec::new(),
            Vec::new(),
        );
        project.primary = Some(main.clone());
        project.worktrees = vec![SidebarWorktree::from_repository(
            &WorktreeRecord {
                id: crate::repository::stable_worktree_id(&main),
                path: main.clone(),
                branch: Some("refs/heads/main".into()),
                head_oid: None,
                detached: false,
                bare: false,
                lock: crate::repository::WorktreeLock::default(),
                prunable_reason: None,
                created_at_unix_ms: None,
            },
            None,
        )]
        .into();
        app.sidebar_model.projects.push(project);
        Self { id, key, main }
    }

    /// The user has just chosen its main checkout in the chooser.
    fn choose(&self, app: &mut Cagents) {
        app.device_ui.entering = Some(ProjectEntry {
            repository: self.key.clone(),
            path: self.main.clone(),
            kind: ProjectEntryKind::Choose,
            held_registry: None,
        });
    }
}

/// Whether the window has said `message`, now or in its notice history.
fn noticed(app: &Cagents, message: &str) -> bool {
    app.status
        .iter()
        .chain(app.notices.entries.iter().map(|entry| &entry.notice))
        .any(|notice| notice.message == message)
}

fn queued_entries(app: &Cagents) -> usize {
    app.deferred_navigation
        .iter()
        .filter(|message| matches!(message, Message::EnterDeviceProject))
        .count()
}

/// A listed device project waits only for a dialog or a save, as a local
/// open does: unsaved edits in the focused pane don't hold it back, and
/// a project gone meanwhile takes its entry with it.
#[test]
fn a_listed_device_project_waits_only_for_a_dialog() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    super::super::tests::insert_dirty_repository(&mut app, card);
    let project = ListedProject::install(&mut app);
    let workspace_before = app.active_workspace.clone();

    // Under a dialog the entry waits, once however often it is tried,
    // and the window stays where it is.
    project.choose(&mut app);
    app.resume_ui.open = true;
    drop(app.enter_chosen_device_project());
    drop(app.enter_chosen_device_project());
    assert!(app.device_ui.entering.is_some());
    assert_eq!(queued_entries(&app), 1);
    assert_eq!(app.active_workspace, workspace_before);
    // Closing the dialog releases it, though the focused pane is still
    // unsaved, and the window moves to the project.
    let replay = released_device_entry(&mut app);
    assert!(matches!(&app.cards[&card], CardRuntime::Repository(runtime) if runtime.is_dirty()));
    assert_eq!(queued_entries(&app), 0);
    drop(app.update(replay));
    assert!(app.device_ui.entering.is_none());
    assert_eq!(queued_entries(&app), 0);
    assert_eq!(
        app.active_workspace.as_deref(),
        Some(project.main.as_path())
    );

    // A project removed while its entry waited is not entered later.
    project.choose(&mut app);
    app.resume_ui.open = true;
    drop(app.enter_chosen_device_project());
    app.sidebar_model.projects.clear();
    let replay = released_device_entry(&mut app);
    drop(app.update(replay));
    assert!(app.device_ui.entering.is_none());
}

/// Unsaved edits alone never hold the entry: the window moves at once.
#[test]
fn unsaved_edits_alone_do_not_hold_a_device_project_entry() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    super::super::tests::insert_dirty_repository(&mut app, card);
    let project = ListedProject::install(&mut app);
    assert_ne!(
        app.active_workspace.as_deref(),
        Some(project.main.as_path())
    );
    project.choose(&mut app);
    drop(app.enter_chosen_device_project());
    assert!(app.device_ui.entering.is_none());
    assert_eq!(queued_entries(&app), 0);
    assert_eq!(
        app.active_workspace.as_deref(),
        Some(project.main.as_path())
    );
}

/// A save in flight in the focused pane holds the entry until it
/// settles. The durability warning the save leaves still guards the pane,
/// but not the entry.
#[test]
fn a_save_in_flight_holds_a_device_project_entry_until_it_settles() {
    use crate::repository_widget::RepositoryRuntime;

    // The settled save reloads the pane's diff on the runtime.
    let executor = super::super::tests::current_thread_runtime();
    let _entered = executor.enter();
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let (runtime, saved) = RepositoryRuntime::post_persist_failure_fixture(card);
    app.cards
        .insert(card, CardRuntime::Repository(Box::new(runtime)));
    let project = ListedProject::install(&mut app);
    let workspace_before = app.active_workspace.clone();
    project.choose(&mut app);
    drop(app.enter_chosen_device_project());
    assert!(app.device_ui.entering.is_some());
    assert_eq!(queued_entries(&app), 1);
    assert_eq!(app.active_workspace, workspace_before);

    let replay = released_entry(app.update(Message::Repository(saved)));
    assert!(matches!(
        &app.cards[&card],
        CardRuntime::Repository(runtime) if !runtime.is_saving() && runtime.blocks_navigation()
    ));
    assert_eq!(queued_entries(&app), 0);
    drop(app.update(replay));
    assert!(app.device_ui.entering.is_none());
    assert_eq!(
        app.active_workspace.as_deref(),
        Some(project.main.as_path())
    );
}

/// An entry held while the window changed workspaces is not entered in
/// the other one; the window says to open the project again.
#[test]
fn a_workspace_change_while_held_drops_the_device_project_entry() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let project = ListedProject::install(&mut app);
    let workspace_before = app.active_workspace.clone();
    project.choose(&mut app);
    app.resume_ui.open = true;
    drop(app.enter_chosen_device_project());
    assert_eq!(queued_entries(&app), 1);
    app.workspace_model.identity = uuid::Uuid::new_v4();
    let replay = released_device_entry(&mut app);
    drop(app.update(replay));
    assert!(app.device_ui.entering.is_none());
    assert_eq!(app.active_workspace, workspace_before);
    assert!(noticed(
        &app,
        "Your projects changed meanwhile. Open the project again."
    ));
}

/// A read of the project failing while its entry is held drops the
/// entry: a later replay, or reload, enters nothing, and the failure is
/// what the window says.
#[test]
fn a_read_failing_while_held_drops_the_device_project_entry() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let project = ListedProject::install(&mut app);
    let workspace_before = app.active_workspace.clone();
    project.choose(&mut app);
    app.resume_ui.open = true;
    drop(app.enter_chosen_device_project());
    assert_eq!(queued_entries(&app), 1);
    app.repository_load.generations.insert(project.id, 7);
    drop(app.device_project_loaded(
        project.id,
        7,
        Err(ReadFailure::Failed("Git refused the listing".into())),
    ));
    assert!(app.device_ui.entering.is_none());
    let replay = released_device_entry(&mut app);
    drop(app.update(replay));
    assert_eq!(app.active_workspace, workspace_before);
    assert!(noticed(&app, "Git refused the listing"));
}

/// A worktree created from a branch on the device is entered once the
/// project's own listing names it. Another project's read settling in
/// between, with the older listing still in the sidebar, neither enters
/// it nor says it has gone.
#[test]
fn a_created_device_worktree_waits_for_its_own_listing() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let project = ListedProject::install(&mut app);
    let other = ProjectId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        other,
        RepositoryId(other.as_uuid()),
        "other".into(),
        PathBuf::from("/srv/device-only/other/.git"),
        Vec::new(),
        Vec::new(),
    ));
    let linked = project.main.join(".worktrees/topic");
    let workspace_before = app.active_workspace.clone();
    app.device_ui.open = true;
    app.device_ui.worktree_source = Some(WorktreeSource {
        project_id: project.id,
        repository: project.key.clone(),
        main: project.main.clone(),
        base: "main".into(),
        branch: "topic".into(),
        folder: "topic".into(),
        recreates: None,
    });
    drop(app.update_device(Action::CreateWorktreeFromBranch));
    assert!(matches!(
        &app.device_ui.pending,
        Some(Operation::Git {
            operation: GitOperation::CreateWorktreeFromBranch { .. },
            ..
        })
    ));
    let generation = app.device_ui.generation;
    drop(app.update_device(Action::Loaded {
        generation,
        result: Ok(Reply::WorktreeCreated {
            path: linked.clone(),
        }),
    }));
    assert!(!app.device_ui.open);
    assert!(app.sidebar_model.project(project.id).unwrap().reloading);
    assert!(app.device_ui.entering.as_ref().is_some_and(|entry| {
        entry.kind == ProjectEntryKind::CreatedWorktree && entry.path == linked
    }));

    // Another project's listing settles first.
    app.repository_load.generations.insert(other, 50);
    drop(app.device_project_loaded(
        other,
        50,
        Ok(crate::device_service::Navigation {
            repository: PathBuf::from("/srv/device-only/other/.git"),
            worktrees: Vec::new(),
        }),
    ));
    assert!(app.device_ui.entering.is_some());
    assert_eq!(app.active_workspace, workspace_before);
    assert!(!noticed(&app, "The device no longer lists this worktree."));

    // The project's own listing names the new worktree: it opens.
    let generation = app.repository_load.generations[&project.id];
    let row = |path: &Path, branch: &str| crate::device_service::NavigationWorktree {
        path: path.to_path_buf(),
        branch: Some(format!("refs/heads/{branch}")),
        ..Default::default()
    };
    drop(app.device_project_loaded(
        project.id,
        generation,
        Ok(crate::device_service::Navigation {
            repository: project.key.clone(),
            worktrees: vec![row(&project.main, "main"), row(&linked, "topic")],
        }),
    ));
    assert!(app.device_ui.entering.is_none());
    assert_eq!(app.active_workspace.as_deref(), Some(linked.as_path()));
}

/// Device tools delete a worktree the sidebar doesn't list yet in the same
/// dialog as its row would, once the device has listed it. No name reaches
/// Git unasked.
#[test]
fn a_device_worktree_named_before_its_listing_is_asked_about() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let project = ListedProject::install(&mut app);
    let linked = project.main.join(".worktrees/topic");
    let remove = |app: &mut Cagents, directory: &Path, name: &str| {
        app.device_ui.open = true;
        app.device_ui.busy = false;
        app.device_ui.directory = directory.to_path_buf();
        drop(app.update_device(Action::Git(GitOperation::RemoveWorktree {
            name: name.into(),
        })));
        assert!(app.device_ui.pending.is_none(), "{name}");
    };
    let row = |path: &Path, branch: &str| crate::device_service::NavigationWorktree {
        path: path.to_path_buf(),
        branch: Some(format!("refs/heads/{branch}")),
        ..Default::default()
    };
    let list = |app: &mut Cagents, worktrees| {
        let generation = app.repository_load.generations[&project.id];
        drop(app.device_project_loaded(
            project.id,
            generation,
            Ok(crate::device_service::Navigation {
                repository: project.key.clone(),
                worktrees,
            }),
        ));
        assert!(app.device_ui.entering.is_none());
    };

    // Neither a name that can't be one nor a folder that is no open project
    // reads anything; the tools stay and say why.
    for (directory, name) in [
        (project.main.as_path(), "../topic"),
        (Path::new("/srv/device-only/elsewhere"), "topic"),
    ] {
        remove(&mut app, directory, name);
        assert!(app.device_ui.open, "{name}");
        assert!(app.device_ui.notice.take().is_some(), "{name}");
        assert!(app.device_ui.entering.is_none(), "{name}");
    }

    // A name the device doesn't list either is only said to be missing.
    let workspace_before = app.active_workspace.clone();
    remove(&mut app, &project.main, "topic");
    assert!(!app.device_ui.open);
    assert!(app.sidebar_model.project(project.id).unwrap().reloading);
    list(&mut app, vec![row(&project.main, "main")]);
    assert!(!app.project_ui.modal_open());
    assert!(noticed(
        &app,
        "The device lists no worktree with this name in the project."
    ));

    remove(&mut app, &project.main, " topic ");
    assert!(!app.project_ui.modal_open());
    list(
        &mut app,
        vec![row(&project.main, "main"), row(&linked, "topic")],
    );
    assert!(app.project_ui.modal_open());
    assert_eq!(app.active_workspace, workspace_before);
}

#[test]
fn choosing_a_project_on_a_device_closes_once_the_project_opens() {
    const CHILD: &str = "CAGENTS_TEST_REMOTE_CHOOSE_PROJECT";
    const TEST: &str =
        "app::device_ui::tests::choosing_a_project_on_a_device_closes_once_the_project_opens";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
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
    crate::device::save(crate::device::Device {
        name: "chooser-test".into(),
        host: "build-host".into(),
        executable: "cagents".into(),
    })
    .unwrap();
    crate::device::select(Some("chooser-test")).unwrap();
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.workspace_model.identity = uuid::Uuid::new_v4();
    let (publisher, requests) = super::super::workspace_model_sync::test_model_channel();
    app.workspace_model_tx = publisher;
    drop(app.project_workspace(false));
    // Open repository is a project chooser on the device.
    drop(app.update(Message::OpenRepository));
    assert!(app.device_ui.open);
    assert!(app.device_ui.choosing);
    assert_eq!(app.device_ui.panel, Panel::Files);
    let generation = app.device_ui.generation;
    drop(app.update_device(Action::Loaded {
        generation,
        result: Ok(Reply::Directory {
            path: "/srv/device-only".into(),
            entries: vec![
                crate::device_service::Entry {
                    name: "demo".into(),
                    directory: true,
                    symlink: false,
                },
                crate::device_service::Entry {
                    name: "notes.txt".into(),
                    directory: false,
                    symlink: false,
                },
            ],
        }),
    }));
    assert!(app.device_ui.choosing, "browsing keeps the chooser");
    drop(app.update_device(Action::Visit("/srv/device-only/demo".into())));
    let generation = app.device_ui.generation;
    drop(app.update_device(Action::Loaded {
        generation,
        result: Ok(Reply::Directory {
            path: "/srv/device-only/demo".into(),
            entries: Vec::new(),
        }),
    }));
    // A refusal keeps the chooser open and says why.
    drop(app.update_device(Action::OpenProject));
    assert!(matches!(
        &app.device_ui.pending,
        Some(Operation::Discover { path }) if path == Path::new("/srv/device-only/demo")
    ));
    let generation = app.device_ui.generation;
    drop(app.update_device(Action::Loaded {
        generation,
        result: Err("Not a project folder".into()),
    }));
    assert!(app.device_ui.open && app.device_ui.choosing);
    assert_eq!(
        app.device_ui.notice.as_deref(),
        Some("Not a project folder")
    );
    assert_eq!(app.device_ui.opening_caption(), None);
    // Success closes the chooser. A subfolder names its checkout's project.
    drop(app.update_device(Action::Path("/srv/device-only/demo/src  ".into())));
    drop(app.update_device(Action::OpenProject));
    assert!(matches!(
        &app.device_ui.pending,
        Some(Operation::Discover { path }) if path == Path::new("/srv/device-only/demo/src")
    ));
    // It says which folder is opening, as the button named it.
    assert_eq!(
        app.device_ui.opening_caption().as_deref(),
        Some("Opening src…")
    );
    let generation = app.device_ui.generation;
    let key = PathBuf::from("/srv/device-only/demo/.git");
    drop(app.update_device(Action::Loaded {
        generation,
        result: Ok(Reply::Project {
            path: "/srv/device-only/demo/src".into(),
            key: key.clone(),
            kind: ProjectKind::Git,
        }),
    }));
    let request = requests.try_recv_request().unwrap();
    assert!(matches!(
        &request.edit,
        crate::workspace_model::ModelEdit::OpenProject { repository, name, .. }
            if repository == Path::new("/srv/device-only/demo/.git") && name == "demo"
    ));
    assert!(request.reopen.is_none());
    assert!(app.device_ui.open && app.device_ui.choosing && app.device_ui.busy);
    // Still opening while the daemon holds the admitted open.
    assert_eq!(
        app.device_ui.opening_caption().as_deref(),
        Some("Opening src…")
    );
    accept_device_project_pick(&mut app, request);
    assert!(!app.device_ui.open);
    assert!(!app.device_ui.choosing);
    assert_eq!(app.device_ui.opening_caption(), None);
    assert!(!app.device_ui.busy);
    // The chooser is gone, so another dialog can own the window by the
    // time the device lists its checkouts.
    app.resume_ui.open = true;
    let workspace_before = app.active_workspace.clone();
    let focused_before = app.durable.focused;
    let main = PathBuf::from("/srv/device-only/demo");
    let project_id = ProjectId::new();
    *app.sidebar_model.projects = vec![SidebarProject::new(
        project_id,
        RepositoryId(project_id.as_uuid()),
        "demo".into(),
        key.clone(),
        Vec::new(),
        Vec::new(),
    )];
    app.repository_load.generations.insert(project_id, 1);
    drop(app.update(Message::DeviceProjectLoaded {
        project_id,
        generation: 1,
        result: Ok(crate::device_service::Navigation {
            repository: key.clone(),
            worktrees: vec![crate::device_service::NavigationWorktree {
                path: main.clone(),
                branch: Some("refs/heads/main".into()),
                ..Default::default()
            }],
        }),
    }));
    // The checkouts are listed under the dialog, but the window stays put.
    assert_eq!(app.sidebar_model.projects[0].worktrees.len(), 1);
    assert_eq!(app.active_workspace, workspace_before);
    assert_eq!(app.durable.focused, focused_before);
    assert!(app.device_ui.entering.is_some());
    // Closing the dialog releases the entry. A dialog opened before it
    // runs holds it back again.
    let replay = released_device_entry(&mut app);
    app.resume_ui.open = true;
    drop(app.update(replay));
    assert_eq!(app.active_workspace, workspace_before);
    assert!(app.device_ui.entering.is_some());
    // Once the window is free, it enters the checkout holding the chosen
    // folder, with a pane, as a local open does.
    let replay = released_device_entry(&mut app);
    drop(app.update(replay));
    assert!(app.device_ui.entering.is_none());
    assert_eq!(app.active_workspace.as_deref(), Some(main.as_path()));
    let focused = app.durable.focused.expect("the entered project has a pane");
    let card = app.durable.cards.iter().find(|card| card.id == focused);
    assert!(
        card.is_some_and(|card| match &card.kind {
            CardKind::Terminal(session) => session.launch.working_directory == main,
            CardKind::Chat(session) => session.launch.recipe.working_directory == main,
            _ => false,
        }),
        "{card:?}"
    );
    // A later reload enters nothing again.
    let cards = app.durable.cards.len();
    app.repository_load.generations.insert(project_id, 2);
    drop(app.device_project_loaded(
        project_id,
        2,
        Ok(crate::device_service::Navigation {
            repository: key.clone(),
            worktrees: vec![crate::device_service::NavigationWorktree {
                path: main.clone(),
                branch: Some("refs/heads/main".into()),
                ..Default::default()
            }],
        }),
    ));
    assert_eq!(app.durable.cards.len(), cards);
    // Choosing a folder the device already listed enters it at once: the
    // chooser closing doesn't hold back its own entry.
    drop(app.update(Message::OpenRepository));
    let generation = app.device_ui.generation;
    drop(app.update_device(Action::Loaded {
        generation,
        result: Ok(Reply::Directory {
            path: main.clone(),
            entries: Vec::new(),
        }),
    }));
    drop(app.update_device(Action::Path(main.display().to_string())));
    drop(app.update_device(Action::OpenProject));
    let generation = app.device_ui.generation;
    drop(app.update_device(Action::Loaded {
        generation,
        result: Ok(Reply::Project {
            path: main.clone(),
            key: key.clone(),
            kind: ProjectKind::Git,
        }),
    }));
    // Entering the project before published edits of its own.
    let pick = std::iter::from_fn(|| requests.try_recv_request().ok())
        .find(|request| request.device_project_pick.is_some())
        .expect("the choice asks to open the project");
    accept_device_project_pick(&mut app, pick);
    assert!(!app.device_ui.open);
    assert!(app.device_ui.entering.is_none());
    assert!(
        !app.deferred_navigation
            .iter()
            .any(|message| matches!(message, Message::EnterDeviceProject))
    );
    // The chooser starts at home again, and Cancel works while it lists.
    drop(app.update(Message::OpenRepository));
    assert!(app.device_ui.choosing && app.device_ui.busy);
    assert!(matches!(
        &app.device_ui.pending,
        Some(Operation::List { path }) if path != Path::new("/srv/device-only/demo/src")
    ));
    assert!(app.device_ui.can_close());
    let abandoned = app.device_ui.generation;
    drop(app.update_device(Action::Close));
    assert!(!app.device_ui.open && !app.device_ui.busy && !app.device_ui.choosing);
    drop(app.update_device(Action::Loaded {
        generation: abandoned,
        result: Ok(Reply::Directory {
            path: "/late".into(),
            entries: Vec::new(),
        }),
    }));
    assert!(!app.device_ui.open, "a late listing reopens nothing");
    // Browsing the device afterwards is the ordinary file browser.
    drop(app.update_device(Action::OpenIn {
        path: Some("/srv/device-only/demo".into()),
        panel: Panel::Files,
    }));
    assert!(app.device_ui.open);
    assert!(!app.device_ui.choosing);
}

/// Escape returns the keyboard to the device control that opened its
/// menu; a press outside the menu leaves it where the press put it.
#[test]
fn dismissing_the_device_menu_returns_to_its_control() {
    use crate::app::tests::task_focuses;
    let mut app = super::super::tests::context_inspector_test_app(false);
    let control = widget::Id::new(MENU_CONTROL_ID);
    let dismiss = || {
        let Message::ChromeUi(dismiss) = chrome_ui::Popup::Device.close().dismiss() else {
            unreachable!("a chrome popup dismisses through the chrome");
        };
        dismiss
    };
    drop(app.update_device(Action::Menu(true)));
    assert!(app.device_menu_open());
    let task = app.update_chrome(dismiss());
    assert!(!app.device_menu_open());
    assert_eq!(task_focuses(task, &control), (true, false));
    let task = app.update_chrome(dismiss());
    assert_eq!(
        task_focuses(task, &control),
        (false, true),
        "already closed"
    );
    drop(app.update_device(Action::Menu(true)));
    drop(app.update_chrome(chrome_ui::Action::Close));
    assert!(!app.device_menu_open(), "a press outside");
    drop(app.update_device(Action::Menu(true)));
    let task = app.update_device(Action::Menu(false));
    assert_eq!(task_focuses(task, &control), (true, false), "its control");
    let task = app.update_device(Action::Menu(false));
    assert_eq!(
        task_focuses(task, &control),
        (false, true),
        "already closed"
    );
}

#[test]
fn relay_statuses_update_device_menu_without_closing_it() {
    use crate::device_trust::RelayState;
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.device_ui.set_devices(vec![
        crate::device::Device {
            name: "buildbox".into(),
            host: "build.example".into(),
            executable: String::new(),
        },
        crate::device::Device {
            name: "lab".into(),
            host: "marvin@lab-gpu-01.internal.example".into(),
            executable: String::new(),
        },
        crate::device::Device {
            name: "legacy".into(),
            host: "legacy.example".into(),
            executable: String::new(),
        },
    ]);
    drop(app.update_device(Action::Menu(true)));
    assert!(app.device_menu_open());
    let generation = app.device_ui.relay_status_generation;

    let statuses = BTreeMap::from([
        ("buildbox".into(), RelayState::Connected),
        (
            "lab".into(),
            RelayState::BackingOff {
                reason: "connection refused".into(),
            },
        ),
        ("legacy".into(), RelayState::NeedsUpdate),
    ]);
    // Stale responses from an earlier menu open must be ignored.
    drop(app.update_device(Action::RelayStatusesLoaded {
        generation: generation.wrapping_sub(1),
        statuses: BTreeMap::from([("buildbox".into(), RelayState::Connecting)]),
    }));
    assert!(app.device_ui.relay_statuses.is_empty());

    drop(app.update_device(Action::RelayStatusesLoaded {
        generation,
        statuses: statuses.clone(),
    }));
    assert!(
        app.device_menu_open(),
        "loading relay statuses must not close the open device menu"
    );
    assert_eq!(app.device_ui.relay_statuses, statuses);
    assert_eq!(
        relay_state_caption(&RelayState::Connected),
        "Relay connected"
    );
    assert_eq!(
        relay_state_caption(&RelayState::Connecting),
        "Relay connecting…"
    );
    assert_eq!(
        relay_state_caption(&RelayState::BackingOff {
            reason: "err".into()
        }),
        "Relay retrying"
    );
    assert_eq!(
        relay_state_caption(&RelayState::NeedsUpdate),
        "Device needs update"
    );
    assert_eq!(
        relay_state_detail(&RelayState::BackingOff {
            reason: "connection refused".into(),
        })
        .as_deref(),
        Some("Relay failed: connection refused")
    );
    assert_eq!(
        relay_state_detail(&RelayState::NeedsUpdate).as_deref(),
        Some("Update cagents on this device to relay agent mail")
    );
    assert_eq!(relay_state_detail(&RelayState::Connected), None);
    // Smoke-build the popover view tree with all states populated.
    let _ = app.device_popover();
}

fn disconnected(detail: &str) -> ReadFailure {
    ReadFailure::Disconnected {
        device: "amd".into(),
        detail: detail.into(),
    }
}

/// Runs `future` on a clock that moves only when every task waits, so
/// the retry waits are exact rather than timed.
fn run<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(future)
}

/// A read that loses its connection is sent again with growing waits,
/// and a reset that passes leaves no error behind.
#[test]
fn a_lost_device_read_is_sent_again_until_it_is_answered() {
    let attempts = std::cell::Cell::new(0);
    let result = run(read_with_retry(
        &CancellationToken::new(),
        Duration::from_millis(1),
        Duration::from_secs(5),
        || {
            attempts.set(attempts.get() + 1);
            let attempt = attempts.get();
            async move {
                if attempt < 3 {
                    Err(disconnected("Connection reset by peer (os error 104)"))
                } else {
                    Ok(attempt)
                }
            }
        },
    ));
    assert_eq!(result, Ok(3));
}

/// The device's answer is not a lost connection and is not sent again,
/// nor is a read a newer one superseded, and a loss that outlasts the
/// budget is returned as one.
#[test]
fn only_a_lost_connection_within_its_budget_is_retried() {
    let count = |cancelled: bool, budget: Duration, failure: ReadFailure| {
        let attempts = std::cell::Cell::new(0);
        let cancellation = CancellationToken::new();
        if cancelled {
            cancellation.cancel();
        }
        let result = run(read_with_retry(
            &cancellation,
            Duration::from_millis(10),
            budget,
            || {
                attempts.set(attempts.get() + 1);
                let failure = failure.clone();
                async move { Err::<(), _>(failure) }
            },
        ));
        assert_eq!(result, Err(failure));
        attempts.get()
    };
    let answer = ReadFailure::Failed("fatal: not a git repository".into());
    assert_eq!(count(false, Duration::from_secs(5), answer), 1);
    assert_eq!(
        count(true, Duration::from_secs(5), disconnected("reset")),
        1
    );
    // Waits of 10, 20, 40 and 80 ms fit a 200 ms budget; 160 more would
    // not.
    assert_eq!(
        count(false, Duration::from_millis(200), disconnected("reset")),
        5
    );
}

/// A read superseded while it waits to be sent again is not sent again.
#[test]
fn a_read_superseded_during_its_wait_is_not_sent_again() {
    let attempts = std::cell::Cell::new(0);
    let cancellation = CancellationToken::new();
    let result = run(async {
        let superseding = cancellation.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            superseding.cancel();
        });
        read_with_retry(
            &cancellation,
            Duration::from_millis(10),
            Duration::from_secs(5),
            || {
                attempts.set(attempts.get() + 1);
                async { Err::<(), _>(disconnected("reset")) }
            },
        )
        .await
    });
    assert_eq!(result, Err(disconnected("reset")));
    assert_eq!(attempts.get(), 1);
}

/// A project whose read kept losing the connection says so in words, not
/// as an OS error, keeps the transport's text for the notice's details,
/// and is probed until a read succeeds.
#[test]
fn a_lost_connection_reads_plainly_and_is_probed_until_it_returns() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let project_id = ProjectId::new();
    let repository = PathBuf::from("/srv/device-only/repositories");
    *app.sidebar_model.projects = vec![SidebarProject::new(
        project_id,
        RepositoryId(project_id.as_uuid()),
        "repositories".into(),
        repository.clone(),
        Vec::new(),
        Vec::new(),
    )];
    app.repository_load.generations.insert(project_id, 1);
    let detail = "I/O error while transferring IPC frame: Connection reset by peer (os error 104)";
    drop(app.device_project_loaded(project_id, 1, Err(disconnected(detail))));
    let project = app.sidebar_model.project(project_id).unwrap();
    assert_eq!(
        project.unreachable.as_deref(),
        Some("lost the connection to amd")
    );
    let notice = app.status.as_ref().unwrap();
    assert_eq!(
        notice.message,
        "Couldn’t read project repositories: lost the connection to amd"
    );
    assert_eq!(notice.details.as_deref(), Some(detail));
    assert!(app.device_ui.disconnected.contains(&project_id));

    // The probe failing again while the device is away doesn't
    // raise the notice again over whatever came since.
    app.status = Some(TransientNotice::warning(
        Raised::Background,
        "Something else",
    ));
    app.repository_load.generations.insert(project_id, 2);
    drop(app.device_project_loaded(project_id, 2, Err(disconnected(detail))));
    assert_eq!(app.status.as_ref().unwrap().message, "Something else");
    // But one someone asked for with Try again says why it failed.
    app.sidebar_model.projects[0].reloading = true;
    app.repository_load.generations.insert(project_id, 2);
    drop(app.device_project_loaded(project_id, 2, Err(disconnected(detail))));
    assert_eq!(
        app.status.as_ref().unwrap().message,
        "Couldn’t read project repositories: lost the connection to amd"
    );
    assert!(!app.sidebar_model.project(project_id).unwrap().reloading);

    // An answer from the device is a checkout that cannot be read, which
    // is retried from its row instead.
    app.repository_load.generations.insert(project_id, 2);
    drop(app.device_project_loaded(
        project_id,
        2,
        Err(ReadFailure::Failed(
            "Project directory is unavailable".into(),
        )),
    ));
    assert!(!app.device_ui.disconnected.contains(&project_id));
    assert_eq!(
        app.status.as_ref().unwrap().message,
        "Project directory is unavailable"
    );

    app.repository_load.generations.insert(project_id, 3);
    drop(app.device_project_loaded(project_id, 3, Err(disconnected(detail))));
    app.repository_load.generations.insert(project_id, 4);
    drop(app.device_project_loaded(
        project_id,
        4,
        Ok(crate::device_service::Navigation {
            repository: repository.clone(),
            worktrees: vec![crate::device_service::NavigationWorktree {
                path: repository,
                ..Default::default()
            }],
        }),
    ));
    assert!(
        app.sidebar_model
            .project(project_id)
            .unwrap()
            .unreachable
            .is_none()
    );
    assert!(!app.device_ui.disconnected.contains(&project_id));
}

/// The probe comes round soon after a loss and never more than a few
/// seconds apart while the outage is recent, less often once the device
/// has been away for minutes, and at once when it answers or someone
/// looks again.
#[test]
fn the_lost_probe_waits_a_few_seconds_at_most() {
    let now = Instant::now();
    let project = ProjectId::new();
    let mut probe = LostProbe::default();
    assert_eq!(probe.due_at(), None);
    let waits = (0..=LOST_PROBE_PATIENCE)
        .map(|_| {
            probe.reading(project, now);
            probe.lost(project, now);
            probe.due_at().unwrap() - now
        })
        .collect::<Vec<_>>();
    assert_eq!(
        waits[..4],
        [2, 4, 5, 5].map(Duration::from_secs),
        "doubling from {LOST_PROBE_FIRST:?} up to {LOST_PROBE_CAP:?}"
    );
    let (long, recent) = waits.split_last().unwrap();
    assert_eq!(*long, LOST_PROBE_IDLE, "a long outage");
    assert!(recent[3..].iter().all(|&wait| wait == LOST_PROBE_CAP));
    probe.wake(now);
    assert_eq!(probe.due_at(), Some(now), "the window regained focus");
    probe.lost(project, now);
    assert_eq!(probe.due_at(), Some(now + LOST_PROBE_IDLE));
    probe.answered(now);
    assert_eq!(probe.due_at(), Some(now));
    probe.reading(project, now);
    probe.lost(project, now);
    assert_eq!(probe.due_at(), Some(now + LOST_PROBE_FIRST), "starts over");
    // A probe whose answer never comes, as when its project closes,
    // doesn't stop the next.
    probe.started(project, now);
    assert_eq!(probe.due_at(), Some(now + LOST_PROBE_CAP));
}

/// A project that keeps losing the connection while the device answers
/// others is what fails, and waits on its own, longer each time, rather
/// than being read every few seconds; the rest are read as usual.
#[test]
fn a_project_that_fails_while_the_device_answers_waits_on_its_own() {
    let now = Instant::now();
    let [failing, other] = [ProjectId::new(), ProjectId::new()];
    let mut probe = LostProbe::default();
    let strike = |probe: &mut LostProbe, at: Instant| {
        probe.reading(failing, at);
        probe.recovered(other, at + Duration::from_millis(1));
        probe.lost(failing, at + Duration::from_millis(2));
        probe.benched[&failing].1 - (at + Duration::from_millis(2))
    };
    assert_eq!(
        strike(&mut probe, now),
        LOST_PROBE_CAP,
        "once may be chance"
    );
    assert_eq!(strike(&mut probe, now), LOST_PROJECT_FIRST);
    assert_eq!(strike(&mut probe, now), LOST_PROJECT_FIRST * 2);
    assert!(!probe.eligible(failing, now + LOST_PROJECT_FIRST));
    assert!(probe.eligible(failing, now + LOST_PROJECT_FIRST * 3));
    assert!(probe.eligible(other, now));
    // Someone looking again gives it another read, in case a connection
    // that dropped and returned repeatedly benched it unfairly.
    probe.wake(now);
    assert!(probe.eligible(failing, now));
    assert_eq!(strike(&mut probe, now), LOST_PROBE_CAP);
    // Its own answer clears it, as does a read ending some other way.
    probe.recovered(failing, now);
    assert!(probe.eligible(failing, now));
    strike(&mut probe, now);
    probe.forget(failing);
    assert!(probe.eligible(failing, now));
    assert!(probe.reading.is_empty());
}

fn device_projects(names: &[&str]) -> (Cagents, Vec<ProjectId>) {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let ids = names.iter().map(|_| ProjectId::new()).collect::<Vec<_>>();
    *app.sidebar_model.projects = ids
        .iter()
        .zip(names)
        .map(|(&id, name)| {
            SidebarProject::new(
                id,
                RepositoryId(id.as_uuid()),
                (*name).into(),
                PathBuf::from(format!("/srv/device-only/{name}")),
                Vec::new(),
                Vec::new(),
            )
        })
        .collect();
    // Generations from the loads below start above the test app's.
    app.repository_load.sequence = 1;
    (app, ids)
}

/// The project the probe reads at `now`, if it reads one.
fn probed(app: &mut Cagents, now: Instant) -> Option<ProjectId> {
    drop(app.probe_lost_projects(now)?);
    app.device_ui.probe.last
}

fn answer(
    app: &Cagents,
    project: ProjectId,
) -> Result<crate::device_service::Navigation, ReadFailure> {
    Ok(crate::device_service::Navigation {
        repository: app
            .sidebar_model
            .project(project)
            .unwrap()
            .repository
            .clone(),
        worktrees: Vec::new(),
    })
}

/// Completes the read out for `project`: answered, or failed.
fn finish(app: &mut Cagents, project: ProjectId, result: Result<(), ReadFailure>) {
    let generation = app.repository_load.generations[&project];
    let result = result.and_then(|()| answer(app, project));
    drop(app.device_project_loaded(project, generation, result));
}

/// With one project and nothing else to read the device, the probe alone
/// notices it is back: lost projects are read in turn, once each and only
/// one at a time, and the device answering one reads the rest at once.
#[test]
fn lost_projects_are_probed_in_turn_until_the_device_answers() {
    let (mut app, ids) = device_projects(&["first", "second", "fine"]);
    let [first, second, fine] = ids[..] else {
        unreachable!()
    };
    let now = Instant::now();
    assert_eq!(probed(&mut app, now), None, "nothing is lost");
    for project in [first, second] {
        app.repository_load.generations.insert(project, 1);
        drop(app.device_project_loaded(project, 1, Err(disconnected("reset"))));
    }
    let now = Instant::now();
    assert_eq!(probed(&mut app, now), None, "not yet due");
    let due = app.device_ui.probe.due_at().unwrap();
    assert!(due - now <= LOST_PROBE_CAP);

    assert_eq!(probed(&mut app, due), Some(first));
    assert!(app.read_in_flight());
    assert_eq!(
        probed(&mut app, due + LOST_PROBE_CAP),
        None,
        "one at a time"
    );
    finish(&mut app, first, Err(disconnected("reset")));
    let due = app.device_ui.probe.due_at().unwrap();
    assert_eq!(probed(&mut app, due), Some(second), "the next in turn");
    finish(&mut app, second, Err(disconnected("reset")));
    let due = app.device_ui.probe.due_at().unwrap();
    assert_eq!(probed(&mut app, due), Some(first), "round again");

    // The device is back: the first answers, and the second is read
    // straight after rather than at the probe's next turn.
    finish(&mut app, first, Ok(()));
    assert!(!app.device_ui.disconnected.contains(&first));
    let now = Instant::now();
    assert!(app.device_ui.probe.due_at().unwrap() <= now);
    assert_eq!(probed(&mut app, now), Some(second));
    finish(&mut app, second, Ok(()));
    assert!(app.device_ui.disconnected.is_empty());
    assert_eq!(probed(&mut app, Instant::now() + LOST_PROBE_CAP), None);
    assert!(!app.device_ui.disconnected.contains(&fine));
}

/// With every lost project waiting on its own failures, nothing is read
/// until the first may be, and the probe's deadline says when.
#[test]
fn a_project_waiting_on_its_own_failures_is_read_at_its_turn() {
    let (mut app, ids) = device_projects(&["failing", "fine"]);
    let [failing, fine] = ids[..] else {
        unreachable!()
    };
    for _ in 0..2 {
        app.repository_load.generations.insert(failing, 1);
        app.device_ui.probe.reading(failing, Instant::now());
        app.repository_load.generations.insert(fine, 1);
        drop(app.device_project_loaded(fine, 1, answer(&app, fine)));
        drop(app.device_project_loaded(failing, 1, Err(disconnected("reset"))));
    }
    let until = app.device_ui.probe.benched[&failing].1;
    let now = Instant::now();
    assert!(until >= now + LOST_PROJECT_FIRST - Duration::from_secs(1));
    assert_eq!(probed(&mut app, now), None);
    assert_eq!(app.device_ui.probe.due_at(), Some(until));
    assert_eq!(probed(&mut app, until), Some(failing));
}

/// The daemon answering again after being away means the device is
/// back, so a lost project is read then, not at the probe's next turn.
#[test]
fn the_daemon_answering_again_probes_at_once() {
    let (mut app, ids) = device_projects(&["lost"]);
    app.repository_load.generations.insert(ids[0], 1);
    drop(app.device_project_loaded(ids[0], 1, Err(disconnected("reset"))));
    let away = crate::daemon_health::State::Unreachable {
        since: std::time::SystemTime::now(),
    };
    drop(app.update(Message::DaemonHealth(away)));
    assert!(app.device_ui.probe.due_at().unwrap() > Instant::now());
    drop(app.update(Message::DaemonHealth(
        crate::daemon_health::State::Responsive,
    )));
    assert!(app.device_ui.probe.due_at().unwrap() <= Instant::now());
    assert_eq!(probed(&mut app, Instant::now()), Some(ids[0]));
}

/// A project whose read lost its connection during the outage the
/// window's banner names waits on it quietly, rather than offering a Try
/// again that could only fail the same way (#7245). It keeps waiting
/// once the device answers until a read sent after that settles, so it
/// never flashes a failure on the way back, and recovers by itself.
/// Losing the connection while the device answers, or a read the device
/// refused, is the project's own failure, with its reason.
#[test]
fn a_lost_project_waits_on_the_outage_and_recovers_by_itself() {
    use sidebar::StandIn;
    let (mut app, ids) = device_projects(&["website", "notes"]);
    let [website, notes] = ids[..] else {
        unreachable!()
    };
    let stand_in = |app: &Cagents, id| {
        let project = app.sidebar_model.project(id).unwrap();
        match project.stand_in() {
            Some(StandIn::Unreadable(reason)) => Some(format!("failed: {reason}")),
            Some(StandIn::Waiting(device)) => Some(format!("waiting: {device}")),
            None => None,
        }
    };
    let away = || {
        Message::DaemonHealth(crate::daemon_health::State::Unreachable {
            since: std::time::SystemTime::now(),
        })
    };
    let back = || Message::DaemonHealth(crate::daemon_health::State::Responsive);
    let lose = |app: &mut Cagents, id, generation| {
        app.repository_load.generations.insert(id, generation);
        app.device_ui.probe.reading(id, Instant::now());
        drop(app.device_project_loaded(id, generation, Err(disconnected("reset"))));
    };

    // A local window has no device to wait for.
    drop(app.update(away()));
    lose(&mut app, website, 2);
    assert_eq!(
        stand_in(&app, website).as_deref(),
        Some("failed: lost the connection to amd")
    );
    drop(app.update(back()));
    finish(&mut app, website, Ok(()));
    assert_eq!(stand_in(&app, website), None);

    app.sidebar_model.device = Some("studio".into());
    // Lost before the window notices the outage: as far as it knows, the
    // device answers, so the failure is the project's.
    app.status = None;
    app.notices.clear();
    lose(&mut app, website, 3);
    assert_eq!(
        stand_in(&app, website).as_deref(),
        Some("failed: lost the connection to amd")
    );
    assert!(app.status.is_some());
    // The banner names the outage: the row waits on it instead, and the
    // notice saying the same is withdrawn.
    drop(app.update(away()));
    assert_eq!(stand_in(&app, website).as_deref(), Some("waiting: studio"));
    assert_eq!(last_notice(&app), None);
    // A read lost during the outage waits from the start, and raises no
    // notice beside the banner; the probe losing it again changes nothing.
    lose(&mut app, notes, 3);
    assert_eq!(stand_in(&app, notes).as_deref(), Some("waiting: studio"));
    assert_eq!(last_notice(&app), None);
    lose(&mut app, notes, 4);
    assert_eq!(stand_in(&app, notes).as_deref(), Some("waiting: studio"));
    // One project had been failing on its own before the outage.
    app.device_ui
        .probe
        .benched
        .insert(website, (3, Instant::now() + LOST_PROJECT_CAP));
    // A read is out on the connection the outage took.
    app.repository_load.generations.insert(notes, 5);
    app.device_ui
        .probe
        .reading(notes, Instant::now() - Duration::from_millis(1));

    // The device answers: each row waits until a read sent since
    // settles, rather than flashing a failure meanwhile.
    drop(app.update(back()));
    assert_eq!(stand_in(&app, website).as_deref(), Some("waiting: studio"));
    drop(app.device_project_loaded(notes, 5, Err(disconnected("reset"))));
    assert_eq!(stand_in(&app, notes).as_deref(), Some("waiting: studio"));
    assert!(app.device_ui.probe.due_at().unwrap() <= Instant::now());
    // Both are read now, the one benched before the outage too, since
    // what it failed on was the connection that is gone.
    let first = probed(&mut app, Instant::now()).unwrap();
    finish(&mut app, first, Ok(()));
    assert_eq!(stand_in(&app, first), None);
    let second = probed(&mut app, Instant::now()).unwrap();
    assert_ne!(first, second);
    // The device answers, but cannot read this one: that failure is the
    // project's own, with its reason and Try again.
    drop(app.device_project_loaded(
        second,
        app.repository_load.generations[&second],
        Err(ReadFailure::Failed(
            "Project directory is unavailable".into(),
        )),
    ));
    assert_eq!(
        stand_in(&app, second).as_deref(),
        Some("failed: Project directory is unavailable")
    );
}

/// What was said about a lost project before the window noticed the outage
/// is taken back from the notices, where an earlier update filed it: the
/// banner and the row say it now. Any other notice stands.
#[test]
fn the_outage_banner_withdraws_lost_projects_filed_notices() {
    let (mut app, ids) = device_projects(&["website", "notes", "broken"]);
    let [website, notes, broken] = ids[..] else {
        unreachable!()
    };
    app.sidebar_model.device = Some("studio".into());
    let failures = [
        (
            broken,
            ReadFailure::Failed("Project directory is unavailable".into()),
        ),
        (website, disconnected("reset")),
        (notes, disconnected("reset")),
    ];
    for (project_id, failure) in failures {
        app.repository_load.generations.insert(project_id, 1);
        drop(app.update(Message::DeviceProjectLoaded {
            project_id,
            generation: 1,
            result: Err(failure),
        }));
    }
    let filed = |app: &Cagents| {
        (
            [website, notes].map(|project| app.notices.has(NoticeKey::ProjectLost(project))),
            app.notices
                .recent()
                .any(|entry| entry.notice.message == "Project directory is unavailable"),
        )
    };
    assert_eq!(filed(&app), ([true, true], true));

    drop(app.update(Message::DaemonHealth(
        crate::daemon_health::State::Unreachable {
            since: std::time::SystemTime::now(),
        },
    )));
    assert_eq!(filed(&app), ([false, false], true));
    assert!(app.status.is_none(), "{:?}", app.status);
}

/// Another project answering means the device is back, so a lost one is
/// read then; a project removed or closing while lost is no longer probed.
#[test]
fn an_answer_from_the_device_probes_at_once_and_closed_projects_are_dropped() {
    let (mut app, ids) = device_projects(&["lost", "closed", "closing", "fine"]);
    let [lost, closed, closing, fine] = ids[..] else {
        unreachable!()
    };
    for project in [lost, closed, closing] {
        app.repository_load.generations.insert(project, 1);
        drop(app.device_project_loaded(project, 1, Err(disconnected("reset"))));
    }
    app.repository_load.generations.insert(fine, 1);
    drop(app.device_project_loaded(fine, 1, answer(&app, fine)));
    app.sidebar_model
        .projects
        .retain(|project| project.id != closed);
    app.project_ui
        .closed
        .insert(PathBuf::from("/srv/device-only/closing"));
    let now = Instant::now();
    assert_eq!(probed(&mut app, now), Some(lost));
    assert_eq!(
        app.device_ui.disconnected,
        HashSet::from([lost]),
        "a closed project isn't probed"
    );
}

#[test]
fn dirty_tracks_edits_undo_save_and_reload_without_recomputing_on_reads() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.device_ui.open = true;
    app.device_ui.directory = "/remote/project".into();
    app.device_ui.path = "/remote/project".into();

    // Loading a file starts clean with zero recomputes.
    drop(app.update_device(Action::Read("notes.txt".into())));
    drop(app.update_device(Action::EditorLoaded {
        generation: app.device_ui.generation,
        result: Ok(editor::Reply::Read(editor::Loaded {
            text: "alpha\nbeta".into(),
            revision: Some(editor_revision(1)),
        })),
        unsaved: None,
    }));
    assert!(!app.device_ui.dirty());
    assert_eq!(app.device_ui.dirty_recomputes, 0);

    // Repeated dirty() calls and non-edit actions (cursor moves,
    // selection, scrolling) never recompute or serialize the buffer.
    for _ in 0..32 {
        assert!(!app.device_ui.dirty());
    }
    drop(app.update_device(Action::Edit(text_editor::Action::Move(
        text_editor::Motion::DocumentEnd,
    ))));
    drop(app.update_device(Action::Edit(text_editor::Action::SelectWord)));
    drop(app.update_device(Action::Edit(text_editor::Action::ClearSelection)));
    assert!(!app.device_ui.dirty());
    assert_eq!(app.device_ui.dirty_recomputes, 0);

    // Typing makes it dirty; repeated dirty() reads stay cached.
    drop(app.update_device(Action::Edit(text_editor::Action::Move(
        text_editor::Motion::DocumentEnd,
    ))));
    drop(app.update_device(Action::Edit(text_editor::Action::Edit(
        text_editor::Edit::Insert('!'),
    ))));
    assert!(app.device_ui.dirty());
    let after_insert = app.device_ui.dirty_recomputes;
    assert_eq!(after_insert, 1);
    for _ in 0..32 {
        assert!(app.device_ui.dirty());
    }
    assert_eq!(app.device_ui.dirty_recomputes, after_insert);

    // Editing back to the exact original text clears dirty cleanly.
    drop(app.update_device(Action::Edit(text_editor::Action::Edit(
        text_editor::Edit::Backspace,
    ))));
    assert!(!app.device_ui.dirty());
    assert_eq!(app.device_ui.dirty_recomputes, after_insert + 1);

    // Edit again, save, and verify clean after acknowledgement.
    drop(app.update_device(Action::Edit(text_editor::Action::Edit(
        text_editor::Edit::Insert('?'),
    ))));
    assert!(app.device_ui.dirty());
    drop(app.update_device(Action::Save));
    acknowledge_editor_save(&mut app, None);
    assert!(!app.device_ui.dirty());
    let after_save = app.device_ui.dirty_recomputes;
    for _ in 0..16 {
        assert!(!app.device_ui.dirty());
    }
    assert_eq!(app.device_ui.dirty_recomputes, after_save);

    // Reloading a new version resets dirty without scanning.
    drop(app.update_device(Action::Read("notes.txt".into())));
    drop(app.update_device(Action::EditorLoaded {
        generation: app.device_ui.generation,
        result: Ok(editor::Reply::Read(editor::Loaded {
            text: "alpha\nbeta?\ngamma".into(),
            revision: Some(editor_revision(3)),
        })),
        unsaved: None,
    }));
    assert!(!app.device_ui.dirty());
    assert_eq!(app.device_ui.dirty_recomputes, after_save);
}

#[test]
fn content_matches_str_agrees_with_serialized_text() {
    let samples = [
        "",
        "single",
        "alpha\nbeta",
        "trailing\n",
        "windows\r\nlines\r\n",
        "unicode café 雪\nsecond",
    ];
    for sample in samples {
        let content = text_editor::Content::with_text(sample);
        let serialized = content.text();
        assert!(content_matches_str(&content, &serialized));
        assert!(!content_matches_str(&content, &format!("{serialized}x")));
        if !serialized.is_empty() {
            let shorter = &serialized[..serialized.floor_char_boundary(serialized.len() - 1)];
            assert!(!content_matches_str(&content, shorter));
        }
    }
}

/// Connect says what it still needs, rather than sending what SSH or the
/// device list would refuse.
#[test]
fn connecting_waits_for_an_address_and_a_name_the_device_list_takes() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    drop(app.update(Message::Device(Action::Configure)));
    assert!(
        app.device_ui
            .connection_missing()
            .unwrap()
            .contains("SSH address")
    );
    let mut enter = |host: &str, name: &str| {
        drop(app.update(Message::Device(Action::ConfigHost(host.into()))));
        drop(app.update(Message::Device(Action::ConfigName(name.into()))));
        app.device_ui.connection_missing()
    };
    assert!(
        enter("ssh me@studio", "studio")
            .unwrap()
            .contains("only the address")
    );
    assert!(
        enter("-p 22", "studio")
            .unwrap()
            .contains("only the address")
    );
    assert!(enter("me@studio", "").unwrap().contains("name"));
    assert!(
        enter("me@studio", "local")
            .unwrap()
            .contains("this computer")
    );
    assert!(
        enter("me@studio", "my studio")
            .unwrap()
            .contains("16 letters")
    );
    // Pasted spaces are the page's to take off.
    assert_eq!(enter(" me@studio ", "studio"), None);

    // Refused, nothing starts.
    enter("me@studio", "local");
    drop(app.update(Message::Device(Action::ConfigSave)));
    assert!(!app.device_ui.busy);
}

/// While a save is on its way the open file says so, in place of the
/// dialog's "Connecting…"; once acknowledged it says it is saved, until the
/// next edit makes that untrue.
#[test]
fn a_save_says_it_is_saving_then_saved_until_the_next_edit() {
    let shown = |app: &Cagents| {
        super::super::chat_ui::tests::texts(app.device_dialog(), iced::Size::new(1200.0, 800.0))
    };
    let says = |texts: &[String], text: &str| texts.iter().any(|shown| shown == text);
    let mut app = loaded_file();
    let texts = shown(&app);
    assert!(says(&texts, "Unsaved changes"), "{texts:?}");
    assert!(!says(&texts, "Saving…"), "{texts:?}");

    drop(app.update_device(Action::Save));
    let texts = shown(&app);
    assert!(says(&texts, "Saving…"), "{texts:?}");
    for stale in ["Unsaved changes", "Connecting…", "Saved on device"] {
        assert!(!says(&texts, stale), "{stale}: {texts:?}");
    }

    acknowledge_editor_save(&mut app, None);
    let texts = shown(&app);
    assert!(says(&texts, "Saved on device"), "{texts:?}");
    assert!(!says(&texts, "Saving…"), "{texts:?}");

    // Moving the cursor changes nothing that was saved.
    drop(app.update_device(Action::Edit(text_editor::Action::Move(
        text_editor::Motion::DocumentEnd,
    ))));
    assert_eq!(app.device_ui.notice.as_deref(), Some("Saved on device"));
    drop(app.update_device(Action::Edit(text_editor::Action::Edit(
        text_editor::Edit::Insert('!'),
    ))));
    let texts = shown(&app);
    assert!(says(&texts, "Unsaved changes"), "{texts:?}");
    assert!(!says(&texts, "Saved on device"), "{texts:?}");
}

/// A server a device's agent started prints `localhost`, which in the
/// device's window means the device: its port opens here, on another where
/// this computer uses that one. Other links open as they are.
#[test]
fn a_localhost_link_in_a_device_window_opens_the_devices_port() {
    const CHILD: &str = "CAGENTS_TEST_DEVICE_LOCALHOST";
    const TEST: &str =
        "app::device_ui::tests::a_localhost_link_in_a_device_window_opens_the_devices_port";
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
    crate::device::save(crate::device::Device {
        name: "links-test".into(),
        host: "fixture.invalid".into(),
        executable: "cagents".into(),
    })
    .unwrap();
    crate::device::select(Some("links-test")).unwrap();

    let mut app = super::super::tests::context_inspector_test_app(true);
    let opened = Arc::<std::sync::Mutex<Vec<Url>>>::default();
    app.system_url_opener = file_manager::SystemUrlOpener::Recording(Arc::clone(&opened));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let taken = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let there = taken.local_addr().unwrap().port();
    for link in [
        "https://example.test/docs".to_owned(),
        format!("http://localhost:{there}/app?tab=1"),
    ] {
        let task = app.open_link_in(
            Url::parse(&link).unwrap(),
            LinkOpenDestination::SystemDefault,
        );
        // Carrying the port lasts as long as the window, so only the opener's
        // answer is waited for.
        let mut stream = iced::runtime::task::into_stream(task).unwrap();
        runtime.block_on(async {
            use cosmic::iced::futures::StreamExt as _;
            assert!(stream.next().await.is_some(), "{link}");
        });
    }
    let opened = opened.lock().unwrap();
    assert_eq!(opened[0].as_str(), "https://example.test/docs");
    let here = opened[1].port().unwrap();
    assert_ne!(here, there, "that port is this computer's own server");
    assert_eq!(
        opened[1].as_str(),
        format!("http://localhost:{here}/app?tab=1")
    );
    assert_eq!(
        app.status.as_ref().unwrap().message,
        format!("Port {there} on links-test opens as port {here} on this computer.")
    );
}

/// The folder is read as what it is on the device, whatever this window or the
/// registry had it for.
#[test]
fn a_device_folder_follows_its_own_repository() {
    use crate::device_service::{Navigation, NavigationWorktree};
    let folder = PathBuf::from("/device/around/notes");
    let mut app = super::super::tests::context_inspector_test_app(false);
    let project = ProjectId::new();
    *app.sidebar_model.projects = vec![
        SidebarProject::new(
            project,
            RepositoryId(project.as_uuid()),
            "Notes".into(),
            folder.clone(),
            Vec::new(),
            Vec::new(),
        )
        .with_kind(ProjectKind::Folder),
    ];
    let plain = Navigation {
        repository: folder.clone(),
        worktrees: vec![NavigationWorktree {
            path: folder.clone(),
            ..Default::default()
        }],
    };
    let mut own = plain.clone();
    own.repository = folder.join(".git");
    own.worktrees[0].branch = Some("refs/heads/main".into());
    let mut around = own.clone();
    around.repository = "/device/around/.git".into();
    assert!(plain.is_folder() && !own.is_folder());
    assert!(!lost_own_repository(&folder, &Ok(own.clone())));
    assert!(lost_own_repository(&folder, &Ok(around)));

    let status = StatusSnapshot {
        dirty: crate::repository::DirtyState {
            staged: 1,
            ..Default::default()
        },
        ..StatusSnapshot::default()
    };
    for (generation, answer, kind) in [
        (1, &own, ProjectKind::Git),
        (2, &plain, ProjectKind::Folder),
        (3, &own, ProjectKind::Git),
    ] {
        app.repository_load.generations.insert(project, generation);
        drop(app.device_project_loaded(project, generation, Ok(answer.clone())));
        let row = app.sidebar_model.project(project).unwrap();
        assert_eq!(row.kind, kind);
        assert_eq!(row.repository, folder);
        assert!(row.unreachable.is_none());
        // One asked for before the repository went may answer after.
        drop(app.device_statuses_read(project, Ok(vec![(folder.clone(), status.clone())])));
        let row = app.sidebar_model.project(project).unwrap();
        assert_eq!(
            row.worktrees.iter().any(|tree| tree.shows_status(&status)),
            kind == ProjectKind::Git
        );
    }
}

/// Opens `file` of `directory`, which holds `text` on the device, as the
/// worker that reads it answers.
fn read_in_files(app: &mut Cagents, directory: &std::path::Path, file: &str, text: &str) {
    app.device_ui.open = true;
    app.device_ui.directory = directory.to_owned();
    drop(app.update_device(Action::Read(file.into())));
    let loaded = editor_loaded(
        app.device_ui.generation,
        &device_place(directory.join(file)),
        Ok(editor::Loaded {
            text: text.into(),
            revision: Some(editor_revision(1)),
        }),
    );
    drop(app.update_device(loaded));
}

fn type_in_files(app: &mut Cagents, typed: char) {
    drop(app.update_device(Action::Edit(text_editor::Action::Edit(
        text_editor::Edit::Insert(typed),
    ))));
}

/// Waits until the open file's unsaved text is on disk.
fn keep_files_edits(app: &mut Cagents) {
    assert!(app.device_ui.copy_due);
    let kept = app.update_device(Action::KeepUnsaved);
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(async {
            use iced::futures::StreamExt as _;
            let mut writes = iced::runtime::task::into_stream(kept).expect("a copy is written");
            while writes.next().await.is_some() {}
        });
}

/// Runs `edits` in a window of a device's that is then killed, and goes on in
/// the next window of that device with the same copies. `None` where the test
/// `name` ran in another process.
fn after_a_killed_window(name: &str, edits: impl FnOnce()) -> Option<tempfile::TempDir> {
    const COPIES: &str = "CAGENTS_TEST_UNSAVED_FILES_EDITS";
    let choose_device = || {
        crate::device::save(crate::device::Device {
            name: "files-test".into(),
            host: "build-host".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("files-test")).unwrap();
    };
    if let Some(copies) = std::env::var_os(COPIES) {
        choose_device();
        unsaved::keep_in(copies.into());
        edits();
        // SAFETY: a signal to this process, which nothing runs after.
        unsafe { libc::raise(libc::SIGKILL) };
        unreachable!("the window was killed");
    }
    if crate::repository_widget::test_support::isolated_test(name) {
        return None;
    }
    let copies = tempfile::tempdir().unwrap();
    let killed = std::process::Command::new(std::env::current_exe().unwrap())
        .args([name, "--exact", "--nocapture"])
        .env(COPIES, copies.path())
        .output()
        .unwrap();
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&killed.status),
        Some(libc::SIGKILL),
        "{}",
        String::from_utf8_lossy(&killed.stderr)
    );
    choose_device();
    unsaved::keep_in(copies.path().to_owned());
    Some(copies)
}

/// Unsaved edits in Files are there when the file is opened again after the
/// window was killed, also once another form took the dialog's place and
/// closed it over them.
#[test]
fn unsaved_edits_in_files_survive_a_kill() {
    let Some(_copies) = after_a_killed_window(
        "app::device_ui::tests::unsaved_edits_in_files_survive_a_kill",
        type_in_files_behind_a_worktree_form,
    ) else {
        return;
    };
    let mut app = super::super::tests::context_inspector_test_app(true);
    let project = ListedProject::install(&mut app);
    let path = project.main.join("notes.txt");
    let left = || unsaved::find_other_than("", None, &device_place(path.clone()));
    assert_eq!(
        unsaved::find_other_than("", None, &unsaved::Place::new(None, path.clone())),
        None,
        "this computer's file of that path isn't the one edited"
    );
    read_in_files(&mut app, &project.main, "notes.txt", "alpha");
    assert_eq!(app.device_ui.content.text(), "!alpha");
    assert!(app.device_ui.dirty());
    assert_eq!(app.device_ui.edited_other, None);
    // A save that fails leaves them to the next window.
    drop(app.update_device(Action::Save));
    drop(app.update_device(Action::SaveFailed {
        generation: app.device_ui.generation,
        failure: FileSaveFailure {
            message: "The device is out of space.".into(),
            outcome_unknown: false,
        },
    }));
    assert!(app.device_ui.dirty());
    assert!(left().is_some());
    // Saved, they are nobody's edits any more.
    drop(app.update_device(Action::Save));
    assert!(left().is_some());
    acknowledge_editor_save(&mut app, None);
    assert!(!app.device_ui.dirty());
    assert_eq!(left(), None);
}

/// Types into a file in Files, has the worktree form take its place and
/// close it, and waits until the text is kept.
fn type_in_files_behind_a_worktree_form() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let project = ListedProject::install(&mut app);
    read_in_files(&mut app, &project.main, "notes.txt", "alpha");
    type_in_files(&mut app, '!');
    drop(app.open_device_branch_worktree(WorktreeSource {
        project_id: project.id,
        repository: project.key.clone(),
        main: project.main.clone(),
        base: "main".into(),
        branch: "topic".into(),
        folder: "topic".into(),
        recreates: None,
    }));
    drop(app.update_device(Action::CreateWorktreeFromBranch));
    drop(app.update_device(Action::Loaded {
        generation: app.device_ui.generation,
        result: Ok(Reply::WorktreeCreated {
            path: project.main.join(".worktrees/topic"),
        }),
    }));
    assert!(!app.device_ui.open && app.device_ui.dirty());
    keep_files_edits(&mut app);
}

/// Text typed in Files while a save of it was on its way is an edit of what
/// that save put on the device, and nothing to warn about.
#[test]
fn text_typed_in_files_during_a_save_goes_over_what_was_saved() {
    let directory = std::path::Path::new("/remote/project");
    let Some(_copies) = after_a_killed_window(
        "app::device_ui::tests::text_typed_in_files_during_a_save_goes_over_what_was_saved",
        || {
            let mut app = super::super::tests::context_inspector_test_app(false);
            read_in_files(&mut app, directory, "notes.txt", "alpha");
            type_in_files(&mut app, '!');
            drop(app.update_device(Action::Save));
            type_in_files(&mut app, '?');
            assert!(app.device_ui.saving());
            keep_files_edits(&mut app);
        },
    ) else {
        return;
    };
    let mut app = super::super::tests::context_inspector_test_app(false);
    read_in_files(&mut app, directory, "notes.txt", "!alpha");
    assert_eq!(app.device_ui.content.text(), "!?alpha");
    assert!(app.device_ui.dirty());
    assert_eq!(app.device_ui.edited_other, None);
}

/// An update has the text of an open file on disk before the window goes, also
/// what was typed a moment ago, and that of a file in Files which another form
/// closed over. It waits for a save that is on its way.
#[test]
fn an_update_keeps_the_unsaved_text_of_open_files() {
    use crate::repository_widget::RepositoryRuntime;
    let directory = std::path::Path::new("/remote/project");
    let Some(_copies) = after_a_killed_window(
        "app::device_ui::tests::an_update_keeps_the_unsaved_text_of_open_files",
        || {
            let mut app = super::super::tests::context_inspector_test_app(true);
            let state = tempfile::tempdir().unwrap();
            super::super::tests::window_close::attach_writer(&mut app, state.path());
            let card = app.workspace.focused().unwrap();
            let pane = RepositoryRuntime::dirty_fixture(card);
            app.cards
                .insert(card, CardRuntime::Repository(Box::new(pane)));
            read_in_files(&mut app, directory, "notes.txt", "alpha");
            type_in_files(&mut app, '!');
            app.device_ui.open = false;
            let answer = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(super::super::tests::navigation_saves::prepare_update(
                    &mut app,
                ));
            assert_eq!(answer, "ok");

            app.window_exit.cancel_update_prepare();
            app.device_ui.open = true;
            drop(app.update_device(Action::Save));
            app.device_ui.open = false;
            assert!(app.device_ui.saving());
            assert!(app.window_update_blocker().is_some());
        },
    ) else {
        return;
    };
    let left =
        |place: &unsaved::Place| unsaved::find_other_than("", None, place).map(|left| left.text);
    assert_eq!(
        left(&device_place(directory.join("notes.txt"))).as_deref(),
        Some("!alpha")
    );
    let card = CardId::new();
    let pane = RepositoryRuntime::dirty_fixture(card);
    let path = pane
        .descriptor
        .worktree
        .join(pane.selected_path().expect("the open file"));
    assert_eq!(left(&device_place(path)).as_deref(), Some("unsaved\n"));
}

/// Edits of another version of the file say so until they are saved or
/// discarded, also once the window that brought them back was killed too.
#[test]
fn files_says_that_the_file_is_not_the_version_that_was_edited() {
    let directory = std::path::Path::new("/remote/project");
    let Some(copies) = after_a_killed_window(
        "app::device_ui::tests::files_says_that_the_file_is_not_the_version_that_was_edited",
        || {
            // It found edits of "older" and was killed before they were
            // dealt with.
            let copies = std::env::var_os("CAGENTS_TEST_UNSAVED_FILES_EDITS").unwrap();
            let place = device_place(directory.join("notes.md"));
            unsaved::leave_for_test(copies.as_ref(), &place, "older", "# Mine");
            let mut app = super::super::tests::context_inspector_test_app(false);
            read_in_files(&mut app, directory, "notes.md", "newer");
            type_in_files(&mut app, '!');
            keep_files_edits(&mut app);
        },
    ) else {
        return;
    };
    let older = blake3::hash(b"older");
    let mut app = super::super::tests::context_inspector_test_app(false);
    read_in_files(&mut app, directory, "notes.md", "newer");
    assert_eq!(app.device_ui.content.text(), "!# Mine");
    assert!(app.device_ui.dirty() && app.device_ui.preview.is_some());
    assert_eq!(app.device_ui.edited_other, Some(older));
    // Neither being refused to leave nor editing on changes that.
    drop(app.update_device(Action::Close));
    type_in_files(&mut app, '?');
    assert!(app.device_ui.open);
    assert_eq!(app.device_ui.edited_other, Some(older));

    drop(app.update_device(Action::DiscardChanges));
    assert_eq!(app.device_ui.content.text(), "newer");
    assert_eq!(app.device_ui.edited_other, None);
    read_in_files(&mut app, directory, "notes.md", "newer");
    assert_eq!(app.device_ui.content.text(), "newer");
    assert!(!app.device_ui.dirty());

    // Saved over the newer version, they are what the device holds.
    let place = device_place(directory.join("kept.txt"));
    unsaved::leave_for_test(copies.path(), &place, "older", "mine");
    read_in_files(&mut app, directory, "kept.txt", "newer");
    assert_eq!(app.device_ui.edited_other, Some(older));
    drop(app.update_device(Action::Save));
    acknowledge_editor_save(&mut app, None);
    assert!(!app.device_ui.dirty());
    assert_eq!(app.device_ui.edited_other, None);
}

/// A name that can't be used is said once typing pauses, and not at each key
/// that makes it so or repairs it.
#[test]
fn a_device_name_that_cannot_be_used_is_said_once_typing_pauses() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.device_ui.open = true;
    app.device_ui.configure = true;
    let mut listener = super::super::tests::Listener::new();
    let mut typed = |name: &str, millis| {
        app.device_ui.config_name = name.to_owned();
        listener.hears(app.device_dialog(), Duration::from_millis(millis))
    };
    let nothing: [&str; 0] = [];
    assert_eq!(typed("", 1_000), nothing);
    for name in ["build!", "build", "build!", "build!!"] {
        assert_eq!(typed(name, 100), nothing, "{name}");
    }
    assert_eq!(
        typed("build!!", 1_000),
        ["Use up to 16 letters, digits, - or _."]
    );
    assert_eq!(typed("build", 100), nothing);
}

/// Staying on this device takes the question away with its buttons, and the
/// keyboard goes back to the pane.
#[test]
fn staying_on_a_device_returns_the_keyboard_to_the_pane() {
    use super::super::tests::Keyboard;
    let mut app = super::super::tests::context_inspector_test_app(false);
    drop(app.update(Message::AccountUi(account_ui::Action::OpenPane)));
    drop(app.workspace.resize_viewport(1600.0));
    let pane = app.workspace.focused().expect("the pane is open");
    let pane = app.card_keyboard_focus(pane);
    app.device_ui.asked_switch = Some("fixture-device".into());
    let mut keyboard = Keyboard::new(&mut app);
    // Its button goes with the banner, and leaves the keyboard nowhere.
    keyboard.update(Message::Device(Action::StayOnDevice));
    assert_eq!(keyboard.focused(), Some(pane));
}

/// The file's editor stands in the dialog, not on the pane behind it.
#[test]
fn the_device_file_editor_fades_into_the_dialog() {
    use crate::ui_controls::accessibility_probe::assert_editors_fade_into_their_surface;

    let mut app = loaded_file();
    app.device_ui.replace_content_text(&"a line\n".repeat(200));
    let faded = assert_editors_fade_into_their_surface(
        || app.device_dialog_layout(iced::Size::new(1000.0, 700.0)),
        iced::Size::new(1000, 700),
    );
    assert_eq!(faded.len(), 1, "{faded:?}");
}

#[test]
fn device_file_toolbar_keeps_one_tooltip_wrapper_and_explains_disabled_actions() {
    fn tree_nodes(tree: &iced::advanced::widget::Tree) -> usize {
        1 + tree.children.iter().map(tree_nodes).sum::<usize>()
    }

    let mut app = loaded_file();
    let renderer = super::super::tests::headless_renderer();
    let size = iced::Size::new(900.0, 600.0);

    // Dirty and idle: all three toolbar buttons are enabled.
    let view = app.device_file_viewer();
    let mut tree = iced::advanced::widget::Tree::new(view.as_widget());
    let enabled_nodes = tree_nodes(&tree);
    drop(view);

    // Dirty and busy: all three toolbar buttons disable with "Waiting for the
    // device" while keeping the same widget tree shape (no nested disabled
    // tooltip wrapper added around icon_button).
    app.device_ui.busy = true;
    let mut busy_view = app.device_file_viewer();
    tree.diff(busy_view.as_widget_mut());
    assert_eq!(
        tree_nodes(&tree),
        enabled_nodes,
        "disabling toolbar icon buttons must not add nested tooltip wrappers"
    );
    let busy_nodes = super::super::tests::accessible_nodes(&mut busy_view, &renderer, size);
    for label in [
        "Discard unsaved changes",
        "Save on device",
        "Open in this computer's app",
    ] {
        let node = busy_nodes
            .iter()
            .map(|entry| entry.node())
            .find(|entry| entry.label() == Some(label))
            .unwrap_or_else(|| panic!("missing toolbar button {label:?}"));
        assert!(node.is_disabled(), "{label} should be disabled while busy");
        assert_eq!(node.description(), Some("Waiting for the device"));
    }
    drop(busy_view);

    // Clean and idle: Save and Discard explain "No unsaved changes"; PopOut is
    // enabled again.
    app.device_ui.busy = false;
    app.device_ui.replace_content_text("original");
    let mut clean_view = app.device_file_viewer();
    let clean_nodes = super::super::tests::accessible_nodes(&mut clean_view, &renderer, size);
    for label in ["Discard unsaved changes", "Save on device"] {
        let node = clean_nodes
            .iter()
            .map(|entry| entry.node())
            .find(|entry| entry.label() == Some(label))
            .unwrap_or_else(|| panic!("missing toolbar button {label:?}"));
        assert!(node.is_disabled(), "{label} should be disabled when clean");
        assert_eq!(node.description(), Some("No unsaved changes"));
    }
    let pop_out = clean_nodes
        .iter()
        .map(|entry| entry.node())
        .find(|entry| entry.label() == Some("Open in this computer's app"))
        .expect("Open in this computer's app button");
    assert!(!pop_out.is_disabled());
}

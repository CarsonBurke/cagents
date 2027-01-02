use std::sync::Arc;

use super::{
    super::{
        Automation, Field, Response, Target,
        tests::{editing_placed, placed},
    },
    *,
};

fn device(name: &str, standing: Standing) -> Device {
    Device {
        device: name.into(),
        standing,
        connection: None,
    }
}

fn row(every: bool, devices: Vec<Device>) -> DevicesRow {
    DevicesRow::new(Devices { every, devices })
}

fn picked(devices: &[&str]) -> Chosen<Place> {
    these(devices.iter().map(|&device| device.to_owned()))
}

/// What `row` has to save: whether every device, which, and which by hand.
fn choice(row: &DevicesRow) -> Option<(bool, String, String)> {
    row.choice().map(|choice| {
        (
            choice.every,
            choice.devices.join(" "),
            choice.by_hand.join(" "),
        )
    })
}

fn saves(every: bool, devices: &str, by_hand: &str) -> Option<(bool, String, String)> {
    Some((every, devices.into(), by_hand.into()))
}

#[test]
fn it_shows_and_saves_what_was_chosen() {
    let mut row = row(
        false,
        vec![
            device("laptop", Standing::Allowed),
            device("build-server", Standing::NotChosen),
            device("office", Standing::Telling),
        ],
    );
    assert_eq!(row.chosen, picked(&["laptop", "office"]));
    assert_eq!(row.uncovered(), "");
    // Nothing is saved for a form that was only looked at.
    assert_eq!(choice(&row), None);
    row.choose(picked(&["laptop", "build-server"]));
    let some = saves(false, "laptop build-server", "build-server");
    assert_eq!(choice(&row), some);
    row.choose(picked(&[]));
    assert_eq!(choice(&row), saves(false, "", ""));
    // Ticked again, it is as it was.
    row.choose(picked(&["laptop"]));
    row.choose(picked(&["laptop", "office"]));
    assert_eq!(choice(&row), None);
    row.choose(picked(&[]));
    row.choose(Chosen::All);
    // None of them by hand: one that stops the bot meanwhile stays stopped.
    let every = saves(true, "laptop build-server office", "");
    assert_eq!(choice(&row), every);
}

/// A person at the device stopped it, which only ticking that device undoes.
#[test]
fn every_device_passes_over_one_that_stopped_the_bot() {
    let stopped = || {
        vec![
            device("laptop", Standing::Allowed),
            device("office", Standing::Stopped),
        ]
    };
    let mut every = row(true, stopped());
    assert_eq!(every.uncovered(), "office stopped this bot");
    every.choose(picked(&["office"]));
    assert_eq!(every.uncovered(), "");
    every.choose(Chosen::All);
    assert_eq!(every.uncovered(), "");
    assert_eq!(choice(&every), saves(true, "laptop office", "office"));

    // The list says so of one that isn't chosen, and the row nothing.
    let mut some = row(false, stopped());
    assert_eq!(some.chosen, picked(&["laptop"]));
    assert_eq!(some.uncovered(), "");
    assert_eq!(
        some.lack(&some.devices.devices[1]).unwrap().0,
        "Stopped there"
    );
    some.choose(Chosen::All);
    assert_eq!(some.uncovered(), "office stopped this bot");
    assert_eq!(choice(&some), saves(true, "laptop", ""));
    // Taken back before every device was chosen, it wasn't chosen.
    some.choose(picked(&["office"]));
    some.choose(picked(&[]));
    some.choose(Chosen::All);
    assert_eq!(choice(&some), saves(true, "laptop", ""));
}

/// Pressing one that Every device passes over takes it in, and drops no other.
#[test]
fn one_not_covered_is_added_to_every_device() {
    for standing in [Standing::Stopped, Standing::Unconfirmed] {
        let mut row = row(
            true,
            vec![
                device("laptop", Standing::Allowed),
                device("office", standing),
            ],
        );
        let left_out = |row: &DevicesRow| {
            let options = row.options(None);
            options
                .iter()
                .map(MultiOption::is_left_out)
                .collect::<Vec<_>>()
        };
        // This computer, laptop, office.
        assert_eq!(left_out(&row), [false, false, true]);
        assert!(row.include(Place::Device("office".into())));
        assert_eq!(row.chosen, Chosen::All);
        assert_eq!(row.uncovered(), "");
        assert_eq!(left_out(&row), [false; 3]);
        assert_eq!(choice(&row), saves(true, "laptop office", "office"));
        // Pressed again, it is as it was.
        assert!(row.exclude(&Place::Device("office".into())));
        assert_eq!(row.chosen, Chosen::All);
        assert_eq!(left_out(&row), [false, false, true]);
        assert_eq!(choice(&row), None);
    }
}

/// The name comes from the window's own device, chosen as its process starts.
#[test]
fn the_bot_is_on_the_device_of_the_window() {
    if cagents_ui_kit::repository_widget::test_support::isolated_test(
        "automation_ui::devices_row::tests::the_bot_is_on_the_device_of_the_window",
    ) {
        return;
    }
    assert_eq!(host(), None);
    crate::device::save(crate::device::Device {
        name: "media-box".into(),
        host: "media-box".into(),
        executable: "cagents".into(),
    })
    .unwrap();
    crate::device::select(Some("media-box")).unwrap();
    assert_eq!(host(), Some("media-box"));

    // What that computer says of itself is told by its name.
    let (mut state, _) = form();
    let refusal = crate::automations::prompts::devices::not_linked("office");
    state.say_devices_unsaved(Some(&refusal), false);
    assert_eq!(
        state.error.as_deref(),
        Some("Saved, but its devices weren’t. Save again.\noffice is not linked to media-box.")
    );
    state.draft.as_mut().unwrap().devices.new = true;
    state.say_devices_unsaved(None, true);
    assert_eq!(
        state.error.as_deref(),
        Some("Saved, but its devices weren’t. Save again for media-box only.")
    );
}

/// A window can show another device, whose bots decide there.
#[test]
fn it_names_the_device_the_bot_is_on() {
    let row = row(false, vec![device("laptop", Standing::Allowed)]);
    assert_eq!(row.options(None)[0].name(), "This computer");
    assert_eq!(row.options(Some("media-box"))[0].name(), "media-box");
    assert_eq!(
        footer(None),
        "Requests from other devices are sent to this computer and decided here."
    );
    assert_eq!(
        footer(Some("media-box")),
        "Requests from other devices are sent to media-box and decided there."
    );
}

/// Every device takes in one that an agent linked only once a person chose.
#[test]
fn one_an_agent_linked_waits_for_the_person() {
    let linked = |standing| {
        vec![
            device("laptop", Standing::Allowed),
            device("office", standing),
        ]
    };
    let mut row = row(true, linked(Standing::Unconfirmed));
    assert_eq!(row.uncovered(), "office isn’t chosen yet");
    row.choose(picked(&[]));
    row.choose(Chosen::All);
    assert_eq!(row.uncovered(), "");
    assert_eq!(choice(&row), saves(true, "laptop office", ""));

    // Nor one linked after the person chose, while the form is still open.
    let mut later = linked(Standing::Unconfirmed);
    later.push(device("rented", Standing::Unconfirmed));
    row.read(Devices {
        every: true,
        devices: later,
    });
    assert_eq!(row.uncovered(), "rented isn’t chosen yet");
    assert_eq!(choice(&row), saves(true, "laptop office", ""));
}

#[test]
fn what_is_not_covered_is_said_beside_the_name() {
    let mut old = device("media-box", Standing::Telling);
    old.connection = Some(RelayState::NeedsUpdate);
    let mut away = device("travel", Standing::Allowed);
    away.connection = Some(RelayState::BackingOff {
        reason: "timed out".into(),
    });
    let mut row = row(true, vec![old, away]);
    // One that is only away answers again by itself: the list says so.
    assert_eq!(row.uncovered(), "media-box needs an update");
    row.devices
        .devices
        .push(device("office", Standing::Stopped));
    assert_eq!(row.uncovered(), "2 not covered");
    // One that isn't to be answered lacks nothing.
    row.choose(picked(&["travel"]));
    assert_eq!(row.uncovered(), "");
}

/// What the person chose stays as the devices are read again, but a device that
/// stopped the bot meanwhile is to be ticked again, and one unlinked is gone.
#[test]
fn a_read_keeps_what_the_person_chose() {
    let devices = |laptop, office| Devices {
        every: false,
        devices: vec![device("laptop", laptop), device("office", office)],
    };
    let not = Standing::NotChosen;
    let mut row = DevicesRow::new(devices(not, not));
    row.read(devices(Standing::Allowed, not));
    assert_eq!(row.chosen, picked(&["laptop"]));
    row.choose(picked(&["office"]));
    row.read(devices(Standing::Allowed, not));
    assert_eq!(choice(&row), saves(false, "office", "office"));
    row.choose(picked(&["office", "laptop"]));
    row.read(devices(Standing::Stopped, not));
    assert_eq!(row.uncovered(), "");
    assert_eq!(choice(&row), saves(false, "office", "office"));
    row.choose(picked(&["office", "laptop"]));
    row.read(devices(Standing::Stopped, not));
    assert_eq!(choice(&row), saves(false, "laptop office", "laptop office"));
    row.read(Devices {
        every: false,
        devices: vec![device("laptop", not)],
    });
    assert_eq!(choice(&row), saves(false, "laptop", "laptop"));
}

fn saved_in(directory: &str) -> Target {
    Target {
        repository: directory.into(),
        directory: directory.into(),
        placement: None,
    }
}

fn prompts(scope: PromptScope) -> When {
    When::PermissionPrompt { scope }
}

/// The form of a bot that is on and answers every project, with laptop and
/// office linked, of which it answers laptop.
fn form() -> (State, Automation) {
    let saved = placed(prompts(PromptScope::Everywhere), None);
    let mut state = editing_placed(&saved);
    let read = state.devices_to_read().expect("the form shows devices");
    assert_eq!(read.automation, Some(saved.id));
    assert_eq!(state.devices_to_read(), None, "they are asked for once");
    answer(&mut state, read);
    (state, saved)
}

fn answer(state: &mut State, read: DevicesRead) {
    state.update(super::super::Action::DevicesRead {
        form: read.form,
        result: Arc::new(Ok(Devices {
            every: false,
            devices: vec![
                device("laptop", Standing::Allowed),
                device("office", Standing::NotChosen),
            ],
        })),
    });
}

fn choose(state: &mut State, devices: &[&str]) {
    let form = state.draft.as_mut().unwrap();
    form.devices.row.as_mut().unwrap().choose(picked(devices));
}

/// Answers the request in flight with `automation`.
fn received(state: &mut State, automation: &Automation) -> Option<Effect> {
    let (sequence, _) = state.pending.expect("a request is in flight");
    state.update(super::super::Action::Received {
        sequence,
        result: Arc::new(Ok(Response::Automation(Box::new(automation.clone())))),
    })
}

fn chosen_reply(state: &mut State, result: Result<(), String>) -> Option<Effect> {
    let (sequence, _) = state.pending.expect("the devices are being saved");
    state.update(super::super::Action::DevicesChosen {
        sequence,
        result: Arc::new(result),
    })
}

/// One press saves the bot, then its devices, and has it on again last, so
/// that it is never on with devices the person took away.
#[test]
fn saving_chooses_the_devices_before_the_bot_is_on() {
    let (mut state, mut saved) = form();
    assert!(!state.draft_dirty());
    choose(&mut state, &["office"]);
    assert!(state.draft_dirty());
    state.update(super::super::Action::Field(Field::Name, "Renamed".into()));
    let Some(Effect::Request {
        request: super::super::Request::Edit { definition, .. },
        ..
    }) = state.update(super::super::Action::Save)
    else {
        panic!("the bot is saved first: {:?}", state.error);
    };
    saved.definition = definition;
    saved.revision += 1;
    saved.enabled = false;
    let choose_office = |automation| Request::Choose {
        automation,
        every: false,
        devices: vec!["office".into()],
        again: vec!["office".into()],
    };
    let Some(Effect::ChooseDevices { request, .. }) = received(&mut state, &saved) else {
        panic!("then its devices");
    };
    assert_eq!(request, choose_office(saved.id));
    assert!(state.save_blocker().is_some(), "the form waits for them");

    // Refused, they are still there to be saved again.
    let failure = "Couldn't change bots.\nNo answer";
    assert!(chosen_reply(&mut state, Err(failure.into())).is_none());
    assert_eq!(
        state.error.as_deref(),
        Some("Saved, but its devices weren’t. Save again to turn it on.\nNo answer")
    );
    assert!(state.draft_dirty());
    // The bot is as it was saved now, so its folder is looked at first.
    let Some(Effect::Request {
        sequence,
        request: super::super::Request::SetEnabled {
            confirmed: false, ..
        },
    }) = state.update(super::super::Action::Save)
    else {
        panic!("its folder is checked: {:?}", state.error);
    };
    let checked = state.update(super::super::Action::Received {
        sequence,
        result: Arc::new(Err(crate::automations::CONFIRM_ENABLING.into())),
    });
    let Some(Effect::Request {
        request: super::super::Request::Edit { revision, .. },
        ..
    }) = checked
    else {
        panic!("it is saved again: {:?}", state.error);
    };
    assert_eq!(revision, saved.revision);
    saved.revision += 1;
    let Some(Effect::ChooseDevices { request, .. }) = received(&mut state, &saved) else {
        panic!("with its devices");
    };
    assert_eq!(request, choose_office(saved.id));
    let Some(Effect::Request {
        request:
            super::super::Request::SetEnabled {
                revision,
                enabled: true,
                confirmed: true,
                ..
            },
        ..
    }) = chosen_reply(&mut state, Ok(()))
    else {
        panic!("and is on again after that: {:?}", state.error);
    };
    assert_eq!(revision, saved.revision);
    assert!(!state.has_draft());
}

/// A new bot answered no other device before.
#[test]
fn a_new_bot_goes_on_for_this_computer_only() {
    for (on, next) in [
        (false, "Save again for this computer only."),
        (
            true,
            "Save and turn on again to turn it on for this computer only.",
        ),
    ] {
        let (mut state, mut saved) = form();
        choose(&mut state, &["office"]);
        saved.enabled = false;
        state.selected = Some(saved);
        let draft = state.draft.as_mut().unwrap();
        draft.devices.left = draft.devices.unsent();
        draft.devices.row = None;
        draft.devices.failure = Some("No answer".into());
        draft.base = None;
        draft.enabled = false;
        draft.enables = on;
        assert!(state.keeps_unread_devices());
        assert_eq!(
            state.error,
            Some(format!("Saved, but its devices weren’t. {next}\nNo answer"))
        );
    }
}

/// What it says to do next is so for the buttons there are.
#[test]
fn devices_that_were_not_saved_say_what_turns_the_bot_on() {
    let fails = |press, was_on: bool, stays_on: bool| {
        let (mut state, mut saved) = form();
        choose(&mut state, &["office"]);
        state.draft.as_mut().unwrap().enabled = was_on;
        saved.enabled = stays_on;
        state.selected = Some(saved);
        state.draft.as_mut().unwrap().enables = press;
        state.say_devices_unsaved(None, false);
        state.error.unwrap()
    };
    let says = |next| format!("Saved, but its devices weren’t. {next}");
    assert_eq!(fails(false, true, false), says("Save again to turn it on."));
    assert_eq!(
        fails(true, false, false),
        says("Save and turn on again to turn it on.")
    );
    // It is to stay off, or is on already.
    assert_eq!(fails(false, false, false), says("Save again."));
    assert_eq!(fails(false, true, true), says("Save again."));
}

#[test]
fn devices_left_as_they_were_are_not_saved() {
    let (mut state, mut saved) = form();
    state.update(super::super::Action::Field(Field::Name, "Renamed".into()));
    state.update(super::super::Action::Save);
    saved.revision += 1;
    let Some(Effect::Request {
        request: super::super::Request::History { .. },
        ..
    }) = received(&mut state, &saved)
    else {
        panic!("the bot alone is saved");
    };
    assert!(!state.has_draft());
}

/// The devices show only where the bot answers every project, and the form says
/// that it stops answering them before that is saved.
#[test]
fn only_a_bot_for_every_project_has_devices() {
    let (mut state, _) = form();
    let shows = |state: &State| state.draft.as_ref().unwrap().devices_setting().is_some();
    let drops = |state: &State| state.draft.as_ref().unwrap().drops_devices();
    assert!(shows(&state) && drops(&state).is_none());
    choose(&mut state, &["laptop", "office"]);
    state.draft.as_mut().unwrap().scope = PromptScope::Project;
    assert!(!shows(&state));
    let certain = "Saving stops it answering your other devices.";
    assert_eq!(drops(&state), Some(certain));
    assert_eq!(state.draft.as_ref().unwrap().devices_choice(), None);
    state.draft.as_mut().unwrap().scope = PromptScope::Everywhere;
    assert!(
        shows(&state) && state.draft_dirty(),
        "the ticks are still there"
    );

    // Before they are read, or if they can't be, that isn't known.
    let everywhere = placed(prompts(PromptScope::Everywhere), None);
    let mut state = editing_placed(&everywhere);
    state.draft.as_mut().unwrap().scope = PromptScope::Project;
    let perhaps = "If it answers your other devices, saving stops that.";
    assert_eq!(drops(&state), Some(perhaps));

    // One that answers a project may have been stopped on a device before.
    let folder = saved_in("/atlas");
    let saved = placed(prompts(PromptScope::Project), Some(folder));
    let mut state = editing_placed(&saved);
    assert_eq!(state.devices_to_read(), None);
    state.draft.as_mut().unwrap().scope = PromptScope::Everywhere;
    let read = state.devices_to_read().unwrap();
    assert_eq!(read.automation, Some(saved.id));
}

/// The window can go before the form is saved. Its ticks come back with it, but
/// not over a stop there has been since.
#[test]
fn ticks_are_kept_with_an_unsent_form() {
    let (mut state, saved) = form();
    choose(&mut state, &["laptop", "office"]);
    let unsent = state.unsent();
    let mut again = State {
        selected: Some(saved),
        ..State::default()
    };
    again.restore_unsent(unsent);
    again.update(super::super::Action::Edit);
    assert!(again.draft_dirty());
    let read = again.devices_to_read().unwrap();
    answer(&mut again, read);
    let kept = again.draft.as_ref().unwrap().devices_choice().unwrap();
    assert_eq!(kept.devices, ["laptop", "office"]);
    assert_eq!(kept.by_hand, ["office"]);

    let mut row = row(false, vec![device("office", Standing::Stopped)]);
    row.put_back(kept);
    assert_eq!(choice(&row), None);
}

/// Saved before the devices are read, or after that failed, the ticks that came
/// back with the form aren't lost without a word.
#[test]
fn ticks_that_came_back_are_not_dropped_by_an_early_save() {
    for failed in [false, true] {
        let (mut state, mut saved) = form();
        choose(&mut state, &["laptop", "office"]);
        let unsent = state.unsent();
        let mut again = State {
            selected: Some(saved.clone()),
            ..State::default()
        };
        again.restore_unsent(unsent);
        again.update(super::super::Action::Edit);
        let read = again.devices_to_read().unwrap();
        if failed {
            again.update(super::super::Action::DevicesRead {
                form: read.form,
                result: Arc::new(Err("Couldn't read your devices.\nNo answer".into())),
            });
        }
        again.pending = Some((again.sequence, Pending::Save));
        saved.revision += 1;
        assert!(received(&mut again, &saved).is_none());
        let next = if failed {
            "Save again to keep the devices it had.\nNo answer"
        } else {
            "Save again."
        };
        assert_eq!(
            again.error,
            Some(format!("Saved, but its devices weren’t. {next}"))
        );
        assert!(again.notice.is_none() && again.draft_dirty());
        // They are read again, and there to be saved.
        let read = again.devices_to_read().unwrap();
        answer(&mut again, read);
        let kept = again.draft.as_ref().unwrap().devices_choice().unwrap();
        assert_eq!(kept.devices, ["laptop", "office"]);
    }
}

/// A form of the bot with office ticked beside laptop before the window went,
/// where the devices can't be read now.
fn unread_form() -> (State, Automation) {
    let (mut state, saved) = form();
    choose(&mut state, &["laptop", "office"]);
    let unsent = state.unsent();
    let mut again = State {
        selected: Some(saved.clone()),
        ..State::default()
    };
    again.restore_unsent(unsent);
    again.update(super::super::Action::Edit);
    cannot_read(&mut again);
    (again, saved)
}

fn cannot_read(state: &mut State) {
    let read = state.devices_to_read().expect("they are read again");
    state.update(super::super::Action::DevicesRead {
        form: read.form,
        result: Arc::new(Err("Couldn't read your devices.\nNo answer".into())),
    });
}

/// Presses Save and lets the daemon look at the folder, where it is asked to:
/// the bot is being saved then, which pauses it.
fn press_save(state: &mut State, saved: &mut Automation) {
    let mut sent = state.update(super::super::Action::Save);
    if let Some(Effect::Request {
        sequence,
        request: super::super::Request::SetEnabled {
            confirmed: false, ..
        },
    }) = sent
    {
        sent = state.update(super::super::Action::Received {
            sequence,
            result: Arc::new(Err(crate::automations::CONFIRM_ENABLING.into())),
        });
    }
    let Some(Effect::Request {
        request: super::super::Request::Edit { .. },
        ..
    }) = sent
    else {
        panic!("it is saved: {:?}", state.error);
    };
    saved.revision += 1;
    saved.enabled = false;
}

fn turns_on(effect: Option<&Effect>) -> bool {
    matches!(
        effect,
        Some(Effect::Request {
            request: super::super::Request::SetEnabled {
                enabled: true,
                confirmed: true,
                ..
            },
            ..
        })
    )
}

const WITH_THOSE_IT_HAD: &str = "Saved, but its devices weren’t. Save again to turn it on with \
                                 the devices it had.\nNo answer";

/// A form whose ticks came back while the devices can't be read is finished by
/// saving again, as it said: the bot is on with the devices it had. So it is if
/// they are read before that save is answered.
#[test]
fn ticks_that_cannot_be_read_do_not_hold_the_bot_back() {
    for read_meanwhile in [false, true] {
        let (mut state, mut saved) = unread_form();
        press_save(&mut state, &mut saved);
        assert!(received(&mut state, &saved).is_none());
        assert_eq!(state.error.as_deref(), Some(WITH_THOSE_IT_HAD));
        let read = state.devices_to_read().expect("they are read again");
        press_save(&mut state, &mut saved);
        if read_meanwhile {
            answer(&mut state, read);
        }
        let effect = received(&mut state, &saved);
        assert!(turns_on(effect.as_ref()), "{:?}", state.error);
        assert!(!state.has_draft());

        // That they weren't saved is said whether or not that works.
        let (sequence, pending) = state.pending.unwrap();
        state.update(super::super::Action::Received {
            sequence,
            result: Arc::new(Err("Couldn't change bots.\nNo answer".into())),
        });
        assert_eq!(
            state.error.as_deref(),
            Some("Saved, but it’s off. Your choice of devices wasn’t applied.\nNo answer")
        );
        state.pending = Some((sequence, pending));
        saved.enabled = true;
        saved.revision += 1;
        received(&mut state, &saved);
        assert_eq!(
            state.notice.as_deref(),
            Some("Saved. Your choice of devices wasn’t applied.")
        );
    }
}

const NOT_YET: &str = "Saved, but its devices weren’t. Save again to turn it on.";

/// Once the devices are read, the row shows the ticks and saving again saves
/// them. It says so then, and still that the bot is off.
#[test]
fn ticks_read_after_a_save_are_saved_by_the_next() {
    let (mut state, mut saved) = unread_form();
    press_save(&mut state, &mut saved);
    assert!(received(&mut state, &saved).is_none());
    assert_eq!(state.error.as_deref(), Some(WITH_THOSE_IT_HAD));
    let read = state.devices_to_read().expect("they are read again");
    answer(&mut state, read);
    assert_eq!(state.error.as_deref(), Some(NOT_YET));
    assert!(state.draft_dirty());

    press_save(&mut state, &mut saved);
    let Some(Effect::ChooseDevices { request, .. }) = received(&mut state, &saved) else {
        panic!("the devices are saved: {:?}", state.error);
    };
    let laptop_and_office = Request::Choose {
        automation: saved.id,
        every: false,
        devices: vec!["laptop".into(), "office".into()],
        again: vec!["office".into()],
    };
    assert_eq!(request, laptop_and_office);
    assert!(turns_on(chosen_reply(&mut state, Ok(())).as_ref()));
    saved.enabled = true;
    saved.revision += 1;
    received(&mut state, &saved);
    assert_eq!(state.notice.as_deref(), Some("Saved."));
}

/// A second save that is refused leaves the ticks. If they are read by then,
/// the next press saves them. So does one after "Try again".
#[test]
fn each_press_decides_anew_what_becomes_of_the_ticks() {
    let (mut state, mut saved) = unread_form();
    press_save(&mut state, &mut saved);
    received(&mut state, &saved);
    let read = state.devices_to_read().expect("they are read again");
    press_save(&mut state, &mut saved);
    answer(&mut state, read);
    state.pending = None;
    press_save(&mut state, &mut saved);
    let effect = received(&mut state, &saved);
    assert!(matches!(effect, Some(Effect::ChooseDevices { .. })));

    let (mut state, mut saved) = unread_form();
    press_save(&mut state, &mut saved);
    received(&mut state, &saved);
    state.update(super::super::Action::ReadDevices);
    assert_eq!(state.error.as_deref(), Some(NOT_YET));
    press_save(&mut state, &mut saved);
    assert!(received(&mut state, &saved).is_none());
    assert_eq!(state.error.as_deref(), Some(NOT_YET));
}

/// The next press goes on without the ticks as soon as they can't be read, as
/// the form says by then: after "Try again", and after a save that was pressed
/// before the first read was answered.
#[test]
fn ticks_that_still_cannot_be_read_are_said_to_be_left_out_at_once() {
    for early in [false, true] {
        let (mut state, mut saved) = unread_form();
        if early {
            state.update(super::super::Action::ReadDevices);
        }
        press_save(&mut state, &mut saved);
        received(&mut state, &saved);
        if !early {
            state.update(super::super::Action::ReadDevices);
        }
        assert_eq!(state.error.as_deref(), Some(NOT_YET));
        cannot_read(&mut state);
        assert_eq!(state.error.as_deref(), Some(WITH_THOSE_IT_HAD));
        press_save(&mut state, &mut saved);
        let effect = received(&mut state, &saved);
        assert!(turns_on(effect.as_ref()), "{:?}", state.error);
        assert!(!state.has_draft());
    }
}

/// The ticks may be what is stored by the time the devices are read. Nothing of
/// them is left to save then, though the bot may still be off.
#[test]
fn ticks_that_are_stored_already_are_not_said_to_be_unsaved() {
    for enabled in [false, true] {
        let (mut state, mut saved) = unread_form();
        press_save(&mut state, &mut saved);
        saved.enabled = enabled;
        received(&mut state, &saved);
        let read = state.devices_to_read().expect("they are read again");
        state.update(super::super::Action::DevicesRead {
            form: read.form,
            result: Arc::new(Ok(Devices {
                every: false,
                devices: ["laptop", "office"]
                    .map(|name| device(name, Standing::Allowed))
                    .into(),
            })),
        });
        if enabled {
            assert_eq!(state.error, None);
            assert_eq!(state.notice.as_deref(), Some("Saved."));
            continue;
        }
        assert_eq!(
            state.error.as_deref(),
            Some("Saved, but it’s off. Save again to turn it on.")
        );
        press_save(&mut state, &mut saved);
        let effect = received(&mut state, &saved);
        assert!(turns_on(effect.as_ref()), "{:?}", state.error);
    }
}

/// Its page, the inspector and the form say it alike.
#[test]
fn turning_it_on_says_on_which_devices_it_answers() {
    let mut state = State::default();
    let everywhere = When::PermissionPrompt {
        scope: PromptScope::Everywhere,
    };
    let mut bot = placed(everywhere, None);
    bot.enabled = false;
    let says = |state: &State, bot: &Automation| state.before_enabling(bot).unwrap();
    let alone = "Allows or denies what agents ask permission for, in every project.";
    assert!(state.answers_to_read(&bot));
    assert!(!state.answers_to_read(&bot), "asked for once");
    let named = |names: &[&str]| {
        let devices = names.iter().map(|name| device(name, Standing::Allowed));
        let stopped = device("attic", Standing::Stopped);
        devices.chain([stopped]).collect::<Vec<_>>()
    };
    for (every, names, on) in [
        (false, &[][..], ""),
        (false, &["laptop"], " on this computer and laptop"),
        (
            false,
            &["laptop", "office"],
            " on this computer, laptop and office",
        ),
        (
            false,
            &["laptop", "office", "studio"],
            " on this computer and 3 linked devices",
        ),
        (true, &[], " on this computer and every linked device"),
    ] {
        let devices = Devices {
            every,
            devices: named(names),
        };
        assert_eq!(
            row(every, devices.devices.clone()).answered_on(),
            (!on.is_empty()).then(|| on[" on ".len()..].to_owned())
        );
        state.answers_read(bot.id, Ok(devices));
        let said = alone.replace("project.", &format!("project{on}."));
        assert_eq!(says(&state, &bot), said);
    }

    // What isn't known is not left unsaid.
    state.answers_read(bot.id, Err("The connection closed".into()));
    let unsure = "in every project on this computer and any device you chose for it.";
    assert!(says(&state, &bot).ends_with(unsure));

    state.forget_answers(bot.id);
    assert!(state.answers_to_read(&bot), "chosen since");
    bot.definition.when = When::PermissionPrompt {
        scope: PromptScope::Project,
    };
    assert!(!says(&state, &bot).contains("this computer"));
    bot.revision += 1;
    assert!(!state.answers_to_read(&bot), "it can't answer any");
}

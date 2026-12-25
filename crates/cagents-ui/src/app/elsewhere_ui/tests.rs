use super::*;
use crate::{
    agent::ActivityState,
    app::channel_ui::tests::channel_with_a_conversation,
    sidebar::AttentionSummary,
    workspace_model::{ModelChannel, ModelProject},
};

fn app() -> Cagents {
    crate::app::tests::context_inspector_test_app(false)
}

fn at(target: &str) -> ElsewhereComputer {
    ElsewhereComputer {
        target: target.into(),
        device_id: None,
    }
}

fn registry(channel: ChannelId) -> WorkspaceModel {
    WorkspaceModel {
        projects: vec![ModelProject {
            repository: "/home/user/cagents".into(),
            name: "cagents".into(),
            kind: Default::default(),
            ordinal: 1,
        }],
        channels: vec![ModelChannel {
            id: channel,
            repository: "/home/user/cagents".into(),
            title: "fix the build".into(),
            title_source: Default::default(),
            ordinal: 1,
            checkout: None,
            internal: false,
            agent_title: None,
        }],
        ..WorkspaceModel::default()
    }
}

/// Two computers with the same path, name and channel title, even the same
/// channel ID, stay apart: each row carries its own computer and state.
#[test]
fn a_row_is_its_computers_alone() {
    let channel = ChannelId::new();
    let model = registry(channel);
    let working = ChannelActivity {
        open: true,
        attention: AttentionSummary::card(Some(ActivityState::Working), false, None),
    };
    let doing = Shown {
        channels: BTreeMap::from([(channel, working)]),
        away: None,
    };
    let away = Shown {
        away: Some("Away.".into()),
        ..Shown::default()
    };
    let studio = projects(&at("studio"), None, &model, &doing);
    let local = projects(&at(LOCAL), None, &model, &away);
    let [studio] = studio.as_slice() else {
        panic!("one project")
    };
    let [local] = local.as_slice() else {
        panic!("one project")
    };
    assert_eq!(
        (studio.device.as_str(), studio.computer.target.as_str()),
        ("studio", "studio")
    );
    assert_eq!(
        (local.device.as_str(), local.computer.target.as_str()),
        ("This computer", "local")
    );
    assert_ne!(studio.key(), local.key());
    assert!(studio.channels[0].open && studio.channels[0].attention == working.attention);
    assert!(!local.channels[0].open);
    assert_eq!(local.away.as_deref(), Some("Away."));

    // News changes only what it is about, and only when it is new.
    assert_eq!(doing.apply(studio), None);
    let now = away.apply(studio).unwrap();
    assert!(!now.channels[0].open && now.away.is_some());
    assert_eq!(
        ElsewhereProject {
            away: None,
            channels: studio.channels.clone(),
            ..now
        },
        *studio
    );

    // One its own window closed isn't listed here either.
    let mut closed = model;
    closed.closed_projects.push("/home/user/cagents".into());
    assert!(projects(&at("studio"), None, &closed, &Shown::default()).is_empty());
}

/// While a computer's window opens, the row pressed last is where it goes,
/// and another computer's opening is its own.
#[test]
fn the_row_pressed_last_is_shown() {
    let mut app = app();
    let [first, last, other] = [(); 3].map(|()| ChannelId::new());
    drop(app.open_channel_elsewhere(at("studio"), first));
    drop(app.open_channel_elsewhere(at("attic"), other));
    drop(app.open_channel_elsewhere(at("studio"), last));
    assert_eq!(app.elsewhere_ui.opening[&at("studio")], last);
    assert_eq!(app.elsewhere_ui.opening[&at("attic")], other);

    drop(app.elsewhere_opened(Opened {
        computer: at("studio"),
        window: Err(CounterpartFailure::Open(OpenFailure::Other(
            "no route to host".into(),
        ))),
    }));
    assert!(!app.elsewhere_ui.opening.contains_key(&at("studio")));
    assert_eq!(app.elsewhere_ui.opening[&at("attic")], other);
    assert!(
        app.status
            .as_ref()
            .unwrap()
            .message
            .contains("Couldn’t open studio")
    );
}

/// A press is for the computer the row was drawn for. Once the name is
/// another's, a press on the new computer's row is its own, and the old one
/// is refused in a sentence, with nothing said to have opened.
#[test]
fn a_press_is_for_the_computer_its_row_was_drawn_for() {
    let mut app = app();
    let with_id = |id: &str| ElsewhereComputer {
        device_id: Some(id.parse().unwrap()),
        ..at("studio")
    };
    let before = with_id("b6fee368-3b3e-415a-b33b-5c271ed98ba6");
    let after = with_id("5f0c7c1e-9a51-4f4e-8a3c-1b2d3e4f5a6b");
    let [first, second] = [(); 2].map(|()| ChannelId::new());
    drop(app.open_channel_elsewhere(before.clone(), first));
    drop(app.open_channel_elsewhere(after.clone(), second));
    assert_eq!(app.elsewhere_ui.opening[&before], first);
    assert_eq!(app.elsewhere_ui.opening[&after], second);

    drop(app.elsewhere_opened(Opened {
        computer: after,
        window: Err(CounterpartFailure::Open(OpenFailure::Other(
            "no route to host".into(),
        ))),
    }));
    let reason = "studio is another computer now, so nothing was done there.";
    drop(app.elsewhere_opened(Opened {
        computer: before,
        window: Err(CounterpartFailure::Moved(reason.into())),
    }));
    assert!(app.elsewhere_ui.opening.is_empty());
    assert_eq!(app.status.as_ref().unwrap().message, reason);
}

/// A window sent to a channel shows it once it has it, and gives up on one
/// that never comes; a later wait outlives an earlier one's expiry.
#[test]
fn a_window_waits_for_the_channel_it_was_opened_for() {
    let (mut app, _, survivor, _) = channel_with_a_conversation();
    drop(app.await_channel(survivor));
    assert_eq!(app.durable.active_channel, Some(survivor));
    assert_eq!(app.elsewhere_ui.awaited, None);

    let missing = ChannelId::new();
    drop(app.await_channel(missing));
    let earlier = app.elsewhere_ui.wait;
    drop(app.await_channel(missing));
    app.channel_activation_expired(earlier);
    assert_eq!(app.elsewhere_ui.awaited, Some(missing));
    app.channel_activation_expired(app.elsewhere_ui.wait);
    assert_eq!(app.elsewhere_ui.awaited, None);
    assert_eq!(app.durable.active_channel, Some(survivor));
    assert!(app.status.is_some());

    // Going somewhere else meanwhile ends the wait.
    drop(app.await_channel(missing));
    app.status = None;
    app.stop_awaiting_channel();
    app.channel_activation_expired(app.elsewhere_ui.wait);
    assert!(app.status.is_none());
}

/// Without the experiment, nothing is listed and nothing redrawn.
#[test]
fn a_window_for_one_computer_lists_no_other() {
    let mut app = app();
    let revision = sidebar::SharedRevisioned::revision(&app.sidebar_model.elsewhere);
    app.sync_elsewhere();
    assert!(app.sidebar_model.elsewhere.is_empty());
    assert_eq!(
        sidebar::SharedRevisioned::revision(&app.sidebar_model.elsewhere),
        revision
    );
}

/// News of another computer rebinds nothing, and still holds the row of a
/// request that arrives while the pointer is over the list.
#[test]
fn a_request_that_arrives_under_the_pointer_keeps_its_row() {
    let channel = ChannelId::new();
    let model = registry(channel);
    let doing = |state| Shown {
        channels: BTreeMap::from([(
            channel,
            ChannelActivity {
                open: true,
                attention: AttentionSummary::card(Some(state), false, None),
            },
        )]),
        away: None,
    };
    let mut app = app();
    let quiet = projects(&at("studio"), None, &model, &Shown::default());
    sidebar::SharedRevisioned::set(
        &mut app.sidebar_model.elsewhere,
        quiet.into_iter().map(Arc::new).collect(),
    );
    app.sidebar_state
        .apply(&SidebarAction::SetFilter(sidebar::SidebarFilter::Attention));
    app.sidebar_state
        .hover_list(&app.sidebar_model, false, true);
    assert!(!app.sidebar_state.holds_elsewhere(channel));

    let asks = doing(ActivityState::Question);
    let asking = asks.apply(&app.sidebar_model.elsewhere[0]).unwrap();
    app.show_elsewhere(vec![(0, asking)]);
    assert!(app.sidebar_state.holds_elsewhere(channel));

    // Answered elsewhere, the row stays under the pointer until it leaves.
    let done = Shown::default().apply(&app.sidebar_model.elsewhere[0]);
    app.show_elsewhere(vec![(0, done.unwrap())]);
    assert!(app.sidebar_state.holds_elsewhere(channel));
    app.sidebar_state
        .hover_list(&app.sidebar_model, false, false);
    assert!(!app.sidebar_state.holds_elsewhere(channel));
}

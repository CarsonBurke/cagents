use std::path::PathBuf;

use super::*;
use crate::model::ChannelId;
use crate::workspace_model::{
    ModelChannel, ModelProject, delta::ViewChanges, views::Scope, views::View,
};

fn app() -> Cagents {
    crate::app::tests::context_inspector_test_app(false)
}

fn show_devices(app: &mut Cagents) {
    app.settings
        .set_experiment(crate::settings::Experiment::MultiDeviceWindow, true);
}

/// A run of `updates` from `endpoint`'s observer.
fn arrived(endpoint: DeviceEndpoint, updates: Vec<ModelUpdate>) -> Arrived {
    let (sender, source) = async_channel::unbounded();
    let mut updates = updates.into_iter();
    let first = updates.next().unwrap();
    for update in updates {
        sender.try_send(update).unwrap();
    }
    Arrived {
        endpoint,
        first: ingress::Arrival::detached(first),
        source,
    }
}

fn registry(identity: uuid::Uuid, sequence: u64, channel: ChannelId) -> WorkspaceModel {
    let repository = PathBuf::from("/studio/repo");
    let mut view = View::empty(Scope::Channel(channel));
    view.revision = sequence;
    WorkspaceModel {
        identity,
        sequence,
        projects: vec![ModelProject {
            repository: repository.clone(),
            name: "repo".into(),
            kind: Default::default(),
            ordinal: 1,
        }],
        channels: vec![ModelChannel {
            id: channel,
            repository,
            title: "on the studio".into(),
            title_source: Default::default(),
            ordinal: 1,
            checkout: None,
            internal: false,
            agent_title: None,
        }],
        views: vec![view],
        ..WorkspaceModel::default()
    }
}

fn connected(model: WorkspaceModel) -> ModelUpdate {
    ModelUpdate::ConnectedClosed {
        model,
        closed: Vec::new(),
        proof: None,
    }
}

/// Whether the publisher handshake `update` asks is answered yes.
fn publisher(identity: uuid::Uuid) -> (ModelUpdate, std::sync::mpsc::Receiver<bool>) {
    let (ready, answer) = std::sync::mpsc::sync_channel(1);
    (ModelUpdate::PublisherConnected { identity, ready }, answer)
}

/// Other devices are observed only in a window that shows several, and
/// never by the first-frame probe.
fn opened(first_frame_probe: bool) -> State {
    let mut state = State::for_window(first_frame_probe);
    state.window_opened();
    state
}

#[test]
fn only_a_window_showing_several_devices_observes_them() {
    let mut app = app();
    app.device_mirrors = opened(false);
    assert!(app.device_mirror_subscription().is_none());
    show_devices(&mut app);
    assert!(app.device_mirror_subscription().is_some());

    app.device_mirrors = opened(true);
    assert!(app.device_mirror_subscription().is_none(), "the probe");
}

/// No device is observed, and no SSH started for one, until the main
/// window has opened: its first frame comes first.
#[test]
fn devices_are_observed_only_once_the_main_window_opened() {
    let mut app = app();
    show_devices(&mut app);
    app.device_mirrors = State::for_window(false);
    assert!(app.device_mirror_subscription().is_none());

    let main = cosmic::iced::window::Id::unique();
    app.core.set_main_window_id(Some(main));
    let other = cosmic::iced::window::Id::unique();
    drop(app.update(Message::StartupWindowOpened(other)));
    assert!(
        app.device_mirror_subscription().is_none(),
        "another window opening is not the main window's first frame"
    );
    drop(app.update(Message::StartupWindowOpened(main)));
    assert!(app.device_mirror_subscription().is_some());

    app.device_mirrors = State::for_window(true);
    drop(app.update(Message::StartupWindowOpened(main)));
    assert!(app.device_mirror_subscription().is_none(), "the probe");
}

/// With only its primary, a window observes nothing more, however its
/// devices were listed.
#[test]
fn the_primary_is_never_observed_twice() {
    let primary = crate::device::registry().primary();
    assert!(distinct(&[primary, primary], primary, DeviceEndpoint::device_id).is_empty());
}

/// Every device's copy is its own: updates from one change neither the
/// window's model nor another's copy. Two profiles for one computer are
/// observed once, and the window stops keeping a device it no longer
/// lists, though a failed read of the list keeps it.
#[test]
fn each_device_keeps_its_own_registry() {
    const CHILD: &str = "CAGENTS_TEST_DEVICE_MIRRORS";
    const TEST: &str = "app::device_mirrors::tests::each_device_keeps_its_own_registry";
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

    // Two profiles for the studio, and a laptop whose daemon has never
    // answered, beside this computer, which stays the primary.
    let studio_id = "0b7d1f0e-8f5c-4b51-9a4e-3f3f7d2c9a11";
    let configuration = crate::device::configuration_path().unwrap();
    std::fs::create_dir_all(configuration.parent().unwrap()).unwrap();
    std::fs::write(
        &configuration,
        format!(
            r#"{{"devices":[
                {{"name":"studio","host":"fixture-studio","executable":"cagents","device_id":"{studio_id}"}},
                {{"name":"studio-again","host":"fixture-studio.lan","executable":"cagents","device_id":"{studio_id}"}},
                {{"name":"laptop","host":"fixture-laptop","executable":"cagents"}}
            ]}}"#
        ),
    )
    .unwrap();
    let listed = saved_endpoints().unwrap();
    let [studio, again, laptop] = ["studio", "studio-again", "laptop"]
        .map(|name| crate::device::registry().remote_by_name(name).unwrap());
    assert_eq!(
        listed,
        [studio, again, laptop],
        "this computer is the primary"
    );

    // Under a remote primary, this computer and every profile that reaches
    // the primary's computer are left out once their IDs are known; one
    // whose ID isn't known yet is kept until it is.
    let id = |endpoint: DeviceEndpoint| {
        (endpoint == DeviceEndpoint::LOCAL || endpoint == again || endpoint == studio)
            .then(|| studio.device_id().unwrap())
    };
    assert_eq!(
        distinct(&[DeviceEndpoint::LOCAL, again, laptop], studio, id),
        [laptop]
    );
    assert_eq!(
        distinct(&[DeviceEndpoint::LOCAL, again, laptop], studio, |_| None),
        [DeviceEndpoint::LOCAL, again, laptop]
    );

    let mut app = app();
    show_devices(&mut app);
    app.device_mirrors_listed(Ok(listed.clone()));
    assert_eq!(app.device_mirrors.observed(), [studio, laptop]);
    let window = (*app.workspace_model).clone();
    let floor = app.shared_views.snapshot_sequence;

    let identity = uuid::Uuid::new_v4();
    let channel = ChannelId::new();
    let _ = app.device_model_arrived(arrived(
        studio,
        vec![connected(registry(identity, 4, channel))],
    ));
    let held = app.device_registry(studio).unwrap();
    assert_eq!(held.identity, identity);
    assert!(held.channel(channel).is_some());
    assert!(app.device_registry(laptop).is_none());
    // The sidebar lists the studio's project after the window's own, by the
    // name that opens the studio.
    let own = sidebar::SharedRevisioned::revision(&app.sidebar_model.projects);
    let [listed_project] = app.sidebar_model.elsewhere.as_slice() else {
        panic!("one project elsewhere")
    };
    assert_eq!(listed_project.computer.target, "studio");
    assert_eq!(listed_project.computer.device_id, studio.device_id());
    assert_eq!(listed_project.channels[0].id, channel);
    assert_eq!(listed_project.away, None);
    let lost = |endpoint| device_activity::Arrived {
        endpoint,
        told: device_activity::Told::Lost(
            device_activity::Topic::Sessions,
            device_activity::Loss::Silent,
        ),
    };
    app.device_activity_arrived(lost(studio));
    let away = &app.sidebar_model.elsewhere[0];
    assert!(
        away.away.is_some() && away.channels.len() == 1,
        "its rows stay"
    );
    let revision = sidebar::SharedRevisioned::revision(&app.sidebar_model.elsewhere);
    app.device_activity_arrived(lost(studio));
    app.device_activity_arrived(lost(again));
    assert_eq!(
        sidebar::SharedRevisioned::revision(&app.sidebar_model.elsewhere),
        revision
    );
    assert_eq!(
        sidebar::SharedRevisioned::revision(&app.sidebar_model.projects),
        own
    );
    assert!(
        app.workspace_model == window,
        "the window's own model is the primary's"
    );
    assert_eq!(app.shared_views.snapshot_sequence, floor);

    // An edge, and a publisher handshake, are answered from the studio's copy.
    let created = ChannelId::new();
    let edge = registry(identity, 5, created);
    let (same, yes) = publisher(identity);
    let (other, no) = publisher(uuid::Uuid::new_v4());
    let _ = app.device_model_arrived(arrived(
        studio,
        vec![
            ModelUpdate::Changed {
                sequence: 5,
                edit: crate::workspace_model::ModelEdit::ResetNavigation {
                    repository: PathBuf::from("/studio/repo"),
                },
                changes: super::super::workspace_model_sync::EdgeChanges {
                    identity: Some(identity),
                    views: ViewChanges {
                        sequence: 5,
                        views: edge.views.clone(),
                        ..ViewChanges::default()
                    },
                    effects: crate::workspace_model::delta::EditEffects {
                        channels: edge.channels.clone(),
                        ..Default::default()
                    },
                },
            },
            same,
            other,
        ],
    ));
    let held = app.device_registry(studio).unwrap();
    assert!(held.channel(created).is_some() && held.channel(channel).is_some());
    assert_eq!(held.sequence, 5);
    assert_eq!(yes.try_recv(), Ok(true));
    assert_eq!(no.try_recv(), Ok(false));
    assert!(app.workspace_model == window);

    // The second profile reaches the same computer: it keeps nothing.
    let (asked, refused) = publisher(identity);
    let _ = app.device_model_arrived(arrived(
        again,
        vec![connected(registry(identity, 9, ChannelId::new())), asked],
    ));
    assert!(app.device_registry(again).is_none());
    assert_eq!(refused.try_recv(), Ok(false));
    assert_eq!(app.device_registry(studio).unwrap().sequence, 5);

    // A row of a computer no longer observed goes with the next news of any.
    let mut twice = (*app.sidebar_model.elsewhere).clone();
    let mut duplicate = (*twice[0]).clone();
    duplicate.computer.target = "again".into();
    twice.push(Arc::new(duplicate));
    app.sidebar_model.elsewhere = twice.into();
    app.device_activity_arrived(lost(laptop));
    assert!(
        app.sidebar_model
            .elsewhere
            .iter()
            .all(|project| project.computer.target == "studio")
            && !app.sidebar_model.elsewhere.is_empty()
    );

    // Rows drawn before the studio's ID was known take it with any news, so
    // that a press carries it.
    let mut unnamed = (*app.sidebar_model.elsewhere).clone();
    for project in &mut unnamed {
        Arc::make_mut(project).computer.device_id = None;
    }
    app.sidebar_model.elsewhere = unnamed.into();
    app.device_activity_arrived(lost(laptop));
    let shown = &app.sidebar_model.elsewhere[0].computer;
    assert!(shown.device_id.is_some() && shown.device_id == studio.device_id());

    // A link names both computers, so nothing here can be linked until this
    // one has an ID too.
    assert_eq!(app.sidebar_model.elsewhere[0].link, None);
    crate::device::test_support::record_local_device_id(
        "b6fee368-3b3e-415a-b33b-5c271ed98ba6".parse().unwrap(),
    );
    drop(app.settle_elsewhere_links());
    assert_eq!(app.sidebar_model.elsewhere[0].link, studio.device_id());

    // Away since before, it is asked nothing, and so this one isn't either.
    assert!(app.elsewhere_links.origins.asked().is_empty());
    let back = |endpoint| device_activity::Arrived {
        endpoint,
        told: device_activity::Told::Sessions(Default::default()),
    };
    app.device_activity_arrived(back(studio));
    drop(app.settle_elsewhere_links());
    let primary = crate::device::registry().primary();
    assert_eq!(app.elsewhere_links.origins.asked(), [studio, primary]);
    // What it told is kept while it is away again, so that its rows stay
    // where they are.
    let told = app.elsewhere_links.origins.told(studio, Vec::new());
    assert!(app.elsewhere_links.origins.hear(told));
    let told = app.elsewhere_links.origins.told(primary, Vec::new());
    assert!(app.elsewhere_links.origins.hear(told));
    app.device_activity_arrived(lost(studio));
    drop(app.settle_elsewhere_links());
    assert!(app.elsewhere_links.origins.asked().is_empty());
    assert_eq!(app.elsewhere_links.origins.evidence().len(), 2);
    // Back again, it is looked at anew. This computer was never away, and
    // says only what changed.
    app.device_activity_arrived(back(studio));
    drop(app.settle_elsewhere_links());
    assert_eq!(app.elsewhere_links.origins.asked(), [studio, primary]);
    assert_eq!(app.elsewhere_links.origins.seen(studio), None);
    assert_eq!(app.elsewhere_links.origins.seen(primary), Some("told"));

    // A linked project keeps its place while its computer is away, and when
    // it answers with other channels.
    let join = Some(sidebar::ElsewhereJoin {
        here: Some("/home/user/repo".into()),
        first: app.sidebar_model.elsewhere[0].key(),
        shared: false,
    });
    let mut linked = (*app.sidebar_model.elsewhere).clone();
    Arc::make_mut(&mut linked[0]).joined.clone_from(&join);
    app.sidebar_model.elsewhere = linked.into();
    app.device_activity_arrived(lost(studio));
    assert_eq!(app.sidebar_model.elsewhere[0].joined, join);
    let renewed = ChannelId::new();
    let _ = app.device_model_arrived(arrived(
        studio,
        vec![connected(registry(identity, 6, renewed))],
    ));
    let shown = &app.sidebar_model.elsewhere[0];
    assert_eq!(shown.channels[0].id, renewed);
    assert_eq!(shown.joined, join);

    // Hidden behind the experiment, and kept across a failed read.
    app.settings
        .set_experiment(crate::settings::Experiment::MultiDeviceWindow, false);
    assert!(app.device_registry(studio).is_none());
    app.sync_elsewhere();
    assert!(app.sidebar_model.elsewhere.is_empty());
    show_devices(&mut app);
    app.device_mirrors_listed(Err("unreadable".into()));
    assert!(app.device_registry(studio).is_some());
    assert!(!app.sidebar_model.elsewhere.is_empty());

    // Its host edited: this process still reaches the first one, and the ID
    // left in the file doesn't say who answers at the new host.
    let saved = std::fs::read_to_string(&configuration).unwrap();
    let moved = saved.replace(r#""fixture-studio""#, r#""fixture-moved""#);
    assert_ne!(moved, saved);
    std::fs::write(&configuration, moved).unwrap();
    assert_eq!(saved_endpoints().unwrap(), [again, laptop]);

    // The name saved for another computer isn't listed as the first either.
    let other_id = "5f0c7c1e-9a51-4f4e-8a3c-1b2d3e4f5a6b";
    std::fs::write(&configuration, saved.replace(studio_id, other_id)).unwrap();
    let bindings = configuration.with_file_name("device-bindings.json");
    assert!(!bindings.exists(), "nothing connected to bind a name");
    assert_eq!(saved_endpoints().unwrap(), [laptop]);

    // Removed from the saved devices: forgotten.
    app.device_mirrors_listed(Ok(vec![laptop]));
    assert!(app.device_registry(studio).is_none());
    assert_eq!(app.device_mirrors.observed(), [laptop]);
    assert!(app.sidebar_model.elsewhere.is_empty());
}

/// A daemon with no shared workspace leaves nothing of an earlier one.
#[test]
fn an_unavailable_registry_forgets_the_copy() {
    let mut copy = RegistryCopy::default();
    assert!(apply_device_update(
        &mut copy,
        connected(registry(uuid::Uuid::new_v4(), 3, ChannelId::new()))
    ));
    assert!(apply_device_update(
        &mut copy,
        ModelUpdate::Unavailable("no registry".into())
    ));
    assert!(copy.model().is_none());
}

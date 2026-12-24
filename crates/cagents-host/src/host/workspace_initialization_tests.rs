//! A daemon that stopped partway through opening the workspace leaves it for
//! the next owner to finish.
use super::{HostState, SharedHost, daemon, fixture_test, initialize_serving_host, model, state};
use crate::model::{
    BrowserId, BrowserRestoreFidelity, BrowserSession, CardId, CardKind, ProjectKind,
};
use crate::process::CommandSpec;
use crate::workspace_model::{
    CheckoutFixture, ModelEdit,
    views::{Pane, Scope},
};
use std::{path::Path, sync::Arc, time::Duration};

#[test]
fn a_new_owner_repeats_partially_committed_workspace_initialization() {
    const ATTEMPT: &str = "CAGENTS_TEST_WORKSPACE_INITIALIZATION_ATTEMPT";
    match std::env::var(ATTEMPT).as_deref() {
        Ok("first") => initialize_workspace(true),
        Ok("second") => initialize_workspace(false),
        _ => {
            let directory = fixture_test::root("workspace-init-", Path::new("/var/tmp"));
            let root = directory.path();
            let temp = root.join("tmp");
            std::fs::create_dir(&temp).unwrap();
            let name = fixture_test::libtest_name(concat!(
                module_path!(),
                "::a_new_owner_repeats_partially_committed_workspace_initialization"
            ));
            let command =
                fixture_test::exact(CommandSpec::new(std::env::current_exe().unwrap()), name);
            let command = fixture_test::retain_env(command, fixture_test::DELEGATED_ENV);
            let command = fixture_test::private_paths(command, root, &root.join("run"))
                .env("PATH", "/usr/bin:/bin")
                .env("XDG_STATE_HOME", root.join("state"))
                .env("TMPDIR", temp)
                .timeout(Duration::from_secs(120));
            for attempt in ["first", "second"] {
                fixture_test::run(&command.clone().env(ATTEMPT, attempt));
            }
        }
    }
}

fn initialize_workspace(first: bool) {
    let paths = daemon::RuntimePaths::discover().unwrap();
    assert_eq!(!paths.lock.exists(), first);
    let proof = daemon::new_host_session_proof().unwrap();
    let _lease = daemon::HostLease::acquire(&paths, &proof).unwrap();
    let _claim = crate::instance::state_claim::claim_daemon_state(
        &paths.lock,
        proof.host_session_id.as_str(),
    )
    .unwrap();
    let host: SharedHost = Arc::new(state::HostLock::new(HostState::new(proof)));
    let initialize =
        || initialize_serving_host(&host, &paths, first, true, false, Default::default());
    // Opening an already current store changes nothing in it.
    let saved = || {
        model::Registry::open()
            .unwrap()
            .subscriber_snapshot()
            .unwrap()
    };

    if !first {
        let before = saved();
        let (_notifications, _activity, _record, durable) = initialize().unwrap();
        assert!(durable);
        let writer = host.services().workspace_registry().unwrap();
        let after = writer.lock().unwrap().subscriber_snapshot().unwrap();
        assert_eq!(after, before);
        return;
    }

    let checkout = CheckoutFixture::new();
    let pane = Pane {
        id: CardId::new(),
        title: "browser".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 1.,
        kind: CardKind::Browser(BrowserSession {
            id: BrowserId::new(),
            current_url: "https://example.com".parse().unwrap(),
            history: Vec::new(),
            history_index: 0,
            scroll_x: 0.,
            scroll_y: 0.,
            fidelity: BrowserRestoreFidelity::UrlOnly,
        }),
        scope: None,
    };
    let mut registry = model::Registry::open().unwrap();
    for edit in [
        ModelEdit::OpenProject {
            repository: checkout.repository.clone(),
            name: "repo".into(),
            kind: ProjectKind::Git,
        },
        ModelEdit::SeedView {
            scope: Scope::Worktree {
                repository: checkout.repository.clone(),
                path: checkout.linked.clone(),
            },
            panes: vec![pane.clone()],
            closed: Vec::new(),
        },
    ] {
        registry.apply(&edit).unwrap();
    }
    let path = registry.path().to_owned();
    drop(registry);
    let current = model::Registry::stored_schema().unwrap().unwrap();
    assert_eq!(
        model::Registry::downgrade(current - 1).unwrap(),
        Some(current)
    );

    // Startup commits its migrations and moves the strip before it finds a
    // required writer missing. What it committed stays.
    let db = rusqlite::Connection::open(path).unwrap();
    assert_eq!(db.execute("DELETE FROM mailbox_key", []).unwrap(), 1);
    let Err(error) = initialize() else {
        panic!("strict initialization succeeded without a mailbox key")
    };
    assert!(
        error
            .to_string()
            .contains("reopen every required workspace writer"),
        "{error}"
    );
    assert!(host.lock().unwrap().model_path().is_none());
    assert_eq!(model::Registry::stored_schema().unwrap(), Some(current));
    let data = crate::instance::project_dirs().unwrap();
    assert!(data.data_dir().join("chat-deliveries.sqlite3").is_file());
    let (model, _) = saved();
    let [channel] = model.channels.as_slice() else {
        panic!("the strip moved into {} channels", model.channels.len())
    };
    assert_eq!(channel.checkout.as_ref(), Some(&checkout.linked));
    let view = model
        .views
        .iter()
        .find(|view| view.scope == Scope::Channel(channel.id))
        .unwrap();
    assert_eq!(view.panes, [pane]);
    db.execute(
        "INSERT INTO mailbox_key(key, secret) VALUES (0, randomblob(32))",
        [],
    )
    .unwrap();
}

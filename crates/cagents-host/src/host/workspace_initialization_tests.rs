use super::{HostState, SharedHost, daemon, fixture_test, initialize_serving_host, model, state};
use crate::model::{BrowserId, BrowserSession, CardId, CardKind, ProjectKind};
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
        Ok("retry") => initialize_workspace(false),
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
            let command = fixture_test::retain_env(command, &["PATH"]);
            let command = fixture_test::private_paths(command, root, &root.join("run"))
                .env("XDG_STATE_HOME", root.join("state"))
                .env("TMPDIR", temp)
                .timeout(Duration::from_secs(30));
            for attempt in ["first", "retry"] {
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
    let read_snapshot = || {
        model::Registry::read_reopening_workspace(model::Registry::subscriber_snapshot_in_snapshot)
            .unwrap()
    };
    let data = crate::instance::project_dirs().unwrap();
    let ledger_path = data.data_dir().join("chat-deliveries.sqlite3");

    if first {
        let checkout = CheckoutFixture::new();
        let pane = Pane {
            id: CardId::new(),
            title: "browser".into(),
            user_title: None,
            pending_terminal_start: false,
            width_fraction: 1.,
            scope: None,
            kind: CardKind::Browser(BrowserSession {
                id: BrowserId::new(),
                current_url: "https://example.com".parse().unwrap(),
                history: vec![],
                history_index: 0,
                scroll_x: 0.,
                scroll_y: 0.,
                fidelity: crate::model::BrowserRestoreFidelity::UrlOnly,
            }),
        };
        let mut registry = model::Registry::open().unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: checkout.repository.clone(),
                name: "repo".into(),
                kind: ProjectKind::Git,
            })
            .unwrap();
        registry
            .apply(&ModelEdit::SeedView {
                scope: Scope::Worktree {
                    repository: checkout.repository.clone(),
                    path: checkout.linked.clone(),
                },
                panes: vec![pane.clone()],
                closed: vec![],
            })
            .unwrap();
        let registry_path = registry.path().to_owned();
        drop(registry);
        let current_schema = model::Registry::stored_schema().unwrap().unwrap();
        assert_eq!(
            model::Registry::downgrade(current_schema - 1).unwrap(),
            Some(current_schema)
        );

        // Strict startup may commit its migrations and repair before a required
        // writer is found unavailable. Leave the committed databases in place.
        let db = rusqlite::Connection::open(registry_path).unwrap();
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
        assert_eq!(
            model::Registry::stored_schema().unwrap(),
            Some(current_schema)
        );
        assert!(ledger_path.is_file());
        let (model, _) = read_snapshot();
        assert_eq!(model.channels.len(), 1);
        assert_eq!(model.channels[0].checkout.as_ref(), Some(&checkout.linked));
        let view = model
            .views
            .iter()
            .find(|view| view.scope == Scope::Channel(model.channels[0].id))
            .unwrap();
        assert_eq!(view.panes, [pane]);
        // Clear the fixture fault after inspecting the failed owner's writes.
        db.execute(
            "INSERT INTO mailbox_key(key, secret) VALUES (0, randomblob(32))",
            [],
        )
        .unwrap();
        return;
    }

    let before = read_snapshot();
    let (_notifications, _activity, durable) = initialize().unwrap();
    assert!(durable);
    let writer = host.lock().unwrap().workspace_registry.clone().unwrap();
    let after = writer.lock().unwrap().subscriber_snapshot().unwrap();
    assert_eq!(after, before);
}

use super::*;
use crate::model::{BootId, HostIncarnation, HostSessionId, LaunchRecipe};
use crate::repository::test_fixture::isolated_fixture_case;
use std::os::unix::fs::DirBuilderExt;

#[test]
fn failed_upgrade_stop_requires_its_listener_to_be_unserved() {
    // An unrelated fork can hold the listener open until it execs, even
    // with close-on-exec. Only this fixture may own the kernel listener.
    if isolated_fixture_case(concat!(
        module_path!(),
        "::failed_upgrade_stop_requires_its_listener_to_be_unserved"
    )) {
        return;
    }
    // Darwin's usual per-user TMPDIR can exceed the Codex listener's address
    // limit before the allocation identifier and socket name are appended.
    #[cfg(target_os = "macos")]
    let root = tempfile::tempdir_in("/private/var/tmp").unwrap();
    #[cfg(not(target_os = "macos"))]
    let root = tempfile::tempdir().unwrap();
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("failed-upgrade-stop"),
        host_incarnation: HostIncarnation::new("failed-upgrade-stop"),
        boot_id: BootId::new("failed-upgrade-stop"),
    };
    let mut session = Session {
        id: TerminalId::new(),
        launch: chat::Launch {
            provider: Provider::Codex,
            recipe: LaunchRecipe {
                program: "codex".into(),
                arguments: vec!["--remote".into(), "unix://".into()],
                working_directory: root.path().into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    assert!(session.claim_owned_codex_listener(root.path(), &proof));
    let socket = &session.owned_codex_listener.as_ref().unwrap().socket;
    let allocation = socket.parent().unwrap();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(allocation)
        .unwrap();
    let listener = crate::descriptor::bind(socket).unwrap();

    assert_eq!(
        return_listener_allocation_checked(&session, true).unwrap_err(),
        "The failed restart still serves its local listener"
    );
    assert!(allocation.exists());
    // Existing retirement callers retain served allocations without failing.
    return_listener_allocation(&session).unwrap();
    assert!(allocation.exists());

    drop(listener);
    return_listener_allocation_checked(&session, true).unwrap();
    assert!(!allocation.exists());
}

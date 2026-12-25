use super::*;
use crate::model::{
    BootId, HostIncarnation, HostSessionId, HostSessionProof, TerminalContinuity, TerminalId,
    TerminalSession,
};

fn live(proof: &HostSessionProof) -> TerminalContinuity {
    TerminalContinuity::Live {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    }
}

#[test]
fn observed_retained_capability_requires_the_exact_valid_owner_and_never_downgrades() {
    for confirmed in [false, true] {
        let (observed, _) = pair(confirmed);
        let mut source = observed.clone();
        source.native_continuity = NativeContinuity::ReconnectOnly;
        for mutation in 0..5 {
            let mut foreign = observed.clone();
            match mutation {
                0 => foreign.id = TerminalId::new(),
                1 => foreign.proof.as_mut().unwrap().host_incarnation = "another-owner".into(),
                2 => foreign.launch.provider = Provider::Codex,
                3 => {
                    foreign
                        .launch
                        .recipe
                        .environment
                        .insert("CLAUDE_CONFIG_DIR".into(), "/another-account".into());
                }
                _ => foreign.launch.recipe.arguments.push("--different".into()),
            }
            let mut retained = source.clone();
            retained.learn_native_continuity_from(&foreign);
            assert_eq!(retained, source);
        }
        let mut missing_proof = source.clone();
        missing_proof.proof = None;
        missing_proof.learn_native_continuity(&observed.native_continuity);
        assert_eq!(
            missing_proof.native_continuity,
            NativeContinuity::ReconnectOnly
        );
        source.learn_native_continuity_from(&observed);
        assert_eq!(source, observed);
        assert!(source.has_valid_native_continuity());
        source.learn_native_continuity(&NativeContinuity::ReconnectOnly);
        assert_eq!(source, observed);
        source.learn_native_continuity(&NativeContinuity::RetainedClaudeActor { protocol: 3 });
        assert_eq!(source, observed);
    }
}

fn pair(confirmed: bool) -> (Session, Session) {
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("paired-host"),
        boot_id: BootId::new("paired-boot"),
        host_incarnation: HostIncarnation::new("old-daemon"),
    };
    let id = TerminalId::new();
    let recipe = LaunchRecipe {
        program: "claude".into(),
        arguments: Vec::new(),
        working_directory: "/paired-project".into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let previous = Session {
        id,
        launch: Launch {
            provider: Provider::Claude,
            recipe: recipe.clone(),
            session_id: confirmed.then(|| uuid::Uuid::new_v4().to_string()),
            draft_model: None,
        },
        proof: Some(proof.clone()),
        terminal: Some(Box::new(TerminalSession {
            id,
            launch: recipe,
            continuity: live(&proof),
            resume_hint: None,
            transcript_path: None,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
        })),
        owned_codex_listener: None,
        native_continuity: NativeContinuity::RetainedClaudeActor { protocol: 2 },
    };
    let mut successor = previous.clone();
    successor.proof.as_mut().unwrap().host_incarnation = HostIncarnation::new("new-daemon");
    successor.terminal.as_mut().unwrap().continuity = live(successor.proof.as_ref().unwrap());
    (previous, successor)
}

#[test]
fn retained_pre_id_upgrade_learns_only_exact_confirmed_identity() {
    let (source, mut replacement) = pair(false);
    assert!(is_upgrade_recovery(&source, &replacement));
    replacement.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    assert!(is_upgrade_identity_learning(&source, &replacement));
    for mutation in 0..9 {
        let mut old = source.clone();
        let mut new = replacement.clone();
        match mutation {
            0 => old.launch.session_id = Some(uuid::Uuid::new_v4().to_string()),
            1 => old.native_continuity = NativeContinuity::ReconnectOnly,
            2 => {
                new.launch
                    .recipe
                    .environment
                    .insert("CLAUDE_CONFIG_DIR".into(), "/other-account".into());
            }
            3 => new.launch.recipe.arguments.push("--other-model".into()),
            4 => new.proof = old.proof.clone(),
            5 => new.proof.as_mut().unwrap().boot_id = "other-boot".into(),
            6 => new.id = TerminalId::new(),
            7 => new.launch.session_id = Some("invalid-provider-identity".into()),
            _ => new.terminal.as_mut().unwrap().continuity = live(old.proof.as_ref().unwrap()),
        }
        assert!(
            !is_upgrade_identity_learning(&old, &new),
            "mutation {mutation}"
        );
    }
    let mut known = source;
    known.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    assert!(
        !is_upgrade_recovery(&known, &replacement),
        "two known IDs never prove a reset lineage"
    );
}

#[test]
fn retained_claude_pair_accepts_only_exact_terminal_and_proof_rotation() {
    for confirmed in [false, true] {
        let (previous, successor) = pair(confirmed);
        assert_ne!(previous.terminal, successor.terminal);
        assert!(successor.retains_native_pair_from(&previous));
        // Persistence independently checks the enclosing pane/provider/
        // launch descriptor before consulting this terminal-only gate.
        assert_eq!(previous.id, successor.id);
        assert_eq!(previous.launch, successor.launch);
        for mutation in 0..8 {
            let mut changed = successor.clone();
            match mutation {
                0 => changed.terminal = None,
                1 => changed.terminal.as_mut().unwrap().id = TerminalId::new(),
                2 => changed
                    .terminal
                    .as_mut()
                    .unwrap()
                    .launch
                    .arguments
                    .push("--different".into()),
                3 => {
                    changed.terminal.as_mut().unwrap().launch.working_directory =
                        "/other-project".into()
                }
                4 => {
                    changed.terminal.as_mut().unwrap().owned_codex_listener =
                        Some(OwnedCodexListener {
                            socket: "/other/control.sock".into(),
                            allocator: previous.proof.clone().unwrap(),
                        })
                }
                5 => {
                    changed.terminal.as_mut().unwrap().continuity =
                        live(previous.proof.as_ref().unwrap())
                }
                6 => {
                    changed.proof.as_mut().unwrap().boot_id = BootId::new("other-boot");
                    changed.terminal.as_mut().unwrap().continuity =
                        live(changed.proof.as_ref().unwrap());
                }
                _ => changed.native_continuity = NativeContinuity::ReconnectOnly,
            }
            assert!(
                !changed.retains_native_pair_from(&previous),
                "terminal mutation {mutation}, confirmed={confirmed}"
            );
        }
    }
}

#[test]
fn retained_claude_pair_requires_valid_previous_and_current_actor_continuity() {
    let (previous, successor) = pair(false);
    for mutation in 0..6 {
        let mut old = previous.clone();
        let mut new = successor.clone();
        match mutation {
            0 => old.terminal = None,
            1 => {
                old.proof.as_mut().unwrap().host_incarnation = HostIncarnation::new("");
                old.terminal.as_mut().unwrap().continuity = live(old.proof.as_ref().unwrap());
            }
            2 => old.terminal.as_mut().unwrap().continuity = live(new.proof.as_ref().unwrap()),
            3 => {
                old.native_continuity = NativeContinuity::RetainedClaudeActor { protocol: 1 };
                new.native_continuity = old.native_continuity.clone();
            }
            4 => {
                new.proof.as_mut().unwrap().host_incarnation = HostIncarnation::new("");
                new.terminal.as_mut().unwrap().continuity = live(new.proof.as_ref().unwrap());
            }
            _ => {
                old.launch.provider = Provider::Codex;
                new.launch.provider = Provider::Codex;
            }
        }
        assert!(
            !new.retains_native_pair_from(&old),
            "continuity mutation {mutation}"
        );
    }
}

/// An earlier version takes only helpers with its own number, and helpers
/// outlive the version that started them.
#[test]
fn the_helper_protocol_number_is_the_one_every_version_takes() {
    assert_eq!(NativeContinuity::RETAINED_ACTOR_PROTOCOL, 2);
}

//! Crash-at-instant startup recovery tests for resumed plain chat panes.

use super::*;
use crate::{
    chat::{
        Command, Event,
        protocol::{Adapter, ProcessSpec, Step},
    },
    host::model::Registry,
    model::{BootId, CardKind, HostIncarnation, HostSessionId, LaunchRecipe, ProjectKind},
    workspace_model::{
        ModelEdit,
        views::{Change, Pane, Scope},
    },
};
use serde_json::Value;
use std::path::{Path, PathBuf};

const CONVERSATION: &str = "12345678-1234-4234-8234-123456789abc";

struct RecoveryAdapter {
    confirm: Option<String>,
}

impl Adapter for RecoveryAdapter {
    fn initialize(&mut self) -> Result<Step, String> {
        Ok(Step::default())
    }

    fn command(&mut self, _command: Command) -> Result<Step, String> {
        Ok(Step::default())
    }

    fn receive(&mut self, _value: Value) -> Result<Step, String> {
        let Some(id) = self.confirm.clone() else {
            return Ok(Step::default());
        };
        Ok(Step {
            events: vec![Event::Ready(true), Event::Session { id, title: None }],
            ..Step::default()
        })
    }
}

fn omp_script(root: &Path) -> String {
    use std::os::unix::fs::PermissionsExt;

    let executable = root.join("omp");
    std::fs::write(
        &executable,
        r#"#!/usr/bin/python3
import json, sys, uuid
if sys.argv[1:3] == ["config", "get"]:
    sys.exit(0)
identity = sys.argv[sys.argv.index("--resume") + 1] if "--resume" in sys.argv else str(uuid.uuid4())
print(json.dumps({"type": "ready"}), flush=True)
for line in sys.stdin:
    request = json.loads(line)
    data = {"sessionId": identity, "messages": []}
    print(json.dumps({"type": "response", "id": request["id"], "command": request["type"], "success": True, "data": data}), flush=True)
"#,
    )
    .unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    executable.to_string_lossy().into_owned()
}

struct RecoveryFixture {
    directory: tempfile::TempDir,
    db_path: PathBuf,
    scope: Scope,
    card: CardId,
    predecessor: Session,
    prepared: Session,
}

impl RecoveryFixture {
    /// Seeds a plain shared chat pane holding stopped `S1` and prepares a
    /// resume `S1 -> S2` without ever publishing `ChangeView`, modeling a
    /// crash after `ChatPrepareResume` / `ChatStart` installation.
    fn new() -> Self {
        let directory = crate::fixture_tempdir().unwrap();
        let root = directory.path().to_path_buf();
        let db_path = root.join("model.sqlite3");
        let previous_proof = HostSessionProof {
            host_session_id: HostSessionId::new("previous-host"),
            boot_id: BootId::new("previous-boot"),
            host_incarnation: HostIncarnation::new("old-host"),
        };
        let before_proof = HostSessionProof {
            host_session_id: HostSessionId::new("before-restart"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("before-restart"),
        };
        let predecessor = Session {
            id: TerminalId::new(),
            proof: Some(previous_proof),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
            launch: chat::Launch {
                provider: Provider::Omp,
                session_id: Some(CONVERSATION.into()),
                recipe: LaunchRecipe {
                    program: omp_script(&root),
                    arguments: vec![],
                    working_directory: root.clone(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                draft_model: None,
            },
        };
        let scope = Scope::Worktree {
            repository: root.clone(),
            path: root.clone(),
        };
        let card = CardId::new();
        let mut registry = Registry::at(&db_path).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: root.clone(),
                name: "Recovery fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        registry
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                closed: vec![],
                panes: vec![Pane {
                    id: card,
                    title: "Plain Chat".into(),
                    user_title: None,
                    agent_title: None,
                    pending_terminal_start: false,
                    width_fraction: 1.0,
                    kind: CardKind::Chat(predecessor.clone()),
                    scope: Some(root),
                }],
            })
            .unwrap();
        let mut state = HostState::new(before_proof);
        state.install_model(registry);
        state.register_client(1);
        let before_host = Arc::new(HostLock::new(state));
        let ServerResponse::ChatResumePrepared { session: prepared } = process(
            &before_host,
            1,
            ClientRequest::ChatPrepareResume {
                source: predecessor.clone(),
            },
        )
        .unwrap() else {
            panic!("expected prepared successor");
        };
        assert_ne!(prepared.id, predecessor.id);
        Self {
            directory,
            db_path,
            scope,
            card,
            predecessor,
            prepared,
        }
    }

    fn restart(&self, label: &str) -> (SharedHost, HostSessionProof) {
        self.restart_in_boot(label, "boot")
    }

    fn restart_in_boot(&self, label: &str, boot: &str) -> (SharedHost, HostSessionProof) {
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new(label),
            boot_id: BootId::new(boot),
            host_incarnation: HostIncarnation::new(label),
        };
        let mut state = HostState::new(proof.clone());
        state.install_model(Registry::at(&self.db_path).unwrap());
        state.register_client(1);
        (Arc::new(HostLock::new(state)), proof)
    }

    fn install_recovered(
        &self,
        host: &SharedHost,
        proof: &HostSessionProof,
        shell_args: Vec<String>,
        confirm: Option<&str>,
    ) -> (Session, Handle) {
        let mut session = self.prepared.clone();
        session.proof = Some(proof.clone());
        let mut spawn_recipe = session.launch.recipe.clone();
        spawn_recipe.program = "/bin/sh".into();
        spawn_recipe.arguments = shell_args;
        let spec = ProcessSpec::from(&spawn_recipe);
        let mut initial = Step::default();
        let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
        let handle = Handle::start_owned(
            &host.services().chat_workers(),
            spec,
            Box::new(RecoveryAdapter {
                confirm: confirm.map(str::to_owned),
            }),
            initial,
            store,
            session.clone(),
            Default::default(),
            None,
            |_| {},
        )
        .unwrap();
        let stream = presentation::ChatStream::shared(
            handle.clone(),
            uuid::Uuid::new_v4(),
            &session,
            BTreeMap::new(),
            BTreeMap::new(),
        );
        host.lock().unwrap().chats.insert(
            session.id,
            Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream,
            },
        );
        (session, handle)
    }

    fn model(&self, host: &SharedHost) -> crate::workspace_model::WorkspaceModel {
        crate::host::workspace::snapshot(host, None).unwrap()
    }

    fn update_edit(&self, host: &SharedHost, before: &Session, after: &Session) -> ModelEdit {
        let model = self.model(host);
        let pane = model.views[0].panes[0].clone();
        ModelEdit::ChangeView {
            scope: self.scope.clone(),
            expected_revision: model.views[0].revision,
            operation: uuid::Uuid::new_v4(),
            change: Change::Update {
                before: Pane {
                    kind: CardKind::Chat(before.clone()),
                    ..pane.clone()
                },
                pane: Pane {
                    kind: CardKind::Chat(after.clone()),
                    ..pane
                },
            },
        }
    }

    fn remove_edit(&self, host: &SharedHost) -> ModelEdit {
        let model = self.model(host);
        let view = &model.views[0];
        ModelEdit::ChangeView {
            scope: self.scope.clone(),
            expected_revision: view.revision,
            operation: uuid::Uuid::new_v4(),
            change: Change::RemoveSource {
                registry: model.identity,
                repository: self.directory.path().to_path_buf(),
                before: view.panes[0].clone(),
                terminal: None,
                capture: None,
            },
        }
    }
}

fn attach_and_close(host: &SharedHost, session: &Session) {
    let ServerResponse::ChatAttached { .. } = process(
        host,
        1,
        ClientRequest::ChatAttach {
            session: session.clone(),
        },
    )
    .unwrap() else {
        panic!("expected attach before close");
    };
    process(
        host,
        1,
        ClientRequest::ChatClose {
            chat_id: session.id,
        },
    )
    .unwrap();
}

#[test]
fn restart_with_live_confirmed_successor_adopts_plain_chat_pane() {
    let fixture = RecoveryFixture::new();
    let (host, proof) = fixture.restart("instant-3a");
    let watcher = {
        let mut state = host.lock().unwrap();
        let queue = state.register_client(2);
        state.watch_model(2).unwrap();
        queue
    };
    let (recovered, handle) = fixture.install_recovered(
        &host,
        &proof,
        vec!["-c".into(), "printf '{\"ready\":true}\\n'; exec cat".into()],
        Some(CONVERSATION),
    );
    crate::test_timing::eventually("live successor confirms conversation", || {
        handle.confirmed_session_id().as_deref() == Some(CONVERSATION)
    });
    assert!(!handle.is_completed());
    assert_eq!(
        fixture.model(&host).views[0].panes[0].kind,
        CardKind::Chat(fixture.predecessor.clone())
    );

    adopt_resumed_panes(&host);

    let after = fixture.model(&host);
    assert_eq!(
        after.views[0].panes[0].kind,
        CardKind::Chat(recovered.clone())
    );
    assert!(after.chat_pane_keeps_draft(fixture.card, &fixture.predecessor, &recovered));
    watcher.close_after_drain();
    assert!(
        std::iter::from_fn(|| watcher.pop()).any(|delivery| matches!(
            delivery.into_message(),
            ServerMessage::WorkspaceModelEdited { effects, .. }
                if effects.views.iter().any(|view| view.scope == fixture.scope)
        )),
        "startup adoption announces the pane update to watchers"
    );

    attach_and_close(&host, &recovered);
    // Resume (S2 -> S3), New Chat, and Close all succeed on the repaired pane.
    let (rebooted_host, _) = fixture.restart_in_boot("after-reboot", "next-boot");
    let ServerResponse::ChatResumePrepared { session: next } = process(
        &rebooted_host,
        1,
        ClientRequest::ChatPrepareResume { source: recovered },
    )
    .unwrap() else {
        panic!("expected next resume");
    };
    let ServerResponse::ChatAttached { session: next, .. } = process(
        &rebooted_host,
        1,
        ClientRequest::ChatStart {
            session: next,
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap() else {
        panic!("expected next start");
    };
    assert_eq!(
        fixture.model(&rebooted_host).views[0].panes[0].kind,
        CardKind::Chat(next.clone())
    );
    process(
        &rebooted_host,
        1,
        ClientRequest::ChatClose { chat_id: next.id },
    )
    .unwrap();

    let fresh = next.fresh_start().unwrap();
    crate::host::workspace::edit(
        &rebooted_host,
        1,
        fixture.update_edit(&rebooted_host, &next, &fresh),
    )
    .unwrap();
    crate::host::workspace::edit(&rebooted_host, 1, fixture.remove_edit(&rebooted_host)).unwrap();
    assert!(fixture.model(&rebooted_host).views[0].panes.is_empty());
}

#[test]
fn restart_with_completed_confirmed_successor_adopts_plain_chat_pane() {
    let fixture = RecoveryFixture::new();
    let (host, proof) = fixture.restart("instant-3b");
    let (recovered, handle) = fixture.install_recovered(
        &host,
        &proof,
        vec!["-c".into(), "printf '{\"ready\":true}\\n'".into()],
        Some(CONVERSATION),
    );
    crate::test_timing::eventually("completed successor confirmed conversation", || {
        handle.is_completed() && handle.confirmed_session_id().as_deref() == Some(CONVERSATION)
    });
    assert_eq!(
        fixture.model(&host).views[0].panes[0].kind,
        CardKind::Chat(fixture.predecessor.clone())
    );

    adopt_resumed_panes(&host);

    let after = fixture.model(&host);
    assert_eq!(
        after.views[0].panes[0].kind,
        CardKind::Chat(recovered.clone())
    );
    assert!(after.chat_pane_keeps_draft(fixture.card, &fixture.predecessor, &recovered));

    attach_and_close(&host, &recovered);
    let fresh = recovered.fresh_start().unwrap();
    crate::host::workspace::edit(&host, 1, fixture.update_edit(&host, &recovered, &fresh)).unwrap();
    crate::host::workspace::edit(&host, 1, fixture.remove_edit(&host)).unwrap();
    assert!(fixture.model(&host).views[0].panes.is_empty());
}

#[test]
fn restart_with_completed_unconfirmed_named_successor_retires_and_unblocks_pane() {
    let fixture = RecoveryFixture::new();
    let (host, proof) = fixture.restart("instant-3c");
    let (unconfirmed, handle) =
        fixture.install_recovered(&host, &proof, vec!["-c".into(), "exit 1".into()], None);
    crate::test_timing::eventually("unconfirmed successor exits", || handle.is_completed());
    assert_eq!(handle.confirmed_session_id(), None);
    assert!(host.lock().unwrap().chats.contains_key(&unconfirmed.id));

    adopt_resumed_panes(&host);

    // Unconfirmed named successor is retired; pane stays on S1.
    assert!(!host.lock().unwrap().chats.contains_key(&unconfirmed.id));
    assert_eq!(
        fixture.model(&host).views[0].panes[0].kind,
        CardKind::Chat(fixture.predecessor.clone())
    );

    // Resume(S1) -> S3 succeeds and adopts S3 onto P.
    let ServerResponse::ChatResumePrepared { session: next } = process(
        &host,
        1,
        ClientRequest::ChatPrepareResume {
            source: fixture.predecessor.clone(),
        },
    )
    .unwrap() else {
        panic!("expected resume of S1 after retiring unconfirmed S2");
    };
    let ServerResponse::ChatAttached { session: next, .. } = process(
        &host,
        1,
        ClientRequest::ChatStart {
            session: next,
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap() else {
        panic!("expected start of S3");
    };
    assert_eq!(
        fixture.model(&host).views[0].panes[0].kind,
        CardKind::Chat(next.clone())
    );
    process(&host, 1, ClientRequest::ChatClose { chat_id: next.id }).unwrap();

    // New Chat and Close also succeed.
    let fresh = next.fresh_start().unwrap();
    crate::host::workspace::edit(&host, 1, fixture.update_edit(&host, &next, &fresh)).unwrap();
    crate::host::workspace::edit(&host, 1, fixture.remove_edit(&host)).unwrap();
    assert!(fixture.model(&host).views[0].panes.is_empty());
}

#[test]
fn restart_with_mismatched_named_successor_retires_and_keeps_predecessor() {
    let fixture = RecoveryFixture::new();
    let (host, proof) = fixture.restart("instant-3c-mismatch");
    let (mismatched, handle) = fixture.install_recovered(
        &host,
        &proof,
        vec!["-c".into(), "printf '{\"ready\":true}\\n'; exec cat".into()],
        Some("different-conversation-id"),
    );
    crate::test_timing::eventually("mismatched successor reports wrong id", || {
        handle.confirmed_session_id().as_deref() == Some("different-conversation-id")
    });

    adopt_resumed_panes(&host);

    assert!(!host.lock().unwrap().chats.contains_key(&mismatched.id));
    assert_eq!(
        fixture.model(&host).views[0].panes[0].kind,
        CardKind::Chat(fixture.predecessor.clone())
    );
    // New Chat and Close are unblocked immediately on S1.
    let fresh = fixture.predecessor.fresh_start().unwrap();
    crate::host::workspace::edit(
        &host,
        1,
        fixture.update_edit(&host, &fixture.predecessor, &fresh),
    )
    .unwrap();
    crate::host::workspace::edit(&host, 1, fixture.remove_edit(&host)).unwrap();
    assert!(fixture.model(&host).views[0].panes.is_empty());
}

#[test]
fn restart_with_initializing_named_successor_settles_on_confirmation_or_exit() {
    // Subcase 1: initializing live successor confirms asynchronously -> adopted.
    {
        let fixture = RecoveryFixture::new();
        let (host, proof) = fixture.restart("case-3-confirm");
        let gate = fixture.directory.path().join("confirm-gate");
        let (recovered, handle) = fixture.install_recovered(
            &host,
            &proof,
            vec![
                "-c".into(),
                "while [ ! -e \"$1\" ]; do sleep 0.02; done; printf '{\"ready\":true}\\n'; exec cat"
                    .into(),
                "sh".into(),
                gate.to_string_lossy().into_owned(),
            ],
            Some(CONVERSATION),
        );
        assert!(!handle.is_completed());
        assert_eq!(handle.confirmed_session_id(), None);

        adopt_resumed_panes(&host);
        // Repeated startup reconciliation while settling is deduplicated.
        adopt_resumed_panes(&host);
        assert_eq!(
            fixture.model(&host).views[0].panes[0].kind,
            CardKind::Chat(fixture.predecessor.clone())
        );

        std::fs::write(&gate, b"go").unwrap();
        crate::test_timing::eventually("settler thread adopts confirmed successor", || {
            fixture.model(&host).views[0].panes[0].kind == CardKind::Chat(recovered.clone())
        });
        attach_and_close(&host, &recovered);
    }

    // Subcase 2: initializing live successor exits without confirming -> retired.
    {
        let fixture = RecoveryFixture::new();
        let (host, proof) = fixture.restart("case-3-exit");
        let gate = fixture.directory.path().join("exit-gate");
        let (unconfirmed, handle) = fixture.install_recovered(
            &host,
            &proof,
            vec![
                "-c".into(),
                "while [ ! -e \"$1\" ]; do sleep 0.02; done; exit 1".into(),
                "sh".into(),
                gate.to_string_lossy().into_owned(),
            ],
            None,
        );
        assert!(!handle.is_completed());
        assert_eq!(handle.confirmed_session_id(), None);

        adopt_resumed_panes(&host);
        std::fs::write(&gate, b"go").unwrap();
        crate::test_timing::eventually("settler thread retires unconfirmed successor", || {
            !host.lock().unwrap().chats.contains_key(&unconfirmed.id)
        });
        assert_eq!(
            fixture.model(&host).views[0].panes[0].kind,
            CardKind::Chat(fixture.predecessor.clone())
        );
        crate::host::workspace::edit(&host, 1, fixture.remove_edit(&host)).unwrap();
        assert!(fixture.model(&host).views[0].panes.is_empty());
    }
}

/// A successor can be closed, or its start can fail, which closes it too.
#[test]
fn a_successor_whose_close_is_finishing_leaves_the_pane_to_the_person() {
    for failed_start in [false, true] {
        let fixture = RecoveryFixture::new();
        let (host, proof) = fixture.restart("closing-successor");
        let (successor, handle) =
            fixture.install_recovered(&host, &proof, vec!["-c".into(), "exec cat".into()], None);
        let closing = {
            let mut state = host.lock().unwrap();
            if failed_start {
                let context = chat::protocol::ExecutionContext::capture(
                    &successor.launch.recipe.working_directory,
                )
                .unwrap();
                let failed_close = CloseTarget::from_record(&state.chats[&successor.id]);
                state.native_actor_startups.insert(
                    successor.id,
                    retained_actor::Startup {
                        source: successor.clone(),
                        requested: successor.clone(),
                        context: Arc::new(context),
                        local: false,
                        owned_codex: None,
                        failed_close: Some(failed_close),
                    },
                );
                capacity::Reservation::closing(&host, &mut state, &successor)
            } else {
                capacity::Reservation::removing(&host, &mut state, &successor, successor.clone())
            }
            .unwrap()
        };

        // Its close can still fail, and it would go on in this pane.
        let remove = || crate::host::workspace::edit(&host, 1, fixture.remove_edit(&host));
        assert!(remove().is_err());

        handle.close_for_resume().unwrap();
        let record = remove_closed_chat(&mut host.lock().unwrap(), successor.id);
        drop(record);
        assert!(closing.holds(&host.lock().unwrap(), successor.id));
        remove().unwrap();
        assert!(fixture.model(&host).views[0].panes.is_empty());
    }
}

#[test]
fn restart_leaves_managed_agent_pane_to_follow_restart() {
    use crate::agent_execution::{
        Destination, HostedSession, Origin, Spec, Submit, Surface, Target,
    };

    let fixture = RecoveryFixture::new();
    let root = fixture.directory.path().to_path_buf();
    {
        let mut registry = Registry::at(&fixture.db_path).unwrap();
        let accepted = registry
            .submit_agent(
                &Origin::User,
                &Submit {
                    name: None,
                    destination: Destination::New(Spec {
                        provider: Provider::Omp,
                        account: None,
                        target: Target {
                            repository: root.clone(),
                            directory: root,
                            placement: None,
                        },
                        surface: Surface::Chat,
                        model: None,
                        permission_mode: None,
                        reasoning_effort: None,
                    }),
                    prompt: "Managed agent".into(),
                    idempotency_key: "managed-restart".into(),
                },
                1,
            )
            .unwrap();
        registry
            .bind_agent(
                accepted.agent.id,
                None,
                HostedSession::Chat(fixture.predecessor.clone()),
            )
            .unwrap();
    }

    let (host, proof) = fixture.restart("managed-agent");
    let (recovered, handle) = fixture.install_recovered(
        &host,
        &proof,
        vec!["-c".into(), "printf '{\"ready\":true}\\n'; exec cat".into()],
        Some(CONVERSATION),
    );
    crate::test_timing::eventually("managed successor confirms conversation", || {
        handle.confirmed_session_id().as_deref() == Some(CONVERSATION)
    });

    adopt_resumed_panes(&host);

    // Managed agent panes are ignored by plain-chat startup adoption.
    assert_eq!(
        fixture.model(&host).views[0].panes[0].kind,
        CardKind::Chat(fixture.predecessor.clone())
    );
    assert!(host.lock().unwrap().chats.contains_key(&recovered.id));
    attach_and_close(&host, &recovered);
}

#[test]
fn restart_unnamed_predecessor_resuming_discovered_named_successor() {
    use crate::chat::NativeContinuity;

    enum Outcome {
        Confirmed,
        CompletedUnconfirmed,
        Mismatched,
        BothUnnamed,
    }

    for outcome in [
        Outcome::Confirmed,
        Outcome::CompletedUnconfirmed,
        Outcome::Mismatched,
        Outcome::BothUnnamed,
    ] {
        let directory = crate::fixture_tempdir().unwrap();
        let root = directory.path().to_path_buf();
        let db_path = root.join("model.sqlite3");
        let previous_proof = HostSessionProof {
            host_session_id: HostSessionId::new("previous-host"),
            boot_id: BootId::new("previous-boot"),
            host_incarnation: HostIncarnation::new("old-host"),
        };
        let unnamed_predecessor = Session {
            id: TerminalId::new(),
            proof: Some(previous_proof),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: NativeContinuity::RetainedClaudeActor {
                protocol: NativeContinuity::RETAINED_ACTOR_PROTOCOL,
            },
            launch: chat::Launch {
                provider: Provider::Claude,
                session_id: None,
                recipe: LaunchRecipe {
                    program: "claude".into(),
                    arguments: vec![],
                    working_directory: root.clone(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                draft_model: None,
            },
        };
        assert!(unnamed_predecessor.has_unnamed_retained_actor());

        let scope = Scope::Worktree {
            repository: root.clone(),
            path: root.clone(),
        };
        let card = CardId::new();
        let successor_id = TerminalId::new();
        {
            let mut registry = Registry::at(&db_path).unwrap();
            registry
                .apply(&ModelEdit::OpenProject {
                    repository: root.clone(),
                    name: "Unnamed resume fixture".into(),
                    kind: ProjectKind::Folder,
                })
                .unwrap();
            registry
                .apply(&ModelEdit::SeedView {
                    scope,
                    closed: vec![],
                    panes: vec![Pane {
                        id: card,
                        title: "Unnamed Claude".into(),
                        user_title: None,
                        agent_title: None,
                        pending_terminal_start: false,
                        width_fraction: 1.0,
                        kind: CardKind::Chat(unnamed_predecessor.clone()),
                        scope: Some(root),
                    }],
                })
                .unwrap();
            registry
                .prepare_chat_successor(successor_id, &unnamed_predecessor, None, |_| false)
                .unwrap();
        }

        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("restarted-unnamed"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("restarted-unnamed"),
        };
        let mut state = HostState::new(proof.clone());
        state.install_model(Registry::at(&db_path).unwrap());
        state.register_client(1);
        let host = Arc::new(HostLock::new(state));

        let launched_id = match outcome {
            Outcome::BothUnnamed => None,
            Outcome::Confirmed | Outcome::CompletedUnconfirmed | Outcome::Mismatched => {
                Some(CONVERSATION.to_owned())
            }
        };
        let recovered = Session {
            id: successor_id,
            proof: Some(proof),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: NativeContinuity::ReconnectOnly,
            launch: chat::Launch {
                session_id: launched_id,
                ..unnamed_predecessor.launch.clone()
            },
        };
        let (shell_args, confirm) = match outcome {
            Outcome::Confirmed => (
                vec!["-c".into(), "printf '{\"ready\":true}\\n'; exec cat".into()],
                Some(CONVERSATION),
            ),
            Outcome::CompletedUnconfirmed => (vec!["-c".into(), "exit 1".into()], None),
            Outcome::Mismatched => (
                vec!["-c".into(), "printf '{\"ready\":true}\\n'; exec cat".into()],
                Some("different-conversation-id"),
            ),
            Outcome::BothUnnamed => (vec!["-c".into(), "exec cat".into()], None),
        };
        let mut spawn_recipe = recovered.launch.recipe.clone();
        spawn_recipe.program = "/bin/sh".into();
        spawn_recipe.arguments = shell_args;
        let spec = ProcessSpec::from(&spawn_recipe);
        let mut initial = Step::default();
        let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
        let handle = Handle::start_owned(
            &host.services().chat_workers(),
            spec,
            Box::new(RecoveryAdapter {
                confirm: confirm.map(str::to_owned),
            }),
            initial,
            store,
            recovered.clone(),
            Default::default(),
            None,
            |_| {},
        )
        .unwrap();
        let stream = presentation::ChatStream::shared(
            handle.clone(),
            uuid::Uuid::new_v4(),
            &recovered,
            BTreeMap::new(),
            BTreeMap::new(),
        );
        host.lock().unwrap().chats.insert(
            recovered.id,
            Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream,
            },
        );

        match outcome {
            Outcome::Confirmed => {
                crate::test_timing::eventually("named successor confirms discovered id", || {
                    handle.confirmed_session_id().as_deref() == Some(CONVERSATION)
                });
            }
            Outcome::CompletedUnconfirmed => {
                crate::test_timing::eventually("unconfirmed named successor exits", || {
                    handle.is_completed()
                });
                assert_eq!(handle.confirmed_session_id(), None);
            }
            Outcome::Mismatched => {
                crate::test_timing::eventually(
                    "mismatched named successor reports wrong id",
                    || {
                        handle.confirmed_session_id().as_deref()
                            == Some("different-conversation-id")
                    },
                );
            }
            Outcome::BothUnnamed => {
                assert!(!handle.is_completed());
                assert_eq!(handle.confirmed_session_id(), None);
            }
        }

        adopt_resumed_panes(&host);

        let model = crate::host::workspace::snapshot(&host, None).unwrap();
        match outcome {
            Outcome::Confirmed => {
                assert_eq!(recovered.launch.session_id.as_deref(), Some(CONVERSATION));
                assert_eq!(
                    model.views[0].panes[0].kind,
                    CardKind::Chat(recovered.clone())
                );
                assert!(model.chat_pane_keeps_draft(card, &unnamed_predecessor, &recovered));
                attach_and_close(&host, &recovered);
            }
            Outcome::CompletedUnconfirmed | Outcome::Mismatched => {
                assert!(
                    !host.lock().unwrap().chats.contains_key(&recovered.id),
                    "unconfirmed/mismatched discovered-id successor must be retired"
                );
                assert_eq!(
                    model.views[0].panes[0].kind,
                    CardKind::Chat(unnamed_predecessor)
                );
            }
            Outcome::BothUnnamed => {
                assert_eq!(recovered.launch.session_id, None);
                assert_eq!(
                    model.views[0].panes[0].kind,
                    CardKind::Chat(recovered.clone())
                );
                assert!(model.chat_pane_keeps_draft(card, &unnamed_predecessor, &recovered));
                attach_and_close(&host, &recovered);
            }
        }
    }
}

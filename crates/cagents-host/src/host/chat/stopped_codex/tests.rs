use crate::{
    agent::Provider,
    agent_execution::{Authority, Destination, HostedSession, State},
    chat::{self, Command, PromptMode, Session, runtime::Handle},
    host::{
        SharedHost,
        agent_execution::{
            self,
            tests::{eventually, fixture, isolated, settled},
        },
    },
    terminal_ipc::{ChatExecutionEnvironment, ClientRequest, ProtocolError, ServerResponse},
};
use std::{
    collections::BTreeMap,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

const THREAD: &str = "72200000-2222-4222-8222-222222222222";
const CLIENT: u64 = 17;

/// A chat whose own Codex has finished a turn and rests.
struct Chat {
    _notifications: crate::host::notifications::Broker,
    _lease: crate::daemon::HostLease,
    host: SharedHost,
    root: PathBuf,
    /// What its window holds of it while Codex runs.
    source: Session,
    handle: Handle,
}

impl Chat {
    fn start() -> Self {
        let (host, mut request, path) = fixture();
        let proof = host.lock().unwrap().proof().clone();
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
        let notifications = crate::host::notifications::Broker::start(
            &host,
            crate::notifications::Application::Cagents,
        )
        .unwrap();
        host.services()
            .set_notifications(Some(notifications.handle()));

        let root = path.parent().unwrap().to_owned();
        std::fs::write(root.join(".cagents-fixture-root"), "").unwrap();
        std::fs::create_dir(root.join("home/alternate-codex")).unwrap();
        let program = root.join("bin/codex");
        let peer =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/codex-tool-rows.py");
        std::fs::write(
            &program,
            format!(
                r#"#!/bin/sh
set -eu
export CODEX_HOME=${{CODEX_HOME:-"$HOME/.codex"}}
export CAGENTS_TOOL_ROWS_FIXTURE_ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd -P)
exec /usr/bin/python3 -I "{}" "$@" 2>>"$CAGENTS_TOOL_ROWS_FIXTURE_ROOT/codex.stderr"
"#,
                peer.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let home = root.join("home/.codex");
        for (name, content) in [
            (
                "fixture-turn.json",
                serde_json::json!({"threadId":THREAD,"name":"Codex","items":[],"answer":"Done."})
                    .to_string(),
            ),
            // Also has the server write its process ID.
            ("fixture-idle-goal.json", "null".into()),
            ("fixture-queue.json", "[]".into()),
            ("fixture-rollouts", String::new()),
            ("fixture-resume-audit", String::new()),
        ] {
            std::fs::write(home.join(name), content).unwrap();
        }

        let Destination::New(spec) = &mut request.destination else {
            unreachable!();
        };
        spec.provider = Provider::Codex;
        let accepted = agent_execution::submit(&host, &Authority::default(), request).unwrap();
        let run = settled(&host, accepted.run.id);
        assert_eq!(
            run.state,
            State::Succeeded,
            "{run:?}\n{}",
            std::fs::read_to_string(root.join("codex.stderr")).unwrap_or_default()
        );
        let agent = agent_execution::registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agent(accepted.agent.id)
            .unwrap();
        let Some(HostedSession::Chat(bound)) = agent.session else {
            panic!("Codex did not start a native chat");
        };
        let handle = host.lock().unwrap().chats[&bound.id].handle();
        eventually(
            || {
                handle
                    .snapshot(None)
                    .is_some_and(|shown| shown.ready && !shown.busy)
                    && handle.native_continuity().retains_provider()
            },
            "Codex never came to rest",
        );
        let source = host.lock().unwrap().chats[&bound.id].current_session();
        assert_eq!(source.launch.session_id.as_deref(), Some(THREAD));
        Self {
            _notifications: notifications,
            _lease: lease,
            host,
            root,
            source,
            handle,
        }
    }

    fn home(&self) -> PathBuf {
        self.root.join("home/.codex")
    }

    /// Kills Codex and waits until its end is confirmed, as the daemon's
    /// lifecycle maintenance does.
    fn kill(&self) {
        let pid = std::fs::read_to_string(self.home().join("fixture-idle-server-pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: The fixture's own server, which its daemon has yet to reap.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
        eventually(
            || {
                self.handle.settle_lost_native_owner();
                self.handle.is_completed() && !self.handle.native_continuity().retains_provider()
            },
            "the killed Codex was never found to have ended",
        );
    }

    /// The press, from a window whose own environment names another account.
    fn press(&self) -> Result<(Session, chat::Snapshot), ProtocolError> {
        let alternate = self.root.join("home/alternate-codex");
        let response = crate::host::chat::process(
            &self.host,
            CLIENT,
            ClientRequest::ChatResumeDirect {
                source: self.source.clone(),
                execution_environment: ChatExecutionEnvironment(BTreeMap::from([(
                    "CODEX_HOME".into(),
                    alternate.to_str().unwrap().into(),
                )])),
            },
        )?;
        let ServerResponse::ChatAttached { session, snapshot } = response else {
            panic!("the press did not attach the chat");
        };
        Ok((session, snapshot))
    }

    fn resident(&self) -> Handle {
        self.host.lock().unwrap().chats[&self.source.id].handle()
    }

    /// The threads any server was asked to resume, one a line.
    fn resumed(&self) -> String {
        std::fs::read_to_string(self.home().join("fixture-resume-audit")).unwrap()
    }
}

fn own_process(test: &str) -> bool {
    isolated(&format!("host::chat::stopped_codex::tests::{test}")).is_none()
}

#[test]
fn a_killed_codex_starts_again_once_with_what_its_chat_had() {
    if !own_process("a_killed_codex_starts_again_once_with_what_its_chat_had") {
        return;
    }
    let chat = Chat::start();
    // Changed since the chat began, so a new server doesn't open with it.
    chat.handle
        .command(Command::SetPermissionMode {
            mode: "workspaceWrite".into(),
        })
        .unwrap();
    chat.handle
        .command(Command::Prompt {
            text: "Then run the tests".into(),
            attachments: Vec::new(),
            mode: PromptMode::Queue,
        })
        .unwrap();
    let kept = || chat.handle.snapshot(None).unwrap();
    eventually(
        || {
            let kept = kept();
            kept.permission_mode.as_deref() == Some("workspaceWrite")
                && kept.queued_messages.len() == 1
        },
        "Codex did not take the new permissions and the waiting message",
    );
    chat.kill();
    let kept = kept();
    assert!(kept.exited);
    assert_eq!(kept.queued_messages.len(), 1);
    // The new server is ready well before it says what waits in its queue.
    std::fs::write(chat.home().join("fixture-queue-delay"), "1").unwrap();

    let (session, shown) = chat.press().unwrap();
    assert_eq!(session.id, chat.source.id);
    assert_eq!(session.launch, chat.source.launch);
    assert!(shown.ready && !shown.exited, "{:?}", shown.error);
    assert_eq!(shown.session_id.as_deref(), Some(THREAD));
    assert_eq!(shown.permission_mode, kept.permission_mode);
    assert_eq!(shown.selected_model, kept.selected_model);
    assert_eq!(
        shown.queued_messages, kept.queued_messages,
        "a window told of an empty queue would send its message a second time"
    );
    let successor = chat.resident();
    assert!(!successor.same_actor(&chat.handle));
    assert_eq!(
        successor.launch_account_scope().unwrap().canonical_home,
        chat.home().canonicalize().unwrap(),
        "the chat keeps its account, whatever the window's is"
    );

    // Pressed again, also from a window that never heard back.
    let (again, _) = chat.press().unwrap();
    assert_eq!(again.id, session.id);
    assert!(chat.resident().same_actor(&successor));
    assert_eq!(chat.resumed(), format!("{THREAD}\n"));
    crate::host::finish_chat_shutdown(&chat.host).unwrap();
}

#[test]
fn a_codex_that_fails_to_start_again_can_be_tried_again() {
    if !own_process("a_codex_that_fails_to_start_again_can_be_tried_again") {
        return;
    }
    let chat = Chat::start();
    chat.kill();
    let refusal = chat.home().join("fixture-refuse-thread-resume");
    std::fs::write(&refusal, "").unwrap();
    let failure = chat.press().unwrap_err();
    assert!(failure.retryable, "{failure:?}");
    assert!(
        chat.resident().same_actor(&chat.handle),
        "the stopped chat stays as it was"
    );
    assert_eq!(chat.resumed(), "");

    std::fs::remove_file(refusal).unwrap();
    let (session, shown) = chat.press().unwrap();
    assert_eq!(session.id, chat.source.id);
    assert!(shown.ready && !shown.exited, "{:?}", shown.error);
    assert_eq!(chat.resumed(), format!("{THREAD}\n"));
    crate::host::finish_chat_shutdown(&chat.host).unwrap();
}

/// A conversation the daemon closed may have gone on elsewhere, as after an
/// account switch, where a second writer would join it.
#[test]
fn a_codex_the_daemon_closed_is_not_started_again() {
    if !own_process("a_codex_the_daemon_closed_is_not_started_again") {
        return;
    }
    let chat = Chat::start();
    let candidate = || super::candidate(&chat.host.lock().unwrap(), &chat.source).is_some();
    assert!(!candidate(), "it still runs");
    chat.handle.close().unwrap();
    assert!(chat.handle.is_completed());
    assert!(!candidate());
    assert!(chat.press().is_err());
    assert_eq!(chat.resumed(), "");
    crate::host::finish_chat_shutdown(&chat.host).unwrap();
}

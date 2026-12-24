use super::*;
use crate::{
    host::{
        agent_execution::tests::{fixture, isolated},
        client,
    },
    model::{LaunchRecipe, TerminalContinuity, TerminalSession},
};
use std::{
    io::Write as _,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

const CLIENT: ClientId = 1;
const STARTED: &str = r#"{"type":"event_msg","payload":{"type":"task_started"}}"#;
const COMPLETE: &str = r#"{"type":"event_msg","payload":{"type":"task_complete"}}"#;

/// A Codex home whose stand-in CLI holds open, as Codex does, the rollouts of
/// the conversations it is given.
struct Home(PathBuf);

impl Home {
    fn new(root: &Path) -> Self {
        let codex = root.join("bin/codex");
        std::fs::write(
            &codex,
            "#!/bin/bash
fd=20
while read -r rollout; do
    eval \"exec $fd>>\\\"\\$rollout\\\"\"
    fd=$((fd + 1))
done < \"$HOME/holds\"
exec -a \"$0\" /bin/cat
",
        )
        .unwrap();
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir_all(root.join("home/.codex/sessions/2026/12/24")).unwrap();
        Self(root.to_owned())
    }

    fn rollout(&self, thread: &str) -> PathBuf {
        self.0.join(format!(
            "home/.codex/sessions/2026/12/24/rollout-2026-12-24T09-00-00-{thread}.jsonl"
        ))
    }

    fn record(&self, thread: &str, line: &str) {
        let mut rollout = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.rollout(thread))
            .unwrap();
        writeln!(rollout, "{line}").unwrap();
    }

    /// Runs Codex by hand in a new terminal, with `threads` open.
    fn run(&self, host: &SharedHost, threads: &[&str]) -> (TerminalId, TerminalHandle) {
        let holds: String = threads
            .iter()
            .map(|thread| format!("{}\n", self.rollout(thread).display()))
            .collect();
        std::fs::write(self.0.join("home/holds"), holds).unwrap();
        let launch = LaunchRecipe {
            program: self.0.join("bin/codex").to_str().unwrap().into(),
            arguments: Vec::new(),
            working_directory: self.0.join("project"),
            environment: BTreeMap::from([(
                "HOME".into(),
                self.0.join("home").to_str().unwrap().into(),
            )]),
            unset_environment: Default::default(),
        };
        let id = TerminalId::new();
        client::process_request(
            host,
            CLIENT,
            ClientRequest::Spawn {
                session: TerminalSession {
                    owned_codex_listener: None,
                    recovery_origin: None,
                    predecessor: None,
                    id,
                    launch: launch.clone(),
                    transcript_path: None,
                    resume_hint: None,
                    continuity: TerminalContinuity::RelaunchAvailable {
                        recipe: launch,
                        last_exit: None,
                    },
                },
                options: Default::default(),
            },
        )
        .unwrap();
        let handle = host.lock().unwrap().terminals[&id].handle.clone();
        let deadline = Instant::now() + Duration::from_secs(10);
        while handle.observe_agent_process().is_none() {
            assert!(Instant::now() < deadline, "Codex never took the foreground");
            thread::sleep(Duration::from_millis(10));
        }
        (id, handle)
    }
}

/// #7770: chat takes over what a Codex run by hand holds once it rests, and
/// nothing is stopped while it works or where its conversation is unclear.
#[test]
fn a_codex_run_by_hand_ends_for_chat_only_at_rest_on_one_conversation() {
    const NAME: &str = "host::chat::end_codex::tests::a_codex_run_by_hand_ends_for_chat_only_at_rest_on_one_conversation";
    if isolated(NAME).is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let home = Home::new(path.parent().unwrap());
    host.lock().unwrap().register_client(CLIENT);
    let [thread, other] = [(); 2].map(|()| uuid::Uuid::new_v4().to_string());
    home.record(&other, COMPLETE);

    let refused = |id, handle: &TerminalHandle, says: &str| {
        let refusal = end_codex(&host, id).unwrap_err();
        assert!(refusal.message.contains(says), "{}", refusal.message);
        assert!(refusal.retryable);
        assert!(!handle.is_completed(), "a refusal leaves Codex running");
        assert!(handle.observe_agent_process().is_some());
    };
    let (id, handle) = home.run(&host, &[]);
    refused(id, &handle, "Send it a message");
    let (id, handle) = home.run(&host, &[&thread, &other]);
    refused(id, &handle, "more than one conversation");

    home.record(&thread, STARTED);
    let (id, handle) = home.run(&host, &[&thread]);
    refused(id, &handle, "Codex is working");
    home.record(&thread, COMPLETE);
    let hint = end_codex(&host, id).unwrap();
    assert!(handle.is_completed());
    let recipe = crate::model::agent_recovery::recipe_from_hint(&hint).unwrap();
    assert_eq!(recipe.arguments, ["resume", &thread]);
    assert_eq!(
        host.lock().unwrap().terminals[&id].session.resume_hint,
        Some(hint),
        "the ended terminal still names its conversation"
    );
    assert!(end_codex(&host, id).is_err(), "it ends once");

    crate::host::finish_chat_shutdown(&host).unwrap();
}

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
/// the conversations it is given. Its executable isn't named for Codex, as an
/// updated or packaged one's may not be.
struct Home(PathBuf);

impl Home {
    fn new(root: &Path) -> Self {
        let codex = root.join("bin/codex");
        std::fs::write(
            &codex,
            "#!/bin/bash
source \"$HOME/exports\"
fd=20
while read -r rollout; do
    eval \"exec $fd>>\\\"\\$rollout\\\"\"
    fd=$((fd + 1))
done < \"$HOME/holds\"
exec -a \"$0\" /bin/cat \"$@\"
",
        )
        .unwrap();
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir_all(root.join("home/.codex/sessions/2026/12/24")).unwrap();
        let home = Self(root.to_owned());
        home.export("");
        home
    }

    /// What a shell sets before it runs Codex.
    fn export(&self, commands: &str) {
        std::fs::write(self.0.join("home/exports"), commands).unwrap();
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
        self.run_with(host, threads, &[], &[])
    }

    /// [`Self::run`] with `arguments`, and `environment` set by the
    /// terminal's launch.
    fn run_with(
        &self,
        host: &SharedHost,
        threads: &[&str],
        arguments: &[&str],
        environment: &[(&str, &str)],
    ) -> (TerminalId, TerminalHandle) {
        let holds: String = threads
            .iter()
            .map(|thread| format!("{}\n", self.rollout(thread).display()))
            .collect();
        std::fs::write(self.0.join("home/holds"), holds).unwrap();
        let launch = LaunchRecipe {
            program: self.0.join("bin/codex").to_str().unwrap().into(),
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
            working_directory: self.0.join("project"),
            environment: [("HOME", self.0.join("home").to_str().unwrap())]
                .iter()
                .chain(environment)
                .map(|&(name, value)| (name.into(), value.into()))
                .collect(),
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
        // It holds its conversations once it is no longer the shell's script.
        while handle.observe_agent_process().is_none_or(|process| {
            std::fs::read_link(format!("/proc/{}/exe", process.pid))
                .is_ok_and(|executable| executable.ends_with("bash"))
        }) {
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
        let refusal = end_codex(&host, id, false).unwrap_err();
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
    let hint = end_codex(&host, id, false).unwrap();
    assert!(handle.is_completed());
    let recipe = crate::model::agent_recovery::recipe_from_hint(&hint).unwrap();
    assert_eq!(recipe.arguments, ["resume", &thread]);
    assert_eq!(
        host.lock().unwrap().terminals[&id].session.resume_hint,
        Some(hint),
        "the ended terminal still names its conversation"
    );
    assert!(end_codex(&host, id, false).is_err(), "it ends once");

    // The person can agree to end its turn, which makes nothing else fine.
    home.record(&thread, STARTED);
    let (id, handle) = home.run(&host, &[&thread, &other]);
    let refusal = end_codex(&host, id, true).unwrap_err();
    assert!(refusal.message.contains("more than one conversation"));
    assert!(!handle.is_completed());
    let (id, handle) = home.run(&host, &[&thread]);
    refused(id, &handle, "Codex is working");
    let hint = end_codex(&host, id, true).unwrap();
    assert!(handle.is_completed());
    let recipe = crate::model::agent_recovery::recipe_from_hint(&hint).unwrap();
    assert_eq!(recipe.arguments, ["resume", &thread]);

    crate::host::finish_chat_shutdown(&host).unwrap();
}

/// What the person gave Codex to run with is theirs to change: a chat that
/// would run its conversation with other permissions or another account
/// leaves it where it is.
#[test]
fn a_codex_whose_chat_would_run_otherwise_stays_a_terminal() {
    const NAME: &str =
        "host::chat::end_codex::tests::a_codex_whose_chat_would_run_otherwise_stays_a_terminal";
    if isolated(NAME).is_some() {
        return;
    }
    // SAFETY: this isolated child has started no thread that reads it.
    unsafe { std::env::set_var("CODEX_API_KEY", "from-login") };
    let (host, _, path) = fixture();
    let home = Home::new(path.parent().unwrap());
    host.lock().unwrap().register_client(CLIENT);
    let thread = uuid::Uuid::new_v4().to_string();
    home.record(&thread, COMPLETE);
    for (arguments, environment, named) in [
        // A value the stand-in reads its terminal from.
        (&["-s", "/dev/stdin"][..], &[][..], "-s"),
        (&[][..], &[("OPENAI_API_KEY", "key")][..], "OPENAI_API_KEY"),
        (
            &[][..],
            &[("HTTPS_PROXY", "http://user:password@proxy.test:8080")][..],
            "HTTPS_PROXY",
        ),
    ] {
        let (id, handle) = home.run_with(&host, &[&thread], arguments, environment);
        let refusal = end_codex(&host, id, false).unwrap_err();
        assert!(refusal.message.contains(named), "{}", refusal.message);
        assert!(!refusal.message.contains("password"));
        assert!(!refusal.retryable);
        assert!(!handle.is_completed(), "a refusal leaves Codex running");
    }

    // A key of the shell's own, which nothing but Codex has.
    home.export("export CODEX_API_KEY=from-shell");
    let (id, handle) = home.run(&host, &[&thread]);
    let refusal = end_codex(&host, id, false).unwrap_err();
    assert_eq!(refusal.message, SHELL);
    assert!(!handle.is_completed(), "a refusal leaves Codex running");
    // The one from login is the daemon's too, and so its chat's.
    home.export("");

    // One chat too many is refused while there is still a terminal to keep.
    let (id, handle) = home.run(&host, &[&thread]);
    let environment = std::fs::read(format!(
        "/proc/{}/environ",
        handle.observe_agent_process().unwrap().pid
    ))
    .unwrap();
    assert!(
        environment
            .split(|byte| *byte == 0)
            .any(|entry| entry == b"CODEX_API_KEY=from-login")
    );
    let capacity = std::mem::replace(&mut host.lock().unwrap().native_chat_capacity, 0);
    let refusal = end_codex(&host, id, false).unwrap_err();
    assert_eq!(refusal.code, ProtocolErrorCode::ChatCapacity);
    assert!(!handle.is_completed());
    host.lock().unwrap().native_chat_capacity = capacity;
    end_codex(&host, id, false).unwrap();
    assert!(handle.is_completed());

    crate::host::finish_chat_shutdown(&host).unwrap();
}

#[test]
fn an_option_is_read_in_either_spelling() {
    let own = |arguments: &[&str]| {
        let arguments: Vec<String> = arguments.iter().map(|&argument| argument.into()).collect();
        own_permission(&arguments).map(str::to_owned)
    };
    assert_eq!(own(&["--sandbox=read-only"]).as_deref(), Some("--sandbox"));
    assert_eq!(
        own(&["--model", "gpt-5", "-a", "never"]).as_deref(),
        Some("-a")
    );
    assert_eq!(own(&["--dangerously-bypass-approvals-and-sandbox"]), None);
    assert_eq!(own(&["resume", "--search"]), None);
}

/// Neither the chat nor a terminal it returns to later runs without
/// approvals because this Codex did.
#[test]
fn a_codex_that_never_asked_is_resumed_as_one_that_does() {
    let thread = uuid::Uuid::new_v4().to_string();
    for unasked in ["--yolo", "--dangerously-bypass-approvals-and-sandbox"] {
        let recipe = LaunchRecipe {
            program: "codex".into(),
            arguments: vec![unasked.into(), "--search".into()],
            working_directory: "/project".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let resumed = bind_session(&asking(&recipe), &thread).unwrap();
        assert!(resumed.arguments.contains(&thread));
        assert!(!resumed.arguments.iter().any(|argument| argument == unasked));
    }
}

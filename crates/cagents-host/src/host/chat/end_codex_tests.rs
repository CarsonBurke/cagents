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
exec -a \"$0\" \"${runs:-/bin/cat}\" \"$@\"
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
/// would run its conversation with another setup or account leaves it where
/// it is.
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
    // Each takes the option as Codex does, and goes on reading its terminal.
    for (runs, option, value) in [
        ("/usr/bin/tee", "-p", "/dev/null"),
        ("/bin/cat", "-s", "/dev/stdin"),
    ] {
        home.export(&format!("runs={runs}"));
        let (id, handle) = home.run_with(&host, &[&thread], &[option, value], &[]);
        let refusal = end_codex(&host, id, false).unwrap_err();
        assert!(refusal.message.contains(option), "{}", refusal.message);
        assert!(!refusal.retryable);
        assert!(!handle.is_completed(), "a refusal leaves Codex running");
    }
    home.export("");

    for (environment, named) in [
        (&[("OPENAI_API_KEY", "key")][..], "OPENAI_API_KEY"),
        (
            &[("HTTPS_PROXY", "http://user:password@proxy.test:8080")][..],
            "HTTPS_PROXY",
        ),
    ] {
        let (id, handle) = home.run_with(&host, &[&thread], &[], environment);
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

/// Approvals chosen at Codex's start, or in it, are saved with its
/// conversation, which goes on with them when nothing names others.
#[test]
fn a_codex_with_its_own_permissions_ends_for_chat_and_names_none() {
    const NAME: &str = "host::chat::end_codex::tests::a_codex_with_its_own_permissions_ends_for_chat_and_names_none";
    if isolated(NAME).is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let home = Home::new(path.parent().unwrap());
    host.lock().unwrap().register_client(CLIENT);
    let thread = uuid::Uuid::new_v4().to_string();
    home.record(&thread, COMPLETE);
    // Takes the option as Codex does, and goes on reading its terminal.
    home.export("runs=/usr/bin/tee");
    let (id, handle) = home.run_with(&host, &[&thread], &["-a", "/dev/null"], &[]);
    let hint = end_codex(&host, id, false).unwrap();
    assert!(handle.is_completed());
    let recipe = crate::model::agent_recovery::recipe_from_hint(&hint).unwrap();
    assert_eq!(recipe.arguments, ["resume", &thread]);

    crate::host::finish_chat_shutdown(&host).unwrap();
}

/// A profile chosen in Codex shows in no option, and a chat in full access
/// would go on without it.
#[test]
fn a_codex_in_full_access_under_a_profile_stays_a_terminal() {
    const NAME: &str =
        "host::chat::end_codex::tests::a_codex_in_full_access_under_a_profile_stays_a_terminal";
    if isolated(NAME).is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let home = Home::new(path.parent().unwrap());
    host.lock().unwrap().register_client(CLIENT);
    let thread = uuid::Uuid::new_v4().to_string();
    let settings = |at: &str, profile: serde_json::Value, named: serde_json::Value| {
        // Codex names the kind of a record before the rest.
        format!(
            r#"{{"timestamp":"{at}","type":"event_msg","payload":{{"type":"thread_settings_applied","thread_id":"{thread}","thread_settings":{{"approval_policy":"never","permission_profile":{profile},"active_permission_profile":{named},"cwd":"/work"}}}}}}"#
        )
    };
    let denying = serde_json::json!({
        "type": "managed",
        "file_system": {"type": "restricted", "entries": [
            {"path": {"type": "path", "path": "/work/secret"}, "access": "deny"},
            {"path": {"type": "special", "value": {"kind": "root"}}, "access": "write"},
        ]},
        "network": "enabled",
    });
    let work = serde_json::json!({"id": "work"});
    home.record(
        &thread,
        &settings("2026-12-24T09:00:00.000Z", denying, work),
    );
    home.record(&thread, COMPLETE);
    let (id, handle) = home.run(&host, &[&thread]);
    let refusal = end_codex(&host, id, false).unwrap_err();
    assert_eq!(refusal.message, PROFILE);
    assert!(!handle.is_completed(), "a refusal leaves Codex running");

    // Full access chosen since has no profile to keep.
    let disabled = serde_json::json!({"type": "disabled"});
    home.record(
        &thread,
        &settings(
            "2026-12-24T10:00:00.000Z",
            disabled,
            serde_json::Value::Null,
        ),
    );
    end_codex(&host, id, false).unwrap();
    assert!(handle.is_completed());

    crate::host::finish_chat_shutdown(&host).unwrap();
}

#[test]
fn only_options_a_conversation_does_not_save_keep_it_a_terminal() {
    let own = |arguments: &[&str]| {
        let arguments: Vec<String> = arguments.iter().map(|&argument| argument.into()).collect();
        own_setup(&arguments)
    };
    for saved in [
        &["--sandbox=read-only"][..],
        &["--model", "gpt-5", "-a", "never"],
        &["--yolo"],
        &["--dangerously-bypass-approvals-and-sandbox"],
        &["-s", "danger-full-access"],
        &["-c", "approval_policy=never"],
        &["-c", "sandbox_mode=\"read-only\""],
        &["--config", "model_reasoning_effort=high"],
        &["resume", "--search"],
    ] {
        assert_eq!(own(saved), None, "{saved:?}");
    }
    for (named, option) in [
        (&["--profile=work"][..], "--profile"),
        (&["--yolo", "-p", "work"], "-p"),
        // Not brought back, and the account's own sandbox may allow more.
        (&["--sandbox=workspace-write"], "--sandbox"),
        (&["-a", "never", "-s", "workspace-write"], "-s"),
        (&["-c", "sandbox_mode=workspace-write"], "-c"),
        (
            &["-c", "sandbox_workspace_write.network_access=false"],
            "-c",
        ),
        // Its chat has the profile the account selects.
        (&["-c", "default_permissions=work"], "-c"),
        // Only the name of a profile is saved, not what it is.
        (&["-c", "permissions.work.network.enabled=false"], "-c"),
        (
            &["--config=permissions.work.network.enabled=false"],
            "--config",
        ),
        (&["-c", "model_provider=other"], "-c"),
        (&["--config=model_provider=other"], "--config"),
    ] {
        assert_eq!(own(named).as_deref(), Some(option), "{named:?}");
    }
}

/// #9751: a hand-started Codex ended for chat records its verified terminal
/// environment on the host so a window started with a different `OPENAI_API_KEY`
/// cannot override the terminal's account key.
#[test]
fn a_codex_ended_for_chat_records_its_terminal_environment_over_the_windows_key() {
    const NAME: &str = "host::chat::end_codex::tests::a_codex_ended_for_chat_records_its_terminal_environment_over_the_windows_key";
    if isolated(NAME).is_some() {
        return;
    }
    // SAFETY: this isolated child has started no thread that reads it.
    unsafe { std::env::set_var("OPENAI_API_KEY", "from-daemon") };
    let (host, _, path) = fixture();
    let home = Home::new(path.parent().unwrap());
    host.lock().unwrap().register_client(CLIENT);
    let thread = uuid::Uuid::new_v4().to_string();
    home.record(&thread, COMPLETE);

    // A shell-only key that differs from the daemon's is still refused before
    // Codex is stopped and records no takeover environment.
    home.export("export OPENAI_API_KEY=from-shell");
    let (refused_id, refused_handle) = home.run(&host, &[&thread]);
    let refusal = end_codex(&host, refused_id, false).unwrap_err();
    assert_eq!(refusal.message, SHELL);
    assert!(!refused_handle.is_completed());
    let refused_recipe = LaunchRecipe {
        program: "codex".into(),
        arguments: vec!["resume".into(), thread.clone()],
        working_directory: path.parent().unwrap().join("project"),
        environment: BTreeMap::from([(
            "HOME".into(),
            path.parent()
                .unwrap()
                .join("home")
                .to_string_lossy()
                .into_owned(),
        )]),
        unset_environment: Default::default(),
    };
    let recorded = || {
        rusqlite::Connection::open(&path)
            .unwrap()
            .query_row("SELECT count(*) FROM terminal_conversations", [], |row| {
                row.get::<_, usize>(0)
            })
            .unwrap()
    };
    assert_eq!(
        recorded(),
        0,
        "a refused switch cannot leave an origin marker"
    );
    // The terminal still runs it, so it may be known to have the daemon's
    // settings, but the shell's must not have been taken down.
    let origin = host.lock().unwrap().terminal_conversation_origin(
        Provider::Codex,
        &thread,
        &refused_recipe,
    );
    assert!(
        !matches!(
            origin,
            Some(crate::host::state::TerminalConversationOrigin::Exact(_))
        ),
        "a refused end_codex must record no environment of the terminal's"
    );
    home.export("");

    // A Codex sharing the daemon's key ends cleanly and records that exact
    // verified environment for the chat that takes over its conversation.
    let (id, handle) = home.run(&host, &[&thread]);
    let hint = end_codex(&host, id, false).unwrap();
    assert!(handle.is_completed());
    assert_eq!(
        recorded(),
        1,
        "the origin must outlive the verified process"
    );
    let recipe = crate::model::agent_recovery::recipe_from_hint(&hint).unwrap();
    let origin = host
        .lock()
        .unwrap()
        .terminal_conversation_origin(Provider::Codex, &thread, &recipe)
        .expect("end_codex records the terminal's verified environment");
    assert!(
        !format!("{origin:?}").contains("from-daemon"),
        "recorded terminal environment must stay redacted in debug output"
    );
    let crate::host::state::TerminalConversationOrigin::Exact(environment) = origin else {
        panic!("end_codex must record an exact verified environment");
    };
    assert_eq!(
        environment.0.get("OPENAI_API_KEY").map(String::as_str),
        Some("from-daemon")
    );
    let launch = chat::Launch {
        provider: Provider::Codex,
        recipe,
        session_id: Some(thread),
        draft_model: None,
    };
    let window = BTreeMap::from([("OPENAI_API_KEY".into(), "from-window".into())]);
    let prepared =
        prepare_native_process_launch(&launch, None, &window, Some(&environment.0)).unwrap();
    assert_eq!(
        prepared
            .recipe
            .environment
            .get("OPENAI_API_KEY")
            .map(String::as_str),
        Some("from-daemon")
    );

    crate::host::finish_chat_shutdown(&host).unwrap();
}

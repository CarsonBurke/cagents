//! Real execed holder/provider and kernel daemon-lease qualification. This
//! isolates HOME/runtime/data; native UI qualification separately kills cagentsd.
use super::*;
use crate::{
    agent_execution::{
        Authority, Destination, Origin, Spec, State, Submit, Surface, Target as ExecutionTarget,
    },
    model::{HostIncarnation, HostSessionId, ProjectKind},
    workspace_model::ModelEdit,
};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

const MODE: &str = "CAGENTS_CLAUDE_HOLDER_TEST";

#[cfg(target_os = "linux")]
struct DetachedFixtureWork(crate::daemon::PinnedProcess);

#[cfg(target_os = "linux")]
impl DetachedFixtureWork {
    fn pin(root: &Path) -> Self {
        let pid: u32 = fs::read_to_string(root.join("detached-work-pid"))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(unsafe { libc::getsid(pid as i32) }, pid as i32);
        Self(crate::daemon::PinnedProcess::open(pid).unwrap())
    }

    fn assert_running(&self) {
        assert!(
            !self.0.exited().unwrap(),
            "provider's detached work was stopped"
        );
    }
}

#[cfg(target_os = "linux")]
impl Drop for DetachedFixtureWork {
    fn drop(&mut self) {
        let _ = self.0.signal(libc::SIGKILL);
    }
}

pub(super) fn retained_helper_executable() -> std::path::PathBuf {
    let executable = std::path::PathBuf::from(
        std::env::var_os("CAGENTS_TEST_RETAINED_ACTOR_HELPER")
            .expect("CAGENTS_TEST_RETAINED_ACTOR_HELPER must name this head's cagentsd; see the host test lane in docs/development.md"),
    );
    assert!(
        executable.is_absolute(),
        "retained-actor helper path must be absolute"
    );
    executable
}

// Exercise the actual shutdown tail, not a hand-built PreparedUpgrade. The
// provider, holder, checkpoint and successor all retain one issued session.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn committed_upgrade_tail_preserves_exact_claude_actor_and_successor_attachment() {
    if retained_upgrade_isolated() {
        return;
    }
    retained_upgrade_tail(false);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn failed_final_upgrade_save_preserves_exact_claude_actor_and_successor_attachment() {
    if retained_upgrade_isolated() {
        return;
    }
    retained_upgrade_tail(true);
}

const RETAINED_UPGRADE_SCRATCH: &str = "CAGENTS_RETAINED_UPGRADE_SCRATCH";

/// The supervisor owns the fixture's directory: it outlives every process the
/// worker started, including its detached holder.
fn retained_upgrade_isolated() -> bool {
    crate::retained_fixture::run_isolated_with_scratch(
        &std::env::temp_dir(),
        RETAINED_UPGRADE_SCRATCH,
        "ru-",
    )
}

/// Runs the test `name` of this module in a process of its own, whose paths are
/// all in the directory returned there. Returns nothing once that has passed.
fn retained_upgrade_root(name: &str) -> Option<std::path::PathBuf> {
    use crate::process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor};
    const CHILD: &str = "CAGENTS_RETAINED_UPGRADE_TEST";
    const SCOPE: &str = "CAGENTS_RETAINED_UPGRADE_AUTHORITY_PRESENCE";
    const ROOT: &str = "CAGENTS_RETAINED_UPGRADE_ROOT";
    let _helper = retained_helper_executable();
    if std::env::var(CHILD).as_deref() != Ok(name) {
        let root = std::path::PathBuf::from(
            std::env::var_os(RETAINED_UPGRADE_SCRATCH)
                .expect("the retained upgrade fixture needs its supervisor's scratch directory"),
        );
        let root = root.as_path();
        fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
        for path in [
            "home/.claude",
            "run",
            "data",
            "config",
            "cache",
            "bin",
            "project",
            "tmp",
        ] {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        let mut command = CommandSpec::new(std::env::current_exe().unwrap());
        // Inherit the caller's opaque delegation and actual validated helper;
        // neither value is copied into a marker or replaced with User authority.
        for (key, _) in std::env::vars_os() {
            if key != std::ffi::OsStr::new(crate::agent_execution::AUTHORITY_ENV)
                && key != std::ffi::OsStr::new("CAGENTS_TEST_RETAINED_ACTOR_HELPER")
                && key != std::ffi::OsStr::new(crate::retained_fixture::OWNER_ENV)
            {
                command = command.env_remove(key);
            }
        }
        command = command
            .args([
                "--exact",
                &format!("host::chat::retained_actor_tests::{name}"),
                "--nocapture",
                "--test-threads=1",
            ])
            .cwd(root)
            .env(CHILD, name)
            .env(
                SCOPE,
                if Authority::from_environment() != Authority::default() {
                    "present"
                } else {
                    "absent"
                },
            )
            .env(ROOT, root)
            .env("CAGENTS_RETAINED_ACTOR_FIXTURE", "1")
            .env("HOME", root.join("home"))
            .env("CLAUDE_CONFIG_DIR", root.join("home/.claude"))
            .env("XDG_RUNTIME_DIR", root.join("run"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("TMPDIR", root.join("tmp"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", root.join("bin").display()),
            )
            .timeout(Duration::from_secs(90))
            .output_limits(256 * 1024, 256 * 1024);
        let result = SystemProcessExecutor.execute(&command, &CancellationToken::new());
        let (stdout, stderr) = match &result {
            Ok(output) => (&output.stdout, &output.stderr),
            Err(error) => (&error.stdout, &error.stderr),
        };
        fs::write(root.join("child-stdout"), stdout).unwrap();
        fs::write(root.join("child-stderr"), stderr).unwrap();
        let output = result.expect("bounded retained-upgrade child must settle");
        assert!(
            output.success,
            "retained upgrade child failed (evidence {}):\n{}\n{}",
            root.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"));
        return None;
    }
    let expected_scope = match std::env::var(SCOPE).unwrap().as_str() {
        "present" => true,
        "absent" => false,
        _ => panic!("invalid inherited scope marker"),
    };
    assert_eq!(
        Authority::from_environment() != Authority::default(),
        expected_scope
    );
    Some(std::path::PathBuf::from(std::env::var_os(ROOT).unwrap()))
}

fn retained_upgrade_tail(fail_final_save: bool) {
    use crate::upgrade::handoff::{Phase, Store};
    let name = if fail_final_save {
        "failed_final_upgrade_save_preserves_exact_claude_actor_and_successor_attachment"
    } else {
        "committed_upgrade_tail_preserves_exact_claude_actor_and_successor_attachment"
    };
    let Some(root) = retained_upgrade_root(name) else {
        return;
    };
    install_provider(&root.join("bin/claude"));
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = |incarnation| HostSessionProof {
        host_session_id: HostSessionId::new("retained-upgrade-fixture"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new(incarnation),
    };
    let first = proof("first");
    let mut lease = Some(crate::daemon::HostLease::acquire(&paths, &first).unwrap());
    let registry_path = root.join("registry.sqlite3");
    let mut registry = super::super::model::Registry::at(&registry_path).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: root.join("project"),
            name: "Retained upgrade fixture".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let accepted = registry
        .submit_agent(
            &Origin::User,
            &Submit {
                name: None,
                destination: Destination::New(Spec {
                    provider: Provider::Claude,
                    account: Some(crate::account::Account::system(Provider::Claude).id()),
                    target: ExecutionTarget {
                        repository: root.join("project"),
                        directory: root.join("project"),
                        placement: None,
                    },
                    surface: Surface::Chat,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                }),
                prompt: "One exact slow turn".into(),
                idempotency_key: "retained-upgrade-one-turn".into(),
            },
            1,
        )
        .unwrap();
    let mut state = HostState::new(first.clone());
    state.install_model(registry);
    let host = Arc::new(HostLock::new(state));
    let notifications = super::super::notifications::Broker::start(
        &host,
        crate::notifications::Application::Cagents,
    )
    .unwrap();
    host.services()
        .set_notifications(Some(notifications.handle()));
    let source = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        root.join("project"),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    let id = source.id;
    start_execution(
        &host,
        0,
        source,
        Arc::new(chat::protocol::ExecutionContext::capture(&root.join("project")).unwrap()),
    )
    .unwrap();
    let handle = host.lock().unwrap().chats[&id].handle();
    let identity = handle
        .actor_identity()
        .expect("real execed retained Claude actor");
    let active_proof = Arc::new(std::sync::Mutex::new(first.clone()));
    struct Cleanup {
        owner: Option<crate::daemon::holder_registry::Record>,
        proof: Arc<std::sync::Mutex<HostSessionProof>>,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let Some(owner) = &self.owner else { return };
            // Preservation deliberately makes the old proxy unsuitable for
            // Close. Reauthenticate only this exact fixture owner for cleanup.
            let proof = self.proof.lock().unwrap().clone();
            let result = Handle::inspect_remote(owner, proof.clone())
                .and_then(|inspection| {
                    Handle::adopt_remote(owner, inspection.source, proof, |_| {})
                })
                .and_then(|handle| {
                    handle.close()?;
                    handle.finish_retained_close()
                });
            if let Err(error) = result {
                eprintln!("retained-upgrade cleanup remains unconfirmed: {error}");
            }
        }
    }
    let mut cleanup = Cleanup {
        owner: Some(identity.record.clone()),
        proof: active_proof.clone(),
    };
    let transcript_root = root
        .join("cache")
        .join(crate::instance::storage_name())
        .join("transcript-caches");
    let mut transcripts = fs::read_dir(&transcript_root)
        .unwrap()
        .map(|entry| entry.unwrap().path().join("transcript.sqlite"))
        .filter(|path| path.is_file());
    let transcript = transcripts
        .next()
        .expect("the helper has a disk transcript");
    assert!(transcripts.next().is_none());
    let runtime_chat = fs::read_dir(&paths.directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|directory| directory.join("actor-journal.sqlite").is_file())
        .expect("the helper's journal stays in its runtime directory");
    assert!(!runtime_chat.join("transcript.sqlite").exists());
    let registry = super::super::agent_execution::registry(&host).unwrap();
    let source = host.lock().unwrap().chats[&id].session();
    registry
        .lock()
        .unwrap()
        .bind_agent(
            accepted.agent.id,
            None,
            crate::agent_execution::HostedSession::Chat(source),
        )
        .unwrap();
    // A run's prompt is refused until the provider is ready, so wait as
    // agent execution does; on a loaded host Claude's initialize reply can
    // still be outstanding here.
    super::super::agent_execution::await_provider_ready(&handle)
        .map_err(|(_, error)| error)
        .unwrap();
    handle
        .command_for_run(
            accepted.run.id,
            chat::Command::Prompt {
                text: "One exact slow turn".into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            },
        )
        .unwrap();
    wait_until(
        || {
            root.join("provider-done").exists()
                && registry
                    .lock()
                    .unwrap()
                    .agent_run(accepted.run.id)
                    .unwrap()
                    .state
                    == State::Succeeded
                && handle.is_idle()
                && handle
                    .uncommitted_outcomes()
                    .is_ok_and(|outcomes| outcomes.is_empty())
        },
        "accepted Claude turn and semantic ACK did not settle",
    );
    let session_id = handle
        .confirmed_session_id()
        .expect("provider confirmed issued session");
    assert!(matches!(
        handle.native_continuity(),
        chat::NativeContinuity::RetainedClaudeActor { protocol: 2 }
    ));
    let control_gate = host.lock().unwrap().control_gate.clone();
    let control = control_gate.exclusive();
    let capability = host
        .lock()
        .unwrap()
        .shutdown_preflight(Instant::now())
        .unwrap()
        .capability;
    super::super::state::prepare_upgrade(&host, capability, false).unwrap();
    drop(control);
    let store = Store::discover().unwrap();
    let prepared = store.load().unwrap().unwrap();
    assert_eq!(prepared.phase, Phase::Prepared);
    assert_eq!(prepared.chats.len(), 1);
    assert_eq!(
        prepared.chats[0].launch.session_id.as_deref(),
        Some(session_id.as_str())
    );
    assert_eq!(
        prepared.chats[0].source.native_continuity,
        handle.native_continuity()
    );
    let prepared_bytes = fs::read(&store.path).unwrap();
    if fail_final_save {
        fs::rename(&store.path, root.join("prepared-backup.json")).unwrap();
        fs::create_dir(&store.path).unwrap();
    }
    let result = super::super::finish_chat_shutdown(&host);
    if fail_final_save {
        let error = result.expect_err("actual Ready publication must fail");
        assert!(
            error.contains(&std::io::Error::from_raw_os_error(libc::EISDIR).to_string()),
            "must fail the actual checkpoint rename, not an earlier actor operation: {error}"
        );
        assert!(store.path.is_dir());
        assert_eq!(
            fs::read(root.join("prepared-backup.json")).unwrap(),
            prepared_bytes
        );
    } else {
        assert!(
            result.is_ok(),
            "retained Claude must not receive a forbidden post-preserve Close: {result:?}"
        );
        let ready = store.load().unwrap().unwrap();
        assert_eq!(ready.phase, Phase::Ready);
        assert_eq!(ready.chats[0].launch, prepared.chats[0].launch);
    }
    assert!(!host.lock().unwrap().has_committed_upgrade());
    assert!(identity.record.root.is_current() && identity.record.holder.is_current());
    assert_eq!(
        fs::read_to_string(root.join("prompts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    let old_host = Arc::downgrade(&host);
    let proxy_alive = handle.resource_lifetime();
    drop(handle);
    drop(notifications);
    drop(host);
    wait_until(
        || old_host.strong_count() == 0 && !proxy_alive(),
        "old daemon/proxy did not detach",
    );
    drop(lease.take());
    assert_eq!(
        crate::transcript_cache::sweep(&transcript_root)
            .unwrap()
            .count,
        0
    );
    let next = proof("successor");
    lease = Some(crate::daemon::HostLease::acquire(&paths, &next).unwrap());
    *active_proof.lock().unwrap() = next.clone();
    let mut state = HostState::new(next);
    state.enable_holder_recovery();
    state.install_model(super::super::model::Registry::at(&registry_path).unwrap());
    let successor = Arc::new(HostLock::new(state));
    let notifications = super::super::notifications::Broker::start(
        &successor,
        crate::notifications::Application::Cagents,
    )
    .unwrap();
    successor
        .services()
        .set_notifications(Some(notifications.handle()));
    if fail_final_save {
        // No Ready checkpoint was published; only the exact holder remains.
        super::native_recovery::restore(&successor, 0, &prepared.chats[0].source).unwrap();
    } else {
        // The successor daemon's own startup restore, which reattached this
        // actor and then refused it as already live on a second pass (#2023).
        let unattached = super::super::state::restore_upgrade(&successor).unwrap();
        assert!(unattached.is_empty());
        assert!(successor.lock().unwrap().startup_recovery().is_none());
        assert!(store.load().unwrap().is_none());
    }
    let handle = successor.lock().unwrap().chats[&id].handle();
    assert!(
        transcript.is_file(),
        "the original helper still owns the cache"
    );
    assert_eq!(handle.actor_identity(), Some(identity.clone()));
    assert_eq!(
        handle.confirmed_session_id().as_deref(),
        Some(session_id.as_str())
    );
    handle.set_visible(true);
    wait_until(
        || {
            handle
                .snapshot(None)
                .is_some_and(|snapshot| snapshot.items.len() >= 40)
        },
        "successor failed to hydrate retained transcript",
    );
    let snapshot = handle.snapshot(None).unwrap();
    assert_retained_copy_sources(&handle, &snapshot, "One exact slow turn");
    let transcript = snapshot
        .items
        .iter()
        .filter_map(|item| match &item.content {
            chat::ItemContent::Text {
                text,
                thinking: false,
                ..
            } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    for index in 0..40 {
        assert_eq!(transcript.matches(&format!("FRAME_{index:03}|")).count(), 1);
    }
    let successor_registry = super::super::agent_execution::registry(&successor).unwrap();
    assert_eq!(
        successor_registry
            .lock()
            .unwrap()
            .agent_run(accepted.run.id)
            .unwrap()
            .state,
        State::Succeeded
    );
    super::super::agent_execution::process(
        &successor,
        Authority::default(),
        crate::agent_execution::Operation::Close(accepted.agent.id),
    )
    .unwrap();
    wait_until(
        || !identity.record.root.is_current() && !identity.record.holder.is_current(),
        "normal owning Close left original provider/helper alive",
    );
    assert!(!successor.lock().unwrap().chats.contains_key(&id));
    assert_eq!(
        fs::read_to_string(root.join("prompts"))
            .unwrap()
            .lines()
            .count(),
        1,
        "upgrade/recovery must not replay the accepted prompt"
    );
    cleanup.owner = None;
    drop(notifications);
    drop(lease);
}

/// A chat no agent has goes on in the same process after an update. The daemon
/// that takes it over still owes it the mode the person chose, and starts no
/// turn there until the process has it.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_permission_mode_still_owed_goes_with_a_chat_through_an_update() {
    if retained_upgrade_isolated() {
        return;
    }
    let name = "a_permission_mode_still_owed_goes_with_a_chat_through_an_update";
    let Some(root) = retained_upgrade_root(name) else {
        return;
    };
    install_provider(&root.join("bin/claude"));
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = |incarnation| HostSessionProof {
        host_session_id: HostSessionId::new("owed-mode-upgrade-fixture"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new(incarnation),
    };
    let registry_path = root.join("registry.sqlite3");
    let start_host = |proof: HostSessionProof| {
        let mut state = HostState::new(proof);
        state.enable_holder_recovery();
        state.install_model(super::super::model::Registry::at(&registry_path).unwrap());
        let host = Arc::new(HostLock::new(state));
        let notifications = super::super::notifications::Broker::start(
            &host,
            crate::notifications::Application::Cagents,
        )
        .unwrap();
        host.services()
            .set_notifications(Some(notifications.handle()));
        (host, notifications)
    };
    let first = proof("first");
    let lease = crate::daemon::HostLease::acquire(&paths, &first).unwrap();
    let (host, notifications) = start_host(first);
    let launch = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        root.join("project"),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    let id = launch.id;
    start_execution(
        &host,
        0,
        launch,
        Arc::new(chat::protocol::ExecutionContext::capture(&root.join("project")).unwrap()),
    )
    .unwrap();
    let handle = host.lock().unwrap().chats[&id].handle();
    let identity = handle.actor_identity().unwrap();
    struct Cleanup(crate::daemon::holder_registry::Record);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for process in [&self.0.root, &self.0.holder] {
                if process.is_current() {
                    unsafe {
                        libc::kill(process.pid, libc::SIGKILL);
                    }
                }
            }
        }
    }
    let _cleanup = Cleanup(identity.record.clone());
    super::super::agent_execution::await_provider_ready(&handle)
        .map_err(|(_, error)| error)
        .unwrap();
    handle
        .command(chat::Command::Prompt {
            text: "One turn before the update".into(),
            attachments: Vec::new(),
            mode: chat::PromptMode::Send,
        })
        .unwrap();
    wait_until(
        || {
            root.join("provider-done").exists()
                && handle.is_idle()
                && handle.confirmed_session_id().is_some()
        },
        "the turn before the update did not settle",
    );
    let conversation = handle.confirmed_session_id().unwrap();
    fs::write(root.join("refuse-mode"), "").unwrap();
    process(
        &host,
        0,
        ClientRequest::ChatCommand {
            chat_id: id,
            command: chat::Command::SetPermissionMode {
                mode: "plan".into(),
            },
        },
    )
    .unwrap();
    wait_until(
        || root.join("mode-refused").exists(),
        "the permission mode was never refused",
    );
    let owed = |host: &SharedHost| host.services().owed_modes().get(&conversation);
    assert_eq!(owed(&host).as_deref(), Some("plan"));

    let control_gate = host.lock().unwrap().control_gate.clone();
    let control = control_gate.exclusive();
    let capability = host
        .lock()
        .unwrap()
        .shutdown_preflight(Instant::now())
        .unwrap()
        .capability;
    super::super::state::prepare_upgrade(&host, capability, false).unwrap();
    drop(control);
    super::super::finish_chat_shutdown(&host).unwrap();
    let old_host = Arc::downgrade(&host);
    let proxy_alive = handle.resource_lifetime();
    drop(handle);
    drop(notifications);
    drop(host);
    wait_until(
        || old_host.strong_count() == 0 && !proxy_alive(),
        "the first daemon did not let go of the chat",
    );
    drop(lease);

    let next = proof("successor");
    let lease = crate::daemon::HostLease::acquire(&paths, &next).unwrap();
    let (successor, notifications) = start_host(next);
    let unattached = super::super::state::restore_upgrade(&successor).unwrap();
    assert!(unattached.is_empty());
    let handle = successor.lock().unwrap().chats[&id].handle();
    assert_eq!(handle.actor_identity(), Some(identity.clone()));
    assert_eq!(owed(&successor).as_deref(), Some("plan"));
    assert!(
        super::super::agent_execution::begin_courier_work(&successor, id, &handle).is_none(),
        "a turn could begin in the mode the person left"
    );
    fs::remove_file(root.join("refuse-mode")).unwrap();
    super::super::agent_execution::continuation::give_owed_mode(&successor, id);
    wait_until(
        || handle.permission_mode().as_deref() == Some("plan"),
        "the next daemon never gave the chat its permission mode",
    );
    // Whoever gave it can still hold the mode as the chat shows it.
    wait_until(
        || {
            super::super::agent_execution::begin_courier_work(&successor, id, &handle).is_some()
                && owed(&successor).is_none()
        },
        "the chat still waited for the permission mode it has",
    );

    let session = successor.lock().unwrap().chats[&id].session();
    process(&successor, 0, ClientRequest::ChatAttach { session }).unwrap();
    process(&successor, 0, ClientRequest::ChatClose { chat_id: id }).unwrap();
    wait_until(
        || !identity.record.root.is_current() && !identity.record.holder.is_current(),
        "closing left the chat's process or its helper running",
    );
    drop(notifications);
    drop(lease);
}

/// Whether a chat runs in Claude Code's sandbox comes from settings that its
/// agent can edit. A daemon that takes the chat over goes by what they said
/// when it started.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_chat_taken_over_keeps_the_sandbox_it_started_in() {
    if retained_upgrade_isolated() {
        return;
    }
    let Some(root) = retained_upgrade_root("a_chat_taken_over_keeps_the_sandbox_it_started_in")
    else {
        return;
    };
    install_provider(&root.join("bin/claude"));
    let project = root.join("project");
    fs::create_dir(project.join(".claude")).unwrap();
    let choose = |enabled: bool| {
        fs::write(
            project.join(".claude/settings.local.json"),
            serde_json::json!({"sandbox": {"enabled": enabled}}).to_string(),
        )
        .unwrap();
    };
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let start_host = |incarnation| {
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("sandboxed-takeover-fixture"),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: HostIncarnation::new(incarnation),
        };
        let lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
        let mut state = HostState::new(proof);
        state.install_model(
            super::super::model::Registry::at(&root.join("registry.sqlite3")).unwrap(),
        );
        (Arc::new(HostLock::new(state)), lease)
    };
    let launch = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        project.clone(),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    let id = launch.id;
    let restrictions = |host: &SharedHost| {
        let handle = host.lock().unwrap().chats[&id].handle();
        handle.delegation_restrictions()
    };
    let sandbox = [crate::agent_execution::permission::Restriction::Sandbox];

    choose(true);
    let (host, lease) = start_host("first");
    start_execution(
        &host,
        0,
        launch,
        Arc::new(chat::protocol::ExecutionContext::capture(&project).unwrap()),
    )
    .unwrap();
    let identity = host.lock().unwrap().chats[&id]
        .handle()
        .actor_identity()
        .unwrap();
    struct Cleanup(crate::daemon::holder_registry::Record);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for process in [&self.0.root, &self.0.holder] {
                if process.is_current() {
                    unsafe {
                        libc::kill(process.pid, libc::SIGKILL);
                    }
                }
            }
        }
    }
    let _cleanup = Cleanup(identity.record.clone());
    assert_eq!(restrictions(&host), sandbox);

    // Its agent edits the settings, and the daemon is gone.
    choose(false);
    drop(host);
    drop(lease);
    let (successor, lease) = start_host("successor");
    restore_orphaned_native(&successor, &[]).unwrap();
    let handle = successor.lock().unwrap().chats[&id].handle();
    assert_eq!(handle.actor_identity(), Some(identity));
    assert_eq!(restrictions(&successor), sandbox);
    let session = successor.lock().unwrap().chats[&id].session();
    handle.close().unwrap();
    retained_actor::finish_close(&successor, &handle, &session).unwrap();
    drop(lease);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn slow_turn_keeps_exact_provider_and_frames_across_daemon_lease_rotation() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    retained_turn_final_action("close");
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn unknown_turn_outcome_survives_daemon_lease_rotation() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    retained_turn_final_action("unknown");
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn retained_terminal_handoff_proves_original_console_cleanup() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    retained_turn_final_action("handoff");
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn retained_checked_terminal_close_proves_original_console_cleanup() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    retained_turn_final_action("checked");
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn retained_completed_terminal_release_proves_original_console_cleanup() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    retained_turn_final_action("release");
}

fn retained_turn_final_action(action: &str) {
    let _helper_executable = retained_helper_executable();
    if std::env::var(MODE).as_deref() != Ok("fixture") {
        let name = match action {
            "close" => "slow_turn_keeps_exact_provider_and_frames_across_daemon_lease_rotation",
            "unknown" => "unknown_turn_outcome_survives_daemon_lease_rotation",
            "handoff" => "retained_terminal_handoff_proves_original_console_cleanup",
            "checked" => "retained_checked_terminal_close_proves_original_console_cleanup",
            "release" => "retained_completed_terminal_release_proves_original_console_cleanup",
            _ => unreachable!(),
        };
        let test = format!("host::chat::retained_actor_tests::{name}");
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let root = directory.path();
        for path in [
            "home/.claude",
            "run",
            "data",
            "config",
            "cache",
            "bin",
            "project",
        ] {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env_clear()
            .envs(crate::retained_fixture::owner_env())
            .env(
                "CAGENTS_TEST_RETAINED_ACTOR_HELPER",
                retained_helper_executable(),
            )
            .env(MODE, "fixture")
            .env("CAGENTS_RETAINED_ACTOR_FIXTURE", "1")
            .env("CAGENTS_HOLDER_ROOT", root)
            .env("HOME", root.join("home"))
            .env("CLAUDE_CONFIG_DIR", root.join("home/.claude"))
            .env("XDG_RUNTIME_DIR", root.join("run"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", root.join("bin").display()),
            )
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "isolated retained actor qualification failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_HOLDER_ROOT").unwrap());
    install_provider(&root.join("bin/claude"));
    let unknown_outcome = action == "unknown";
    let expected_state = if unknown_outcome {
        fs::write(root.join("without-turn-result"), "").unwrap();
        State::Interrupted
    } else {
        State::Succeeded
    };
    #[cfg(target_os = "linux")]
    if action == "handoff" {
        fs::write(root.join("leave-detached-work"), "").unwrap();
    }
    // Only this lease-rotation fixture opts into the third-frame barrier.
    fs::write(root.join("lease-third-frame-gate"), b"hold").unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = |incarnation| HostSessionProof {
        host_session_id: HostSessionId::new("retained-fixture"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new(incarnation),
    };
    let first = proof("first");
    let mut lease = Some(crate::daemon::HostLease::acquire(&paths, &first).unwrap());
    let path = root.join("registry.sqlite3");
    let mut registry = super::super::model::Registry::at(&path).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: root.join("project"),
            name: "Retained actor fixture".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let accepted = registry
        .submit_agent(
            &Origin::User,
            &Submit {
                name: None,
                destination: Destination::New(Spec {
                    provider: Provider::Claude,
                    account: Some(crate::account::Account::system(Provider::Claude).id()),
                    target: ExecutionTarget {
                        repository: root.join("project"),
                        directory: root.join("project"),
                        placement: None,
                    },
                    surface: Surface::Chat,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                }),
                prompt: "One exact slow turn".into(),
                idempotency_key: "one-slow-turn".into(),
            },
            1,
        )
        .unwrap();
    let mut state = HostState::new(first.clone());
    state.install_model(registry);
    let host = Arc::new(HostLock::new(state));
    let notifications = super::super::notifications::Broker::start(
        &host,
        crate::notifications::Application::Cagents,
    )
    .unwrap();
    host.services()
        .set_notifications(Some(notifications.handle()));
    let source = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        root.join("project"),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    let id = source.id;
    let context =
        Arc::new(chat::protocol::ExecutionContext::capture(&root.join("project")).unwrap());
    start_execution(&host, 0, source, context).unwrap();
    let handle = host.lock().unwrap().chats[&id].handle();
    let identity = handle
        .actor_identity()
        .expect("the test opts into a real retained actor");
    let active_proof = Arc::new(std::sync::Mutex::new(first.clone()));
    struct Cleanup {
        owner: crate::daemon::holder_registry::Record,
        pair: Option<crate::daemon::holder_registry::Record>,
        proof: Arc<std::sync::Mutex<HostSessionProof>>,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let proof = self.proof.lock().unwrap().clone();
            if let Ok(inspection) = Handle::inspect_remote(&self.owner, proof.clone())
                && let Ok(handle) =
                    Handle::adopt_remote(&self.owner, inspection.source, proof, |_| {})
                && handle.close().is_ok()
                && handle.finish_retained_close().is_ok()
                && self
                    .pair
                    .as_ref()
                    .is_none_or(|pair| !pair.root.is_current() && !pair.holder.is_current())
            {
                return;
            }
            // Only this fixture's exact process incarnations; no name/group sweep.
            for owner in std::iter::once(&self.owner).chain(self.pair.iter()) {
                for process in [&owner.root, &owner.holder] {
                    if process.is_current() {
                        unsafe {
                            libc::kill(process.pid, libc::SIGKILL);
                        }
                    }
                }
            }
        }
    }
    let mut cleanup = Cleanup {
        owner: identity.record.clone(),
        pair: None,
        proof: active_proof.clone(),
    };
    // Fail the independent notification transaction after the execution cursor
    // can commit. Adoption must replay that attention before acknowledging it.
    let attention_path = crate::instance::project_dirs()
        .unwrap()
        .data_dir()
        .join("agent-attention.sqlite3");
    wait_until(
        || {
            attention_path.exists()
                && rusqlite::Connection::open(&attention_path).is_ok_and(|db| {
                    db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='seen')",
                [], |row| row.get::<_, bool>(0),
            ).unwrap_or(false)
                })
        },
        "notification journal did not initialize",
    );
    let attention_fault = rusqlite::Connection::open(&attention_path).unwrap();
    attention_fault.execute_batch("CREATE TRIGGER reject_retained_attention BEFORE INSERT ON seen BEGIN SELECT RAISE(ABORT, 'fixture attention commit failure'); END;").unwrap();
    // A real holder-owned thin console shares this native actor's exact ID.
    // Adoption retains the authenticated source in its private cleanup owner;
    // native recovery must separately bind that exact worker and project its
    // current daemon proof, without replacing the original PTY process.
    host.lock().unwrap().enable_holder_recovery();
    let console_recipe = crate::model::LaunchRecipe {
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: root.join("project"),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    host.lock()
        .unwrap()
        .chats
        .get_mut(&id)
        .unwrap()
        .console_recipe = Some(console_recipe.clone());
    let terminal =
        crate::terminal_ipc::TerminalDescriptor::relaunchable(id, console_recipe.clone(), None)
            .session;
    let (descriptor, console) = super::super::state::spawn_terminal_view_owned(
        &host,
        0,
        terminal,
        crate::terminal_ipc::TerminalSpawnOptions::default(),
        None,
        true,
    )
    .unwrap();
    let pair = console
        .holder_identity()
        .expect("fixture requires actual terminal holder")
        .clone();
    cleanup.pair = Some(pair.clone());
    let mut paired_source = handle
        .actor_identity()
        .and_then(|owner| Handle::inspect_remote(&owner.record, first.clone()).ok())
        .unwrap()
        .source;
    paired_source.terminal = Some(Box::new(descriptor.session.clone()));
    handle
        .update_native_source(
            paired_source.clone(),
            Some(console_recipe.clone()),
            Some(pair.clone()),
        )
        .unwrap();
    {
        let mut state = host.lock().unwrap();
        let record = state.chats.get_mut(&id).unwrap();
        record.set_session_for_test(paired_source);
        record.paired_terminal = Some(console.clone());
    }
    let registry = super::super::agent_execution::registry(&host).unwrap();
    let hosted_source = host.lock().unwrap().chats[&id].session();
    registry
        .lock()
        .unwrap()
        .bind_agent(
            accepted.agent.id,
            None,
            crate::agent_execution::HostedSession::Chat(hosted_source.clone()),
        )
        .unwrap();
    // A run's prompt is refused until the provider is ready, so wait as
    // agent execution does; on a loaded host Claude's initialize reply can
    // still be outstanding here.
    super::super::agent_execution::await_provider_ready(&handle)
        .map_err(|(_, error)| error)
        .unwrap();
    handle
        .command_for_run(
            accepted.run.id,
            chat::Command::Prompt {
                text: "One exact slow turn".into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            },
        )
        .unwrap();
    wait_until_with_diagnostic(
        || {
            fs::read_to_string(root.join("produced"))
                .unwrap_or_default()
                .lines()
                .count()
                >= 3
        },
        "provider never began its slow turn",
        || slow_turn_diagnostic(&root, &handle),
    );
    assert_eq!(
        fs::read_to_string(root.join("produced"))
            .unwrap()
            .lines()
            .count(),
        3,
        "the opt-in provider gate must hold after exactly the third frame",
    );
    // Provider writes and HOST semantic commits are independent. Hold the
    // actual turn open while awaiting the real transactional run/cursor pair;
    // neither this predicate nor its polling drives the semantic broker.
    let commit_deadline = Instant::now() + Duration::from_secs(15);
    wait_until_before_with_diagnostic(
        commit_deadline,
        || {
            let registry = registry.lock().unwrap();
            registry.agent_run(accepted.run.id).unwrap().state == State::Running
                && registry
                    .native_actor_cursor_for_test(identity.instance)
                    .unwrap()
                    .is_some_and(|sequence| sequence > 0)
        },
        "provider began but its Running state and semantic cursor did not commit",
        || {
            running_commit_diagnostic(
                &root,
                &host,
                &handle,
                &registry,
                &identity,
                accepted.run.id,
                &first,
            )
        },
    );
    assert_eq!(
        registry
            .lock()
            .unwrap()
            .agent_run(accepted.run.id)
            .unwrap()
            .state,
        State::Running
    );
    assert!(
        registry
            .lock()
            .unwrap()
            .native_actor_cursor_for_test(identity.instance)
            .unwrap()
            .is_some_and(|sequence| sequence > 0)
    );
    // Invalid hybrids must still be refused by the actual current helper;
    // recovery must project a genuine issued descriptor rather than relax it.
    let inspection = Handle::inspect_remote(&identity.record, first.clone()).unwrap();
    let mut invalid = inspection.source.clone();
    invalid.launch.session_id = handle.confirmed_session_id();
    assert!(invalid.launch.session_id.is_some());
    invalid.native_continuity = chat::NativeContinuity::ReconnectOnly;
    let refusal = handle
        .update_native_source(invalid, Some(console_recipe.clone()), Some(pair.clone()))
        .unwrap_err();
    assert!(refusal.contains("issued recipe identity"), "{refusal}");
    let mut wrong_uuid = inspection.source;
    wrong_uuid.native_continuity = handle.native_continuity();
    wrong_uuid.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    assert!(
        handle
            .update_native_source(wrong_uuid, Some(console_recipe.clone()), Some(pair.clone()))
            .is_err()
    );
    let release_turn = || {
        fs::write(root.join("lease-third-frame-release"), b"continue").unwrap();
    };
    let finished_before_restart = if unknown_outcome {
        release_turn();
        let mut finished_at = None;
        wait_until(
            || {
                finished_at = handle.snapshot(None).and_then(|snapshot| {
                    (snapshot.detail == chat::TURN_OUTCOME_UNKNOWN)
                        .then_some(snapshot.finished_at)
                        .flatten()
                });
                finished_at.is_some()
            },
            "the old daemon did not present the unknown outcome",
        );
        finished_at
    } else {
        None
    };
    let old_host = Arc::downgrade(&host);
    let old_proxy_alive = handle.resource_lifetime();
    console.preserve_for_restart().unwrap();
    drop(console);
    drop(handle);
    drop(notifications);
    drop(host);
    drop(lease.take());
    wait_until(
        || old_host.strong_count() == 0 && !old_proxy_alive(),
        "the original HOST/proxy did not detach before provider release",
    );
    if !unknown_outcome {
        release_turn();
    }
    // The actual reducer, accepted command UUID, Store and protocol pipes stay
    // in the same helper while there is no daemon lease or attached proxy.
    wait_until(
        || root.join("provider-done").exists(),
        "provider did not complete while detached",
    );
    assert!(
        identity.record.root.is_current(),
        "the original provider must still own its stream"
    );
    let next = proof("second");
    lease = Some(crate::daemon::HostLease::acquire(&paths, &next).unwrap());
    *active_proof.lock().unwrap() = next.clone();
    // Inspect the actual orphan under the successor's lease before adoption;
    // its issued source, not a private Host alias list, witnesses cleanup custody.
    let (inspected_console, _) = crate::terminal::inspect_holder(
        &crate::terminal::holder::socket(&crate::terminal::holder::directory().unwrap(), id),
        &pair,
        &next,
    )
    .unwrap();
    let mut state = HostState::new(next);
    state.enable_holder_recovery();
    state.install_model(super::super::model::Registry::at(&path).unwrap());
    let successor = Arc::new(HostLock::new(state));
    let _notifications = super::super::notifications::Broker::start(
        &successor,
        crate::notifications::Application::Cagents,
    )
    .unwrap();
    successor
        .services()
        .set_notifications(Some(_notifications.handle()));
    super::super::state::restore_orphaned_holders(&successor).unwrap();
    let restored_console = {
        let state = successor.lock().unwrap();
        let terminal = &state.terminals[&id];
        // Keep the actual holder's issued source for cleanup, independently
        // of the public current-daemon presentation or later native binding.
        assert_eq!(terminal.session, inspected_console.source);
        assert_eq!(
            terminal.session.continuity.live_proof(),
            Some(first.clone())
        );
        assert_eq!(terminal.handle.holder_identity(), Some(&pair));
        assert!(!terminal.handle.is_completed());
        assert!(!state.chats.contains_key(&id));
        assert!(!state.chat_bindings.contains_key(&id));
        assert!(!state.native_actor_startups.contains_key(&id));
        let descriptor = state.descriptor(0, id).unwrap();
        assert!(!descriptor.attached);
        assert!(matches!(
            descriptor.session.continuity,
            crate::model::TerminalContinuity::DetachedSameBoot { .. }
        ));
        assert_eq!(
            descriptor.session.continuity.live_proof().as_ref(),
            Some(state.proof())
        );
        terminal.handle.clone()
    };
    // One real restore attempt exposes its exact refusal in the surviving raw
    // panic log; orphan discovery otherwise logs and intentionally skips errors.
    super::native_recovery::restore(&successor, 0, &hosted_source).unwrap();
    {
        let state = successor.lock().unwrap();
        let record = &state.chats[&id];
        assert!(state.terminals[&id].handle.same_worker(&restored_console));
        assert_eq!(state.terminals[&id].handle.holder_identity(), Some(&pair));
        assert!(
            pair.root.is_current(),
            "the exact original console process must survive"
        );
        assert_eq!(
            record.session().terminal.as_deref(),
            Some(&state.native_terminal_projection(id).unwrap())
        );
        assert!(
            record
                .paired_terminal
                .as_ref()
                .unwrap()
                .same_worker(&state.terminals[&id].handle)
        );
    }
    let handle = successor.lock().unwrap().chats[&id].handle();
    assert_eq!(
        handle.actor_identity(),
        Some(identity.clone()),
        "adoption must retain both helper and original provider incarnations"
    );
    let retained = retained_actor::retained_runs(&successor);
    let registry = super::super::agent_execution::registry(&successor).unwrap();
    let mut replayed_evidence = None;
    wait_until(
        || {
            let page = handle.uncommitted_outcomes().unwrap();
            let Some(entry) = page.iter().find(|entry| {
                matches!(
                    &entry.update,
                    Update::Attention(_) | Update::AttentionContext { .. }
                )
            }) else {
                return false;
            };
            let committed = registry
                .lock()
                .unwrap()
                .native_actor_cursor_for_test(identity.instance)
                .unwrap()
                .is_some_and(|cursor| cursor >= entry.sequence);
            if committed {
                let evidence = match &entry.update {
                    Update::Attention(evidence) | Update::AttentionContext { evidence, .. } => {
                        evidence
                    }
                    _ => unreachable!(),
                };
                replayed_evidence = Some(serde_json::to_string(evidence).unwrap());
            }
            committed
        },
        "the failed notification write must retain attention despite a committed registry cursor",
    );
    attention_fault
        .execute_batch("DROP TRIGGER reject_retained_attention;")
        .unwrap();
    drop(attention_fault);
    registry
        .lock()
        .unwrap()
        .interrupt_unproven_agent_runs_except(2, &retained)
        .unwrap();
    wait_until(
        || {
            registry
                .lock()
                .unwrap()
                .agent_run(accepted.run.id)
                .unwrap()
                .state
                == expected_state
        },
        "retained final outcome did not commit",
    );
    let run = registry.lock().unwrap().agent_run(accepted.run.id).unwrap();
    for index in 0..40 {
        assert_eq!(
            run.result
                .text
                .matches(&format!("FRAME_{index:03}|"))
                .count(),
            1,
            "missing or duplicate frame {index}"
        );
    }
    handle.set_visible(true);
    wait_until(
        || {
            handle
                .snapshot(None)
                .is_some_and(|snapshot| snapshot.items.len() >= 40)
        },
        "retained transcript failed to hydrate",
    );
    let snapshot = handle.snapshot(None).unwrap();
    if unknown_outcome {
        assert_eq!(snapshot.detail, chat::TURN_OUTCOME_UNKNOWN);
        assert_eq!(snapshot.finished_at, finished_before_restart);
    }
    assert_retained_copy_sources(&handle, &snapshot, "One exact slow turn");
    let transcript = snapshot
        .items
        .iter()
        .filter_map(|item| match &item.content {
            chat::ItemContent::Text {
                text,
                thinking: false,
                ..
            } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    for index in 0..40 {
        assert_eq!(transcript.matches(&format!("FRAME_{index:03}|")).count(), 1);
    }
    assert_eq!(
        fs::read_to_string(root.join("prompts"))
            .unwrap()
            .lines()
            .count(),
        1,
        "adoption must never resend the accepted prompt"
    );
    wait_until(
        || handle.uncommitted_outcomes().unwrap().is_empty(),
        "all semantic stores must commit before helper ACK",
    );
    let attention = rusqlite::Connection::open(&attention_path).unwrap();
    let committed: u64 = attention
        .query_row(
            // `seen` only allocates ordinals; admitted evidence is durable in
            // the ledger that a rollback daemon's pruning cannot reach.
            "SELECT count(*) FROM attention_evidence WHERE evidence=?1",
            [replayed_evidence.unwrap()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        committed, 1,
        "the retained attention must commit once before helper ACK"
    );
    let mut expected_retirement = successor.lock().unwrap().chats[&id].session();
    expected_retirement.launch.session_id = handle.confirmed_session_id();
    let proof = successor.lock().unwrap().proof().clone();
    if matches!(action, "close" | "unknown") {
        super::super::agent_execution::process(
            &successor,
            Authority::default(),
            crate::agent_execution::Operation::Close(accepted.agent.id),
        )
        .unwrap();
    } else if action == "handoff" {
        #[cfg(target_os = "linux")]
        let detached = DetachedFixtureWork::pin(&root);
        process_inner(
            &successor,
            0,
            ClientRequest::ChatAttach {
                session: expected_retirement.clone(),
            },
        )
        .unwrap();
        let other_transition = {
            let mut state = successor.lock().unwrap();
            capacity::Reservation::closing(&successor, &mut state, &expected_retirement).unwrap()
        };
        assert!(
            process_inner(
                &successor,
                0,
                ClientRequest::ChatReturnTerminal { chat_id: id }
            )
            .is_err(),
            "a second handoff cannot stop an actor or spawn a writer through another transition's reservation"
        );
        assert!(identity.record.root.is_current() && pair.root.is_current());
        assert!(!handle.is_completed());
        assert_eq!(successor.lock().unwrap().terminals.len(), 1);
        drop(other_transition);
        let ServerResponse::ChatTerminal {
            session, snapshot, ..
        } = process_inner(
            &successor,
            0,
            ClientRequest::ChatReturnTerminal { chat_id: id },
        )
        .unwrap()
        else {
            panic!("expected exact terminal handoff");
        };
        #[cfg(target_os = "linux")]
        detached.assert_running();
        assert_eq!(snapshot.session_id, expected_retirement.launch.session_id);
        assert_eq!(
            session.launch,
            expected_retirement
                .launch
                .terminal_recipe_with_permission_mode(snapshot.permission_mode.as_deref())
                .unwrap()
        );
        assert_ne!(session.id, id);
        {
            let state = successor.lock().unwrap();
            assert!(!state.chats.contains_key(&id));
            assert!(
                !state.terminals.contains_key(&id),
                "handoff must remove the exact original console"
            );
            assert!(state.terminals.contains_key(&session.id));
        }
        let ServerResponse::ChatTerminal {
            session: repeated, ..
        } = process_inner(
            &successor,
            0,
            ClientRequest::ChatReturnTerminal { chat_id: id },
        )
        .unwrap()
        else {
            panic!("expected idempotent handoff receipt");
        };
        assert_eq!(repeated, session);
        assert_eq!(successor.lock().unwrap().terminals.len(), 1);
        let replacement = successor.lock().unwrap().terminals[&session.id]
            .handle
            .clone();
        replacement.close_with_receipt(&session, &proof).unwrap();
        successor.lock().unwrap().retire_terminal(session.id);
        process_inner(
            &successor,
            0,
            ClientRequest::ChatCommitTerminal {
                terminal_id: session.id,
            },
        )
        .unwrap();
    } else {
        super::super::client::process_request(
            &successor,
            0,
            ClientRequest::Attach {
                terminal_id: id,
                after_generation: 0,
                after_event_sequence: 0,
            },
        )
        .unwrap();
        let request = if action == "checked" {
            ClientRequest::CloseTerminalChecked {
                terminal_id: id,
                allow_active: true,
            }
        } else {
            let worker = successor.lock().unwrap().terminals[&id].handle.clone();
            assert_eq!(
                worker.close_checked(true),
                crate::terminal_ipc::TerminalCloseResult::Closed
            );
            // The worker is done before the daemon has recorded how it exited,
            // and a client releases only a terminal listed with its exit.
            let listed = || successor.lock().unwrap().descriptor(0, id).unwrap().session;
            wait_until(
                || {
                    matches!(
                        listed().continuity,
                        crate::model::TerminalContinuity::RelaunchAvailable {
                            last_exit: Some(_),
                            ..
                        }
                    )
                },
                "the daemon never recorded the closed terminal's exit",
            );
            ClientRequest::ReleaseCompletedTerminal {
                session: listed(),
                allow_active: true,
            }
        };
        let (response, _, _) =
            super::super::client::process_request(&successor, 0, request).unwrap();
        assert!(matches!(response, ServerResponse::TerminalCloseChecked {
            terminal_id, outcome: crate::terminal_ipc::TerminalCloseResult::Closed,
        } if terminal_id == id));
        assert!(!successor.lock().unwrap().chats.contains_key(&id));
    }
    wait_until_with_diagnostic(
        || {
            !identity.record.holder.is_current()
                && !identity.record.root.is_current()
                && !pair.holder.is_current()
                && !pair.root.is_current()
        },
        "explicit close left a native or paired owner",
        || close_owner_diagnostic(&identity.record, &pair),
    );
    let retirement = registry
        .lock()
        .unwrap()
        .native_actor_retirement(identity.instance)
        .unwrap()
        .expect("owning Close must durably retire the exact actor");
    assert_eq!(retirement.owner(), &identity.record);
    let canonical = retirement.source().clone();
    assert_eq!(canonical, expected_retirement);
    assert!(canonical.terminal.is_some());
    let confirmed = retirement.confirmed_session().unwrap().to_owned();
    assert_eq!(
        canonical.launch.session_id.as_deref(),
        Some(confirmed.as_str())
    );
    let ServerResponse::ChatResumePrepared { session } = process_inner(
        &successor,
        0,
        ClientRequest::ChatPrepareResume {
            source: canonical.clone(),
        },
    )
    .expect("ordinary hosted Close must prove paired cleanup before disk resume") else {
        panic!("expected exact disk-resume preparation");
    };
    assert_ne!(session.id, canonical.id);
    assert_eq!(session.launch, canonical.launch);
    assert!(session.terminal.is_none());
    assert!(successor.lock().unwrap().chats.is_empty());
    assert_eq!(
        fs::read_to_string(root.join("prompts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    drop(lease);
}

// Failure-only inspection of the four process incarnations admitted by this
// fixture. No discovery, RPC, signal, wait, account read or ownership mutation.
fn close_process_diagnostic(
    role: &str,
    expected: &crate::daemon::holder_registry::Process,
    custody_contract: &str,
) -> serde_json::Value {
    use std::io::Read;
    let observed = fs::File::open(format!("/proc/{}/stat", expected.pid))
        .and_then(|file| {
            let mut bytes = Vec::new();
            file.take(4096).read_to_end(&mut bytes)?;
            Ok(bytes)
        })
        .map(|bytes| {
            let text = String::from_utf8_lossy(&bytes);
            let fields = text
                .rsplit_once(')')
                .map(|(_, tail)| tail.split_whitespace().collect::<Vec<_>>())
                .unwrap_or_default();
            let start =
                crate::model::agent_recovery::process_identity(&bytes).map(|(_, start)| start);
            serde_json::json!({
                "state": fields.first().copied(),
                "parent_pid": fields.get(1).and_then(|value| value.parse::<i32>().ok()),
                "observed_start": start,
                "matches_admitted_start": start == Some(expected.start),
            })
        })
        .unwrap_or_else(|error| serde_json::json!({"read_error": error.to_string()}));
    serde_json::json!({
        "role": role,
        "admitted_pid": expected.pid,
        "admitted_start": expected.start,
        "observed_stat": observed,
        "source_custody_contract_not_a_live_child_handle_observation": custody_contract,
    })
}

fn close_owner_diagnostic(
    native: &crate::daemon::holder_registry::Record,
    paired: &crate::daemon::holder_registry::Record,
) -> String {
    serde_json::json!({
        "fixture_pid": std::process::id(),
        "scope": "One bounded stat read per admitted role after the unchanged close deadline; no RPC, signal, wait or scan. Missing or mismatched identities are reported without reuse as authority.",
        "roles": [
            close_process_diagnostic("native helper", &native.holder,
                "The original helper Child was assigned to the cagents-actor-owner wait thread in this fixture process."),
            close_process_diagnostic("native provider", &native.root,
                "The retained helper runtime owns the provider Child."),
            close_process_diagnostic("paired holder", &paired.holder,
                "This fixture process spawned the original terminal Child, then detached its Holder. The adopted Holder has no original Child; this describes source custody, not a newly observed wait handle."),
            close_process_diagnostic("paired root", &paired.root,
                "The paired holder owns its PTY root Child; successful close receipt requires that exact root reaped."),
        ],
    }).to_string()
}

#[cfg(target_os = "linux")]
fn sigkill_retirement_diagnostic(
    identity: &chat::runtime::ActorIdentity,
    proof: &HostSessionProof,
) -> String {
    let error_category = |mut error: String| {
        if error.len() > 512 {
            let mut end = 512;
            while !error.is_char_boundary(end) {
                end -= 1;
            }
            error.truncate(end);
        }
        serde_json::json!({ "kind": "Err", "error": error })
    };
    // Existing typed read-only evidence readers: no hydration, helper RPC,
    // refresh, retry, ACK or change to retirement authority.
    let retired = match Handle::retired_actor_receipt(&identity.record, proof) {
        Ok(Some(_)) => serde_json::json!({ "kind": "Some" }),
        Ok(None) => serde_json::json!({ "kind": "None" }),
        Err(error) => error_category(error),
    };
    let pending = match crate::daemon::holder_registry::retirement_pending(&identity.record) {
        Ok(value) => serde_json::json!({ "kind": "Ok", "pending": value }),
        Err(error) => error_category(error.to_string()),
    };
    serde_json::json!({
        "successor_pid": std::process::id(),
        "successor_parent_pid": unsafe { libc::getppid() },
        "scope": "Failure-only bounded exact-role observations after owning Close returned its original error; existing deadlines are unchanged. No RPC, signal, wait, retry, scan or raw receipt contents. These categories grant no cleanup authority and cannot distinguish every None cause.",
        "typed_retired_receipt": retired,
        "diagnostic_only_discovery_retirement_pending": pending,
        "roles": [
            close_process_diagnostic("native helper", &identity.record.holder,
                "The original helper Child and cagents-actor-owner wait thread belonged to the killed source process. This successor has no original Child; the observed parent is reported separately."),
            close_process_diagnostic("native provider", &identity.record.root,
                "The retained helper owns the provider Child and its descendant reaping; observed state and parent are separate evidence."),
        ],
    }).to_string()
}

fn wait_until(mut condition: impl FnMut() -> bool, reason: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !condition() {
        assert!(Instant::now() < deadline, "{reason}");
        thread::sleep(Duration::from_millis(20));
    }
}

// Capture only cached metadata and bounded private fixture files. In particular,
// a timeout must not initiate an RPC or read transcript/prompt contents.
fn slow_turn_diagnostic(root: &Path, handle: &Handle) -> String {
    use std::io::Read;
    let state = handle.attachment_snapshot();
    let pending = handle.pending_retained_inputs();
    let read = |name: &str, limit: u64| {
        fs::File::open(root.join(name))
            .and_then(|file| {
                let mut bytes = Vec::new();
                file.take(limit).read_to_end(&mut bytes)?;
                Ok(bytes)
            })
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    };
    let count = |name: &str| read(name, 4096).map(|text| text.lines().count());
    let error = state
        .error
        .as_deref()
        .map(|text| &text[..text.floor_char_boundary(2048)]);
    format!(
        "cached actor: generation={} ready={} busy={} waiting={} exited={} requests={} failure={error:?}; pending input count={} first sequences={:?}; prompts(lines, first 4096 bytes)={:?}; produced(lines, first 4096 bytes)={:?}; provider trace(first 8192 bytes)={:?}",
        state.generation,
        state.ready,
        state.busy,
        state.waiting,
        state.exited,
        state.requests.len(),
        pending.len(),
        pending
            .iter()
            .take(16)
            .map(|input| input.sequence)
            .collect::<Vec<_>>(),
        count("prompts"),
        count("produced"),
        read("provider-trace.jsonl", 8192),
    )
}

// Failure-only typed reads: do not acknowledge, adopt, refresh the registry,
// or otherwise substitute for the product's independent outcome broker.
fn running_commit_diagnostic(
    root: &Path,
    host: &SharedHost,
    handle: &Handle,
    registry: &super::super::agent_execution::SharedRegistry,
    identity: &chat::runtime::ActorIdentity,
    run: crate::model::RunId,
    proof: &HostSessionProof,
) -> String {
    let bounded_error = |error: String| error[..error.floor_char_boundary(512)].to_owned();
    let (state, cursor) = {
        let registry = registry.lock().unwrap();
        (
            registry
                .agent_run(run)
                .map(|run| run.state)
                .map_err(&bounded_error),
            registry
                .native_actor_cursor_for_test(identity.instance)
                .map_err(&bounded_error),
        )
    };
    let expected_source = host
        .lock()
        .unwrap()
        .chats
        .get(&identity.record.terminal)
        .map(|record| record.session());
    let source = expected_source.map(|source| {
        (
            source.id,
            source.launch.session_id,
            source.proof.as_ref() == Some(proof),
        )
    });
    // The absolute probe deadline has expired. Never create a new RPC budget
    // here: helper journal/source/inspection/adoption evidence stays unobserved.
    format!(
        "run={run} state={state:?} cursor={cursor:?}; cached HOST source(id, session, proof matches fixture)={source:?}; helper ACK/latest/source/inspection/adoption=unobserved (deadline exhausted; no RPC); {}",
        slow_turn_diagnostic(root, handle),
    )
}

fn assert_retained_copy_sources(handle: &Handle, snapshot: &chat::Snapshot, prompt: &str) {
    let users = snapshot
        .items
        .iter()
        .filter(|item| item.role == chat::Role::User)
        .collect::<Vec<_>>();
    assert_eq!(
        users.len(),
        1,
        "one prompt and its echo must remain one row"
    );
    assert!(
        matches!(&users[0].content, chat::ItemContent::Text { text, .. } if text == prompt),
        "retained attachment must preserve the original prompt exactly"
    );
    assert_eq!(
        snapshot.items.len(),
        snapshot.text_copy_sources.conversation.len()
    );
    let mut checked = 0;
    for (item, source) in snapshot
        .items
        .iter()
        .zip(&snapshot.text_copy_sources.conversation)
    {
        let chat::ItemContent::Text { text: visible, .. } = &item.content else {
            continue;
        };
        let source = source
            .as_ref()
            .expect("retained helper must preserve logical text Copy");
        let mut copied = String::new();
        loop {
            let page = handle.text_copy(source, copied.len() as u64).unwrap();
            assert_eq!(&page.source, source);
            assert_eq!(page.offset, copied.len() as u64);
            assert!(!page.text.is_empty() || page.done);
            copied.push_str(&page.text);
            if page.done {
                break;
            }
        }
        assert_eq!(copied.len() as u64, source.bytes);
        assert!(copied.contains(visible.as_str()));
        checked += 1;
    }
    assert!(
        checked >= 40,
        "all actual streamed frames must remain copyable"
    );
}

fn wait_until_with_diagnostic(
    condition: impl FnMut() -> bool,
    reason: &str,
    diagnostic: impl FnOnce() -> String,
) {
    wait_until_before_with_diagnostic(
        Instant::now() + Duration::from_secs(15),
        condition,
        reason,
        diagnostic,
    );
}

fn wait_until_before_with_diagnostic(
    deadline: Instant,
    mut condition: impl FnMut() -> bool,
    reason: &str,
    diagnostic: impl FnOnce() -> String,
) {
    loop {
        if Instant::now() >= deadline {
            panic!("{reason}: {}", diagnostic());
        }
        let satisfied = condition();
        if Instant::now() >= deadline {
            panic!("{reason}: {}", diagnostic());
        }
        if satisfied {
            return;
        }
        thread::sleep(
            Duration::from_millis(20).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

pub(in crate::host) fn install_provider(path: &Path) {
    fs::write(path, r#"#!/usr/bin/python3
import json, os, pathlib, signal, sys, time
scriptroot=pathlib.Path(__file__).resolve().parent.parent
tracepath=scriptroot/'provider-trace.jsonl'
def trace(value):
    # Fixed allowlist below; never record prompt bodies, argv, or the environment.
    data=(json.dumps(value,ensure_ascii=True)[:2047]+'\n').encode()
    try:
        with tracepath.open('ab') as log:
            if log.tell()+len(data)<=8192: log.write(data)
    except OSError:
        pass  # Diagnostic I/O must not change the provider's protocol behavior.
trace({'event':'bootstrap','HOME':os.environ.get('HOME'),'CLAUDE_CONFIG_DIR':os.environ.get('CLAUDE_CONFIG_DIR'),'cwd':os.getcwd(),'scriptroot':str(scriptroot)})
root=pathlib.Path(os.environ['HOME']).parent
if (pathlib.Path(os.environ.get('CLAUDE_CONFIG_DIR') or '/nonexistent')/'refuse-start').exists(): sys.exit(4)
trace({'event':'marker-root','markerroot':str(root)})
resumed=next((arg.split('=',1)[1] for arg in sys.argv[1:] if arg.startswith('--resume=')), None)
session=resumed or next((arg.split('=',1)[1] for arg in sys.argv[1:] if arg.startswith('--session-id=')), 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa')
with (root/'launches').open('a') as log: log.write((resumed or 'new')+'\n')
history=None
if (root/'persist-history').exists():
    # Claude's own record of the conversation, which a resumed start reads.
    project=''.join(c if c.isascii() and c.isalnum() else '-' for c in os.getcwd())
    history=pathlib.Path(os.environ['CLAUDE_CONFIG_DIR'])/'projects'/project/(session+'.jsonl')
    history.parent.mkdir(parents=True,exist_ok=True)
records=[json.loads(line) for line in history.read_text().splitlines()] if history is not None and history.exists() else []
def record_history(value):
    record=dict(value,uuid=f'history-{len(records)}',sessionId=session,parentUuid=records[-1]['uuid'] if records else None)
    records.append(record)
    with history.open('a') as log: log.write(json.dumps(record)+'\n')
def send(value):
    print(json.dumps(value),flush=True)
    if history is not None and value.get('type') in ('user','assistant','result'):
        record_history(value)
def finish_history_on_close():
    marker=root/'fail-handoff-on-shutdown'
    if not marker.is_file():
        return False
    # The actor closes stdin and signals the process group. Either can arrive first.
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    marker.unlink()
    original=pathlib.Path(os.environ['CLAUDE_CONFIG_DIR'])
    destination=root/'home'/'alternate-claude'/history.relative_to(original)
    record_history({'type':'system','subtype':'fixture_shutdown'})
    destination.write_text('{"fixture_conflict":true}\n')
    return True
def on_shutdown(_signal, _frame):
    if finish_history_on_close() or (root/'detached-work-pid').exists():
        sys.exit(0)
    signal.signal(signal.SIGTERM, signal.SIG_DFL)
    os.kill(os.getpid(), signal.SIGTERM)
signal.signal(signal.SIGTERM, on_shutdown)
# The settings of the launch, by the last option as Claude Code reads them: JSON or a file.
given=[value for flag,value in zip(sys.argv,sys.argv[1:]) if flag=='--settings'][-1:]
flags=json.loads(given[0] if given[0].lstrip().startswith('{') else pathlib.Path(given[0]).read_text()) if given else {}
def control(request):
    if request.get('subtype')=='apply_flag_settings':
        # Each replaces the one of its name whole.
        flags.update(request['settings'])
        if 'permissions' in request['settings']:
            with (root/'applied-permissions').open('a') as log: log.write(json.dumps(request['settings']['permissions'])+'\n')
    elif request.get('subtype')=='get_settings':
        return {'effective':flags,'sources':[{'source':'flagSettings','settings':flags}]}
    elif request.get('subtype')=='initialize' and (root/'models.json').exists():
        return {'models':json.loads((root/'models.json').read_text())}
    return {}
for line in sys.stdin:
    frame=json.loads(line)
    request=frame.get('request')
    trace({'event':'input','type':str(frame.get('type'))[:96],'subtype':str(request.get('subtype') if isinstance(request,dict) else None)[:96],'uuid':str(frame.get('uuid'))[:96]})
    if frame.get('type')=='control_request' and request.get('subtype')=='set_permission_mode' and (root/'refuse-mode').exists():
        send({'type':'control_response','response':{'subtype':'error','request_id':frame['request_id'],'error':'not now'}})
        (root/'mode-refused').write_text('refused')
    elif frame.get('type')=='control_request':
        send({'type':'control_response','response':{'subtype':'success','request_id':frame['request_id'],'response':control(request)}})
    elif frame.get('type')=='user':
        with (root/'prompts').open('a') as log: log.write('prompt\n')
        if (root/'leave-detached-work').exists():
            import subprocess
            (root/'leave-detached-work').unlink()
            work=subprocess.Popen(['/bin/sleep','1000'],start_new_session=True,
                stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
            (root/'detached-work-pid').write_text(str(work.pid))
        if (root/'leave-survivor').exists():
            import subprocess
            survivor=subprocess.Popen(['/bin/sleep','120'],stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL)
            (root/'survivor-pid').write_text(str(survivor.pid))
        received=frame['uuid']
        send({'type':'user','uuid':received,'session_id':session,'parent_tool_use_id':None,'message':frame['message']})
        if (root/'stop-on-prompt').exists():
            # The provider dies mid-turn, as under an out-of-memory kill. The
            # marker is consumed first, so a resumed provider answers normally.
            (root/'stop-on-prompt').unlink()
            message_id=f'stopping-{received}'
            send({'type':'assistant','uuid':message_id,'message':{'id':message_id,'role':'assistant','content':[{'type':'text','text':'STOPPING|'}]}})
            if (root/'stop-with-one-waiting').exists():
                # Claude Code takes one more message, and reports it queued.
                (root/'stop-with-one-waiting').unlink()
                send({'type':'system','subtype':'init','claude_code_version':'2.1.325','session_id':session})
                waiting=json.loads(sys.stdin.readline())['uuid']
                send({'type':'command_lifecycle','command_uuid':waiting,'state':'queued','session_id':session,'uuid':'lifecycle-'+waiting})
                # An ordinary crash. After a forced kill, below, cagents stops
                # what the provider left running, to give its memory back.
                os._exit(1)
            import signal
            os.kill(os.getpid(), signal.SIGKILL)
        send({'type':'command_lifecycle','command_uuid':received,'state':'started','session_id':session,'uuid':'lifecycle-'+received})
        # Claude Code launched with cagents' scheduling tools in place of
        # its own schedules through the daemon, which shows the chat its job.
        if (root/'schedule-before-owner-loss').is_file() and '--mcp-config' not in sys.argv:
            send({'type':'assistant','uuid':'schedule-'+received,'session_id':session,'message':{
                'id':'schedule-'+received,'role':'assistant','content':[
                    {'type':'tool_use','id':'toolu_retained_schedule','name':'CronCreate',
                     'input':{'cron':'*/10 * * * *','prompt':'Check the build','recurring':True}}]}})
            send({'type':'user','uuid':'scheduled-'+received,'session_id':session,'message':{
                'role':'user','content':[{'type':'tool_result','tool_use_id':'toolu_retained_schedule',
                    'content':'Scheduled recurring job aaaaaaaa (Every 10 minutes).'}]},
                'tool_use_result':{'id':'aaaaaaaa','humanSchedule':'Every 10 minutes',
                                   'recurring':True,'durable':False}})
        for index in range(40):
            message_id=f'frame-{received}-{index}'
            send({'type':'assistant','uuid':message_id,'message':{'id':message_id,'role':'assistant','content':[{'type':'text','text':f'FRAME_{index:03}|'}]}})
            with (root/'produced').open('a') as log: log.write(str(index)+'\n')
            gate=root/'lease-third-frame-gate'
            if index==2 and gate.exists():
                deadline=time.monotonic()+45
                while gate.exists() and not (root/'lease-third-frame-release').exists():
                    if time.monotonic()>=deadline:
                        trace({'event':'third-frame-gate-timeout'})
                        raise RuntimeError('private fixture third-frame gate timed out')
                    time.sleep(0.02)
            time.sleep(0.04)
        level=root/'background-level'
        if level.exists():
            # Claude Code's live background tasks, which it reports when they change.
            send({'type':'system','subtype':'background_tasks_changed','uuid':'level-'+received,'session_id':session,'tasks':json.loads(level.read_text())})
            level.unlink()
        if (root/'fail-turn').exists():
            (root/'fail-turn').unlink()
            send({'type':'result','uuid':f'final-{received}','subtype':'error_during_execution','is_error':True,'result':'The fixture turn failed','session_id':session})
        elif (root/'without-turn-result').exists():
            send({'type':'system','subtype':'session_state_changed','state':'idle','session_id':session})
        else:
            send({'type':'result','uuid':f'final-{received}','subtype':'success','is_error':False,'session_id':session,'usage':{'input_tokens':7,'output_tokens':40}})
        (root/'provider-done').write_text('done')
        if (root/'output-after-turn').exists():
            # Adds to the transcript once the test removes the marker, starting no turn.
            def trail():
                while (root/'output-after-turn').exists(): time.sleep(0.02)
                for part in range(1,5):
                    send({'type':'system','subtype':'local_command_output','uuid':f'trailing-{part}','content':'Trailing output'})
                    time.sleep(0.1)
            import threading
            threading.Thread(target=trail,daemon=True).start()
finish_history_on_close()
"#).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

/// This boundary kills a separate host owner process with SIGKILL. Unlike a
/// lease-rotation-only fixture, no destructor or old proxy can help recovery.
// These types belong only to the two SIGKILL fixtures. In particular, the
// ordinary libtest process never changes its process-wide subreaper setting.
#[cfg(target_os = "linux")]
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct SigkillCase {
    id: uuid::Uuid,
    selected_test: String,
    semantic_held: bool,
    deadline_ns: u64,
}
#[cfg(target_os = "linux")]
impl SigkillCase {
    const CLEANUP_NS: u64 = 30_000_000_000;
    fn now_ns() -> u64 {
        let mut value: libc::timespec = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut value) },
            0
        );
        value.tv_sec as u64 * 1_000_000_000 + value.tv_nsec as u64
    }
    fn remaining(&self, cleanup: bool) -> Duration {
        Duration::from_nanos(
            self.deadline_ns
                .saturating_sub(Self::now_ns())
                .saturating_sub(if cleanup { 0 } else { Self::CLEANUP_NS }),
        )
    }
    fn wait(&self, maximum: Duration, mut condition: impl FnMut() -> bool, reason: &str) {
        self.wait_before(
            Instant::now() + maximum.min(self.remaining(false)),
            &mut condition,
            reason,
        );
    }
    fn wait_before(&self, deadline: Instant, mut condition: impl FnMut() -> bool, reason: &str) {
        let deadline = deadline.min(Instant::now() + self.remaining(false));
        loop {
            assert!(
                Instant::now() < deadline,
                "{reason}: shared SIGKILL fixture deadline"
            );
            if condition() {
                assert!(
                    Instant::now() < deadline,
                    "{reason}: shared SIGKILL fixture deadline"
                );
                return;
            }
            thread::sleep(
                Duration::from_millis(10).min(deadline.saturating_duration_since(Instant::now())),
            );
        }
    }
}

#[cfg(target_os = "linux")]
fn sigkill_read<T: serde::de::DeserializeOwned>(path: &Path) -> T {
    sigkill_try_read(path).unwrap()
}
#[cfg(target_os = "linux")]
fn sigkill_try_read<T: serde::de::DeserializeOwned>(path: &Path) -> std::io::Result<T> {
    use std::{io::Read, os::unix::fs::OpenOptionsExt};
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let mut bytes = Vec::new();
    file.take(128 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 128 * 1024 {
        return Err(std::io::Error::other("bounded SIGKILL fixture receipt"));
    }
    serde_json::from_slice(&bytes).map_err(std::io::Error::other)
}
#[cfg(target_os = "linux")]
fn sigkill_write(path: &Path, value: &impl serde::Serialize) {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let bytes = serde_json::to_vec(value).unwrap();
    assert!(bytes.len() <= 128 * 1024, "bounded SIGKILL fixture marker");
    let temporary = path.with_file_name(format!(".sigkill-marker-{}", uuid::Uuid::new_v4()));
    let result = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        // Publish complete bytes atomically while refusing an existing final
        // path. Pollers must never observe a half-written create_new marker.
        fs::hard_link(&temporary, path)
    })();
    let _ = fs::remove_file(&temporary);
    result.unwrap();
}
#[cfg(target_os = "linux")]
fn sigkill_output(path: &Path) -> String {
    use std::io::Read;
    let mut bytes = Vec::new();
    if let Ok(file) = fs::File::open(path) {
        file.take(1024 * 1024 + 1).read_to_end(&mut bytes).unwrap();
    }
    assert!(
        bytes.len() <= 1024 * 1024,
        "private fixture output exceeded 1 MiB"
    );
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(target_os = "linux")]
fn sigkill_child(root: &Path, role: &str, case: &SigkillCase) -> std::process::Command {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", &case.selected_test, "--nocapture"])
        .env_clear()
        .envs(crate::retained_fixture::owner_env())
        .env(
            "CAGENTS_TEST_RETAINED_ACTOR_HELPER",
            retained_helper_executable(),
        )
        .env("CAGENTS_RETAINED_HOST_PROCESS_ROLE", role)
        .env("CAGENTS_RETAINED_ACTOR_FIXTURE", "1")
        .env("CAGENTS_HOLDER_ROOT", root)
        .env("HOME", root.join("home"))
        .env("CLAUDE_CONFIG_DIR", root.join("home/.claude"))
        .env("XDG_RUNTIME_DIR", root.join("run"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", root.join("bin").display()),
        );
    command
}

#[cfg(target_os = "linux")]
struct SigkillChild {
    child: std::process::Child,
    case: SigkillCase,
    stdout: std::path::PathBuf,
    stderr: std::path::PathBuf,
}
#[cfg(target_os = "linux")]
impl SigkillChild {
    fn spawn(command: std::process::Command, root: &Path, role: &str, case: &SigkillCase) -> Self {
        Self::try_spawn(command, root, role, case).unwrap()
    }
    fn try_spawn(
        mut command: std::process::Command,
        root: &Path,
        role: &str,
        case: &SigkillCase,
    ) -> std::io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let stdout = root.join(format!("{role}.stdout"));
        let stderr = root.join(format!("{role}.stderr"));
        let output = |path: &Path| {
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)
        };
        let child = command
            .stdout(output(&stdout)?)
            .stderr(output(&stderr)?)
            .spawn()?;
        Ok(Self {
            child,
            case: case.clone(),
            stdout,
            stderr,
        })
    }
    fn poll(&mut self) -> Option<std::process::ExitStatus> {
        for path in [&self.stdout, &self.stderr] {
            assert!(
                fs::metadata(path).unwrap().len() <= 1024 * 1024,
                "bounded private fixture output"
            );
        }
        self.child.try_wait().unwrap()
    }
    fn stop(&mut self) {
        if self.child.try_wait().ok().flatten().is_some() {
            return;
        }
        // This Child still owns its wait status; it cannot name a reused PID.
        let _ = self.child.kill();
        while !self.case.remaining(true).is_zero() {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        eprintln!(
            "exact fixture Child {} did not settle before cleanup deadline",
            self.child.id()
        );
    }
}
#[cfg(target_os = "linux")]
impl Drop for SigkillChild {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(target_os = "linux")]
struct SigkillProcess {
    identity: crate::daemon::holder_registry::Process,
    pidfd: std::os::fd::OwnedFd,
    collected: bool,
}
#[cfg(target_os = "linux")]
impl SigkillProcess {
    fn capture(identity: &crate::daemon::holder_registry::Process) -> Self {
        Self::try_capture(identity).unwrap()
    }
    fn try_capture(identity: &crate::daemon::holder_registry::Process) -> std::io::Result<Self> {
        use std::os::fd::FromRawFd;
        if identity.pid <= 0 || identity.start == 0 || !identity.is_current() {
            return Err(std::io::Error::other(
                "fixture process is no longer the admitted incarnation",
            ));
        }
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, identity.pid, 0) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let pidfd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as i32) };
        if !identity.is_current() {
            return Err(std::io::Error::other(
                "fixture process changed while opening pidfd",
            ));
        }
        Ok(Self {
            identity: identity.clone(),
            pidfd,
            collected: false,
        })
    }
    fn parent(&self) -> Option<i32> {
        use std::io::Read;
        let file = fs::File::open(format!("/proc/{}/stat", self.identity.pid)).ok()?;
        let mut bytes = Vec::new();
        file.take(4096).read_to_end(&mut bytes).ok()?;
        let (_, start) = crate::model::agent_recovery::process_identity(&bytes)?;
        if start != self.identity.start {
            return None;
        }
        let text = std::str::from_utf8(&bytes).ok()?;
        text.rsplit_once(')')?
            .1
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    }
    fn exited(&self) -> bool {
        use std::os::fd::AsRawFd;
        let mut descriptor = libc::pollfd {
            fd: self.pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert!(unsafe { libc::poll(&mut descriptor, 1, 0) } >= 0);
        descriptor.revents & libc::POLLIN != 0
    }
    fn reap(&mut self) -> Option<i32> {
        if self.collected {
            return None;
        }
        assert_eq!(
            self.parent(),
            Some(std::process::id() as i32),
            "exact admitted process did not reparent to the dedicated coordinator"
        );
        let mut status = 0;
        let result = unsafe { libc::waitpid(self.identity.pid, &mut status, libc::WNOHANG) };
        assert!(
            result >= 0,
            "exact wait custody lost (including ECHILD): {}",
            std::io::Error::last_os_error()
        );
        if result == 0 {
            return None;
        }
        assert_eq!(result, self.identity.pid);
        self.collected = true;
        assert!(
            !self.identity.is_current(),
            "collected exact process is still current"
        );
        Some(status)
    }
    fn kill(&self) {
        use std::os::fd::AsRawFd;
        if self.collected {
            return;
        }
        // A captured pidfd, never a numeric lookup, grants this cleanup signal.
        let _ = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.pidfd.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
    }
    fn cleanup_reap(&mut self) {
        if !self.collected && self.parent() == Some(std::process::id() as i32) {
            let mut status = 0;
            let result = unsafe { libc::waitpid(self.identity.pid, &mut status, libc::WNOHANG) };
            if result == self.identity.pid {
                self.collected = true;
            } else if result < 0 {
                eprintln!(
                    "exact cleanup wait failed: {}",
                    std::io::Error::last_os_error()
                );
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct SigkillMarker {
    case: uuid::Uuid,
    selected_test: String,
    helper: crate::daemon::holder_registry::Process,
    provider: crate::daemon::holder_registry::Process,
}
#[cfg(target_os = "linux")]
impl SigkillMarker {
    fn for_actor(case: &SigkillCase, identity: &chat::runtime::ActorIdentity) -> Self {
        Self {
            case: case.id,
            selected_test: case.selected_test.clone(),
            helper: identity.record.holder.clone(),
            provider: identity.record.root.clone(),
        }
    }
    fn verify(&self, case: &SigkillCase, identity: &chat::runtime::ActorIdentity) {
        assert_eq!(self.case, case.id);
        assert_eq!(self.selected_test, case.selected_test);
        assert_eq!(self.helper, identity.record.holder);
        assert_eq!(self.provider, identity.record.root);
    }
}

#[cfg(target_os = "linux")]
#[derive(serde::Serialize, serde::Deserialize)]
struct SigkillAdmission {
    case: uuid::Uuid,
    selected_test: String,
    coordinator: crate::daemon::holder_registry::Process,
}

#[cfg(target_os = "linux")]
#[derive(serde::Serialize, serde::Deserialize)]
struct SigkillReceipt {
    case: uuid::Uuid,
    identity: chat::runtime::ActorIdentity,
    agent: crate::model::AgentId,
    run: crate::model::RunId,
    session: TerminalId,
}
#[cfg(target_os = "linux")]
struct SigkillStartupGuard(Option<Handle>);
#[cfg(target_os = "linux")]
impl Drop for SigkillStartupGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take()
            && let Err(error) = handle.close().and_then(|()| handle.finish_retained_close())
        {
            eprintln!("exact startup actor cleanup was not proved: {error}");
        }
    }
}

// Drop order is explicit: stop original source/successor Children before any
// private cleanup lease, then signal/reap only the captured helper/provider.
#[cfg(target_os = "linux")]
struct SigkillCoordinator {
    case: SigkillCase,
    root: std::path::PathBuf,
    source: SigkillChild,
    successor: Option<SigkillChild>,
    helper: Option<SigkillProcess>,
    provider: Option<SigkillProcess>,
    successful: bool,
}
#[cfg(target_os = "linux")]
impl Drop for SigkillCoordinator {
    fn drop(&mut self) {
        if self.successful {
            return;
        }
        if let Some(successor) = &mut self.successor {
            successor.stop();
        }
        self.source.stop();
        let receipt = sigkill_try_read::<SigkillReceipt>(&self.root.join("owner-receipt.json"))
            .ok()
            .filter(|receipt| receipt.case == self.case.id);
        if let Some(receipt) = &receipt {
            // A capture failure must not disable exact record cleanup. These
            // identities come from the same complete typed private receipt.
            if self.helper.is_none() {
                self.helper = SigkillProcess::try_capture(&receipt.identity.record.holder).ok();
            }
            if self.provider.is_none() {
                self.provider = SigkillProcess::try_capture(&receipt.identity.record.root).ok();
            }
        } else {
            // A hard kill before any completed handoff cannot manufacture
            // unknown process identities. This is a failed/uncertain case;
            // the already-owned outer supervisor must contain the family and
            // reach ECHILD before releasing its slot, never accept this path.
            eprintln!(
                "SIGKILL fixture failed before typed actor handoff; cleanup is uncertain, outer family containment required"
            );
        }
        if receipt.is_some() && !self.case.remaining(true).is_zero() {
            match SigkillChild::try_spawn(
                sigkill_child(&self.root, "cleanup", &self.case),
                &self.root,
                "cleanup",
                &self.case,
            ) {
                Ok(mut cleanup) => {
                    let deadline =
                        Instant::now() + Duration::from_secs(10).min(self.case.remaining(true));
                    while Instant::now() < deadline {
                        let oversized =
                            [&cleanup.stdout, &cleanup.stderr].into_iter().any(|path| {
                                fs::metadata(path)
                                    .map_or(true, |metadata| metadata.len() > 1024 * 1024)
                            });
                        if oversized || cleanup.child.try_wait().ok().flatten().is_some() {
                            break;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    cleanup.stop();
                }
                Err(error) => eprintln!("private cleanup Child could not start: {error}"),
            }
        }
        // No waitpid(-1): provider may become this coordinator's child only if
        // its original helper dies on a failed path. Retain that exact custody.
        if let Some(provider) = &self.provider {
            provider.kill();
        }
        if let Some(helper) = &self.helper {
            helper.kill();
        }
        while !self.case.remaining(true).is_zero() {
            let mut pending = false;
            for process in [&mut self.helper, &mut self.provider].into_iter().flatten() {
                process.cleanup_reap();
                pending |= process.identity.is_current();
            }
            if !pending {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        for process in [&self.helper, &self.provider].into_iter().flatten() {
            if process.identity.is_current() {
                eprintln!(
                    "exact fixture owner remains after bounded cleanup: {:?}",
                    process.identity
                );
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn slow_turn_survives_sigkill_of_the_host_owner_process() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    sigkill_host_fixture(false);
}

#[cfg(target_os = "linux")]
#[test]
fn semantic_retirement_precedes_original_parent_wait_after_host_sigkill() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    sigkill_host_fixture(true);
}

#[cfg(target_os = "linux")]
fn sigkill_host_fixture(semantic_held: bool) {
    let _helper_executable = retained_helper_executable();
    const ROLE: &str = "CAGENTS_RETAINED_HOST_PROCESS_ROLE";
    // Installed retained helpers report semantic closure. Exit 73 proves
    // cleanup only for a helper that never installed.
    const SEMANTIC_CLOSURE_EXIT: i32 = 74;
    if std::env::var_os(ROLE).is_none() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let root = directory.path();
        for path in [
            "home/.claude",
            "run",
            "data",
            "config",
            "cache",
            "bin",
            "project",
        ] {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        install_provider(&root.join("bin/claude"));
        fs::write(root.join("schedule-before-owner-loss"), "").unwrap();
        let case = SigkillCase {
            id: uuid::Uuid::new_v4(),
            selected_test: thread::current().name().unwrap().to_owned(),
            semantic_held,
            deadline_ns: SigkillCase::now_ns() + 150_000_000_000,
        };
        sigkill_write(&root.join("sigkill-case.json"), &case);
        // Reexec first: PR_SET_CHILD_SUBREAPER is process-wide and must never
        // affect unrelated tests running beside this parent in libtest.
        let mut coordinator = SigkillChild::spawn(
            sigkill_child(root, "coordinator", &case),
            root,
            "coordinator",
            &case,
        );
        let status = loop {
            if let Some(status) = coordinator.poll() {
                break status;
            }
            assert!(
                !case.remaining(true).is_zero(),
                "dedicated SIGKILL coordinator exceeded shared budget"
            );
            thread::sleep(Duration::from_millis(10));
        };
        assert!(
            status.success(),
            "dedicated SIGKILL coordinator failed:\n{}\n{}",
            sigkill_output(&coordinator.stdout),
            sigkill_output(&coordinator.stderr)
        );
        return;
    }
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_HOLDER_ROOT").unwrap());
    let case: SigkillCase = sigkill_read(&root.join("sigkill-case.json"));
    assert_eq!(case.selected_test, thread::current().name().unwrap());
    assert_eq!(case.semantic_held, semantic_held);
    let role = std::env::var(ROLE).unwrap();
    if role == "coordinator" {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
            0
        );
        sigkill_write(
            &root.join("coordinator-admission.json"),
            &SigkillAdmission {
                case: case.id,
                selected_test: case.selected_test.clone(),
                coordinator: crate::daemon::holder_registry::Process::read(
                    std::process::id() as i32
                )
                .unwrap(),
            },
        );
        let source_ready_deadline =
            Instant::now() + Duration::from_secs(20).min(case.remaining(false));
        let source = SigkillChild::spawn(
            sigkill_child(&root, "source", &case),
            &root,
            "source",
            &case,
        );
        let mut coordinator = SigkillCoordinator {
            case: case.clone(),
            root: root.clone(),
            source,
            successor: None,
            helper: None,
            provider: None,
            successful: false,
        };
        case.wait_before(
            source_ready_deadline,
            || {
                assert!(
                    coordinator.source.poll().is_none(),
                    "source host exited before its exact receipt: {}",
                    sigkill_output(&coordinator.source.stderr)
                );
                root.join("owner-receipt.json").exists()
            },
            "source host never published its exact receipt",
        );
        let receipt: SigkillReceipt = sigkill_read(&root.join("owner-receipt.json"));
        assert_eq!(receipt.case, case.id);
        coordinator.helper = Some(SigkillProcess::capture(&receipt.identity.record.holder));
        coordinator.provider = Some(SigkillProcess::capture(&receipt.identity.record.root));
        sigkill_write(
            &root.join("actor-custody.json"),
            &SigkillMarker::for_actor(&case, &receipt.identity),
        );
        case.wait_before(
            source_ready_deadline,
            || {
                assert!(
                    coordinator.source.poll().is_none(),
                    "source host failed before the provider began: {}",
                    sigkill_output(&coordinator.source.stderr)
                );
                root.join("source-ready.json").exists()
            },
            "provider never began before source SIGKILL",
        );
        let ready: SigkillMarker = sigkill_read(&root.join("source-ready.json"));
        ready.verify(&case, &receipt.identity);
        let source_identity =
            crate::daemon::holder_registry::Process::read(coordinator.source.child.id() as i32)
                .unwrap();
        coordinator.source.child.kill().unwrap();
        let killed = loop {
            if let Some(status) = coordinator.source.poll() {
                break status;
            }
            assert!(
                !case.remaining(false).is_zero(),
                "source SIGKILL wait exceeded shared budget"
            );
            thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(killed.signal(), Some(libc::SIGKILL));
        assert!(
            !source_identity.is_current(),
            "exact source must actually be killed and collected"
        );
        case.wait(
            Duration::from_secs(15),
            || coordinator.helper.as_ref().unwrap().parent() == Some(std::process::id() as i32),
            "exact helper did not reparent to the dedicated coordinator",
        );
        case.wait(
            Duration::from_secs(15),
            || root.join("provider-done").exists(),
            "provider did not finish while no host owner existed",
        );
        coordinator.successor = Some(SigkillChild::spawn(
            sigkill_child(&root, "successor", &case),
            &root,
            "successor",
            &case,
        ));
        let mut helper_collected = false;
        let status = loop {
            assert!(
                !case.remaining(false).is_zero(),
                "successor exceeded shared SIGKILL budget"
            );
            let release = if case.semantic_held {
                if root.join("semantic-retirement.json").exists() {
                    let marker: SigkillMarker =
                        sigkill_read(&root.join("semantic-retirement.json"));
                    marker.verify(&case, &receipt.identity);
                    true
                } else {
                    false
                }
            } else {
                true
            };
            let helper = coordinator.helper.as_mut().unwrap();
            if !helper_collected
                && release
                && helper.exited()
                && let Some(status) = helper.reap()
            {
                assert!(libc::WIFEXITED(status));
                assert_eq!(
                    libc::WEXITSTATUS(status),
                    SEMANTIC_CLOSURE_EXIT,
                    "the installed retained helper must report semantic closure"
                );
                helper_collected = true;
                sigkill_write(
                    &root.join("helper-reaped.json"),
                    &SigkillMarker::for_actor(&case, &receipt.identity),
                );
            }
            if let Some(status) = coordinator.successor.as_mut().unwrap().poll() {
                break status;
            }
            thread::sleep(Duration::from_millis(10));
        };
        let successor = coordinator.successor.as_ref().unwrap();
        assert!(
            status.success(),
            "successor failed (coordinator_pid={}, source_pid={}):\n{}\n{}",
            std::process::id(),
            coordinator.source.child.id(),
            sigkill_output(&successor.stdout),
            sigkill_output(&successor.stderr)
        );
        assert!(
            helper_collected,
            "successor cannot pass without exact original-parent collection"
        );
        assert!(
            receipt.identity.record.holder.reaped() && !receipt.identity.record.root.is_current()
        );
        coordinator.successful = true;
        return;
    }
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("sigkill-host-fixture"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new(&role),
    };
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    if role == "cleanup" {
        let receipt: SigkillReceipt = sigkill_read(&root.join("owner-receipt.json"));
        assert_eq!(receipt.case, case.id);
        // Only the exact actor already captured in this fresh case. Failure
        // signals and adopted waits remain with the coordinator's pidfds.
        if let Ok(inspection) = Handle::inspect_remote(&receipt.identity.record, proof.clone())
            && let Ok(handle) =
                Handle::adopt_remote(&receipt.identity.record, inspection.source, proof, |_| {})
        {
            let _ = handle.close();
            let _ = handle.finish_retained_close();
        }
        return;
    }
    let path = root.join("registry.sqlite3");
    let mut registry = super::super::model::Registry::at(&path).unwrap();
    let accepted = if role == "source" {
        registry
            .apply(&ModelEdit::OpenProject {
                repository: root.join("project"),
                name: "Killed host fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        Some(
            registry
                .submit_agent(
                    &Origin::User,
                    &Submit {
                        name: None,
                        destination: Destination::New(Spec {
                            provider: Provider::Claude,
                            account: Some(crate::account::Account::system(Provider::Claude).id()),
                            target: ExecutionTarget {
                                repository: root.join("project"),
                                directory: root.join("project"),
                                placement: None,
                            },
                            surface: Surface::Chat,
                            model: None,
                            permission_mode: None,
                            reasoning_effort: None,
                        }),
                        prompt: "One exact killed-host turn".into(),
                        idempotency_key: "one-killed-host-turn".into(),
                    },
                    1,
                )
                .unwrap(),
        )
    } else {
        None
    };
    let mut state = HostState::new(proof);
    state.install_model(registry);
    let host = Arc::new(HostLock::new(state));
    let _notifications = super::super::notifications::Broker::start(
        &host,
        crate::notifications::Application::Cagents,
    )
    .unwrap();
    host.services()
        .set_notifications(Some(_notifications.handle()));
    if let Some(accepted) = accepted {
        let session = chat::fresh_session(
            Provider::Claude,
            TerminalId::new(),
            root.join("project"),
            &crate::account::Account::system(Provider::Claude),
        )
        .unwrap();
        let id = session.id;
        start_execution(
            &host,
            0,
            session,
            Arc::new(chat::protocol::ExecutionContext::capture(&root.join("project")).unwrap()),
        )
        .unwrap();
        let (source, handle) = {
            let state = host.lock().unwrap();
            (state.chats[&id].session(), state.chats[&id].handle())
        };
        let mut startup = SigkillStartupGuard(Some(handle.clone()));
        let receipt = SigkillReceipt {
            case: case.id,
            identity: handle.actor_identity().unwrap(),
            agent: accepted.agent.id,
            run: accepted.run.id,
            session: id,
        };
        sigkill_write(&root.join("owner-receipt.json"), &receipt);
        case.wait(
            Duration::from_secs(15),
            || root.join("actor-custody.json").exists(),
            "coordinator did not acknowledge exact helper/provider custody",
        );
        let custody: SigkillMarker = sigkill_read(&root.join("actor-custody.json"));
        custody.verify(&case, &receipt.identity);
        startup.0 = None;
        super::super::agent_execution::registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .bind_agent(
                accepted.agent.id,
                None,
                crate::agent_execution::HostedSession::Chat(source),
            )
            .unwrap();
        // As agent execution does, wait for Claude's initialize reply first.
        super::super::agent_execution::await_provider_ready(&handle)
            .map_err(|(_, error)| error)
            .unwrap();
        handle
            .command_for_run(
                accepted.run.id,
                chat::Command::Prompt {
                    text: "One exact killed-host turn".into(),
                    attachments: Vec::new(),
                    mode: chat::PromptMode::Send,
                },
            )
            .unwrap();
        case.wait(
            Duration::from_secs(15),
            || {
                fs::read_to_string(root.join("produced"))
                    .unwrap_or_default()
                    .lines()
                    .count()
                    >= 3
            },
            "provider never began",
        );
        if handle.stops_schedule() {
            // What the daemon keeps for the conversation, as its schedules
            // service shows it once the provider's scheduling call lands.
            let now = chat::now_ms().unwrap();
            handle
                .command(chat::Command::ShowSchedule(chat::Schedule {
                    jobs: vec![chat::ScheduledJob {
                        id: "aaaaaaaa".into(),
                        cron: "*/10 * * * *".into(),
                        description: "Every 10 minutes".into(),
                        prompt: "Check the build".into(),
                        recurring: true,
                        durable: false,
                        next_at: Some(now + 600_000),
                        expires_at: Some(now + 3_600_000),
                        missed: false,
                    }],
                    wakeup: None,
                    ..Default::default()
                }))
                .unwrap();
        }
        case.wait(
            Duration::from_secs(15),
            || handle.schedule_pending_until().is_some(),
            "helper did not learn the schedule before its host died",
        );
        sigkill_write(
            &root.join("source-ready.json"),
            &SigkillMarker::for_actor(&case, &receipt.identity),
        );
        loop {
            thread::park();
        }
    }
    let receipt: SigkillReceipt = sigkill_read(&root.join("owner-receipt.json"));
    assert_eq!(receipt.case, case.id);
    assert!(
        receipt.identity.record.root.is_current(),
        "the original provider must survive the host SIGKILL"
    );
    restore_orphaned_native(&host, &[]).unwrap();
    let handle = host.lock().unwrap().chats[&receipt.session].handle();
    assert_eq!(handle.actor_identity(), Some(receipt.identity.clone()));
    let registry = super::super::agent_execution::registry(&host).unwrap();
    let retained = retained_actor::retained_runs(&host);
    registry
        .lock()
        .unwrap()
        .interrupt_unproven_agent_runs_except(2, &retained)
        .unwrap();
    case.wait(
        Duration::from_secs(15),
        || {
            registry
                .lock()
                .unwrap()
                .agent_run(receipt.run)
                .unwrap()
                .state
                == State::Succeeded
        },
        "exact retained result never committed",
    );
    let run = registry.lock().unwrap().agent_run(receipt.run).unwrap();
    handle.set_visible(true);
    case.wait(
        Duration::from_secs(15),
        || {
            handle
                .snapshot(None)
                .is_some_and(|snapshot| snapshot.items.len() >= 40)
        },
        "transcript did not hydrate after host SIGKILL",
    );
    let snapshot = handle.snapshot(None).unwrap();
    let [job] = snapshot.schedule.jobs.as_slice() else {
        panic!("the original helper must still report its scheduled job");
    };
    assert_eq!(job.id, "aaaaaaaa");
    assert!(!job.durable);
    let now = chat::now_ms().unwrap();
    assert!(
        handle
            .schedule_pending_until()
            .is_some_and(|until| until > now)
    );
    let retirement = handle.try_retire_idle_provider(
        snapshot.generation,
        crate::daemon::owned_children::DetachedWork::Stop,
    );
    assert!(
        matches!(retirement, Ok(false)),
        "idle retirement must keep the provider: {retirement:?}"
    );
    assert!(
        handle
            .try_stop_if_idle(
                snapshot.generation,
                crate::daemon::owned_children::DetachedWork::Stop
            )
            .is_err_and(|error| error.contains("scheduled work")),
        "making capacity must also keep the provider while its schedule is pending"
    );
    assert!(receipt.identity.record.root.is_current());
    assert_retained_copy_sources(&handle, &snapshot, "One exact killed-host turn");
    let text = snapshot
        .items
        .iter()
        .filter_map(|item| match &item.content {
            chat::ItemContent::Text {
                text,
                thinking: false,
                ..
            } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    for index in 0..40 {
        let marker = format!("FRAME_{index:03}|");
        assert_eq!(run.result.text.matches(&marker).count(), 1);
        assert_eq!(text.matches(&marker).count(), 1);
    }
    assert_eq!(
        fs::read_to_string(root.join("prompts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    let expected_retirement = case.semantic_held.then(|| {
        let proof = host.lock().unwrap().proof().clone();
        let inspection = Handle::inspect_remote(&receipt.identity.record, proof.clone()).unwrap();
        assert_eq!(inspection.identity, receipt.identity);
        (
            proof,
            inspection.source,
            handle.launch_account_scope().unwrap().clone(),
        )
    });
    super::super::agent_execution::process(
        &host,
        Authority::default(),
        crate::agent_execution::Operation::Close(receipt.agent),
    )
    .unwrap_or_else(|error| {
        let current_proof = host.lock().unwrap().proof().clone();
        panic!(
            "{error}; {}",
            sigkill_retirement_diagnostic(&receipt.identity, &current_proof)
        );
    });
    if let Some((proof, expected_source, expected_scope)) = expected_retirement {
        let retired = Handle::retired_actor_receipt(&receipt.identity.record, &proof)
            .unwrap()
            .expect("semantic retirement must be validated before parent wait");
        assert!(retired.installed);
        assert_eq!(retired.identity, receipt.identity);
        assert_eq!(retired.proof, proof);
        assert_eq!(retired.source, expected_source);
        assert_eq!(retired.launch_account_scope, Ok(expected_scope.clone()));
        assert!(
            !receipt.identity.record.root.is_current(),
            "retirement must prove original provider absence"
        );
        let admission: SigkillAdmission = sigkill_read(&root.join("coordinator-admission.json"));
        assert_eq!(admission.case, case.id);
        assert_eq!(admission.selected_test, case.selected_test);
        assert!(admission.coordinator.is_current());
        let witness = SigkillProcess::capture(&receipt.identity.record.holder);
        assert!(
            witness.exited(),
            "exact helper execution must have exited before semantic marker"
        );
        assert_eq!(witness.parent(), Some(admission.coordinator.pid));
        assert!(
            witness.identity.is_current(),
            "helper must still be uncollected by its original parent"
        );

        // Read the actual committed saved descriptor, rather than projecting a
        // UUID or refining an issued source by hand, then use the real public
        // disk-resume entry while its old helper still has parent wait custody.
        let retirement = registry
            .lock()
            .unwrap()
            .native_actor_retirement(receipt.identity.instance)
            .unwrap()
            .unwrap();
        assert_eq!(retirement.actor(), receipt.identity.instance);
        assert_eq!(retirement.owner(), &receipt.identity.record);
        assert_eq!(retirement.scope(), Ok(&expected_scope));
        assert_eq!(retirement.source(), &retired.source);
        let canonical = retirement.source().clone();
        let confirmed = retirement
            .confirmed_session()
            .expect("completed original turn confirms a conversation");
        assert_eq!(retired.confirmed_session.as_deref(), Some(confirmed));
        assert_eq!(canonical.launch.session_id.as_deref(), Some(confirmed));
        let trace_before = fs::read(root.join("provider-trace.jsonl")).unwrap();
        assert!(trace_before.len() <= 8192);
        let ServerResponse::ChatResumePrepared { session } = process_inner(
            &host,
            17,
            ClientRequest::ChatPrepareResume {
                source: canonical.clone(),
            },
        )
        .unwrap() else {
            panic!("real held-retirement disk resume did not return a prepared pane");
        };
        assert_ne!(session.id, canonical.id);
        assert_eq!(session.launch, canonical.launch);
        assert!(
            session.proof.is_none()
                && session.terminal.is_none()
                && session.owned_codex_listener.is_none()
        );
        assert_eq!(
            session.native_continuity,
            chat::NativeContinuity::ReconnectOnly
        );
        assert_eq!(
            registry
                .lock()
                .unwrap()
                .native_actor_retirement(receipt.identity.instance)
                .unwrap(),
            Some(retirement)
        );
        assert!(
            registry
                .lock()
                .unwrap()
                .agent(receipt.agent)
                .unwrap()
                .closed
        );
        assert_eq!(
            registry
                .lock()
                .unwrap()
                .agent_run(receipt.run)
                .unwrap()
                .state,
            State::Succeeded
        );
        assert!(!host.lock().unwrap().chats.contains_key(&receipt.session));
        assert_eq!(
            fs::read(root.join("provider-trace.jsonl")).unwrap(),
            trace_before
        );
        assert_eq!(
            fs::read_to_string(root.join("prompts"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        assert!(witness.identity.is_current() && witness.exited());
        assert!(!receipt.identity.record.root.is_current());
        sigkill_write(
            &root.join("semantic-retirement.json"),
            &SigkillMarker::for_actor(&case, &receipt.identity),
        );
        case.wait(
            Duration::from_secs(15),
            || root.join("helper-reaped.json").exists(),
            "original parent did not collect the exact helper after semantic retirement",
        );
        let marker: SigkillMarker = sigkill_read(&root.join("helper-reaped.json"));
        marker.verify(&case, &receipt.identity);
    }
    case.wait(
        Duration::from_secs(15),
        || {
            !receipt.identity.record.holder.is_current()
                && !receipt.identity.record.root.is_current()
        },
        "explicit close did not retire exact native owners",
    );
}

/// No prompt is written in this fixture: an initialized actor still lacks a
/// provider-confirmed thread while its exact ownership proof rotates.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn unnamed_actor_adopts_without_forging_pane_writer_authority_before_first_provider_result() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let _helper_executable = retained_helper_executable();
    const MODE: &str = "CAGENTS_UNNAMED_ACTOR_PERSISTENCE_TEST";
    if std::env::var_os(MODE).is_none() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        for path in [
            "home/.claude",
            "run",
            "data",
            "config",
            "cache",
            "bin",
            "project",
        ] {
            fs::create_dir_all(root.path().join(path)).unwrap();
        }
        let test = thread::current().name().unwrap().to_owned();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env_clear()
            .envs(crate::retained_fixture::owner_env())
            .env(
                "CAGENTS_TEST_RETAINED_ACTOR_HELPER",
                retained_helper_executable(),
            )
            .env(MODE, "1")
            .env("CAGENTS_RETAINED_ACTOR_FIXTURE", "1")
            .env("CAGENTS_HOLDER_ROOT", root.path())
            .env("HOME", root.path().join("home"))
            .env("CLAUDE_CONFIG_DIR", root.path().join("home/.claude"))
            .env("XDG_RUNTIME_DIR", root.path().join("run"))
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", root.path().join("bin").display()),
            )
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "unnamed actor fixture failed: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_HOLDER_ROOT").unwrap());
    install_provider(&root.join("bin/claude"));
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = |name| HostSessionProof {
        host_session_id: "unnamed-actor".into(),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new(name),
    };
    let first = proof("first");
    let mut lease = Some(crate::daemon::HostLease::acquire(&paths, &first).unwrap());
    let registry_path = root.join("registry.sqlite3");
    let mut state = HostState::new(first);
    state.install_model(super::super::model::Registry::at(&registry_path).unwrap());
    let host = Arc::new(HostLock::new(state));
    let launch = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        root.join("project"),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    let id = launch.id;
    start_execution(
        &host,
        0,
        launch,
        Arc::new(chat::protocol::ExecutionContext::capture(&root.join("project")).unwrap()),
    )
    .unwrap();
    let handle = host.lock().unwrap().chats[&id].handle();
    let identity = handle.actor_identity().unwrap();
    struct Cleanup(crate::daemon::holder_registry::Record);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for process in [&self.0.root, &self.0.holder] {
                if process.is_current() {
                    unsafe {
                        libc::kill(process.pid, libc::SIGKILL);
                    }
                }
            }
        }
    }
    let _cleanup = Cleanup(identity.record.clone());
    wait_until(
        || handle.attachment_snapshot().ready,
        "actor never initialized",
    );
    // Only the provider runs with cagents' subagent cache default. The
    // conversation does not report it, so no later start takes it for a choice.
    let started = fs::read(format!("/proc/{}/environ", identity.record.root.pid)).unwrap();
    let reported = handle.execution_environment();
    for name in [
        "CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL",
        "CAGENTS_SUBAGENT_CACHE_DEFAULT",
    ] {
        assert!(
            started
                .split(|byte| *byte == 0)
                .any(|entry| entry == format!("{name}=1h").as_bytes()),
            "{name}"
        );
        assert!(!reported.0.contains_key(name), "{name}");
    }
    assert!(
        matches!(
            host.lock().unwrap().chats[&id].session().native_continuity,
            chat::NativeContinuity::RetainedClaudeActor { protocol: 2 }
        ),
        "registered source must equal published actor capability before first input"
    );
    let registry = super::super::agent_execution::registry(&host).unwrap();
    let authority = registry
        .lock()
        .unwrap()
        .retained_agent_authority_source(id)
        .unwrap()
        .unwrap();
    assert_eq!(
        authority,
        crate::agent_execution::HostedSession::Chat(host.lock().unwrap().chats[&id].session())
    );
    let source = host.lock().unwrap().chats[&id].session();
    assert!(source.launch.session_id.is_none());
    assert!(source.has_valid_native_continuity());
    let pane = crate::model::CardId::new();
    let workspace = crate::model::WorkspaceState {
        cards: vec![crate::model::CardState {
            id: pane,
            generation: 0,
            title: "Pending conversation".into(),
            width_fraction: 1.0,
            existence: crate::model::Existence::Open,
            kind: crate::model::CardKind::Chat(source.clone()),
        }]
        .into(),
        focused: Some(pane),
        ..Default::default()
    };
    let storage_path = root.join("pane.sqlite3");
    let storage = crate::persistence::StateStore::open(
        &storage_path,
        source.proof.as_ref().unwrap().boot_id.clone(),
    )
    .unwrap();
    storage
        .save_workspace(
            &workspace,
            crate::persistence::SnapshotBase {
                workspace: 0,
                cards: &BTreeMap::new(),
            },
        )
        .unwrap();
    drop(handle);
    drop(host);
    drop(lease.take());
    let next = proof("successor");
    lease = Some(crate::daemon::HostLease::acquire(&paths, &next).unwrap());
    let mut state = HostState::new(next);
    state.install_model(super::super::model::Registry::at(&registry_path).unwrap());
    let successor = Arc::new(HostLock::new(state));
    restore_orphaned_native(&successor, &[]).unwrap();
    let handle = successor.lock().unwrap().chats[&id].handle();
    assert_eq!(handle.actor_identity(), Some(identity.clone()));
    let replacement = successor.lock().unwrap().chats[&id].session();
    assert!(replacement.launch.session_id.is_none());
    assert_ne!(source.proof, replacement.proof);
    // Authenticated helper adoption is not a UI writer witness. The separate
    // real client/socket contract must confirm Attach and snapshot before its
    // writer can commit this retained transition.
    assert!(chat::is_upgrade_recovery(&source, &replacement));
    assert!(
        storage
            .rebind_chat_upgrade(pane, &source, &replacement)
            .is_err()
    );
    drop(storage);
    let reopened = crate::persistence::StateStore::open(
        &storage_path,
        replacement.proof.as_ref().unwrap().boot_id.clone(),
    )
    .unwrap();
    assert_eq!(
        reopened.load_card(pane, None).unwrap().unwrap().kind,
        crate::model::CardKind::Chat(source.clone())
    );
    assert!(
        !root.join("prompts").exists(),
        "no accepted input may be replayed or synthesized"
    );
    // A later explicit first prompt names the thread without another Ready
    // edge. Public metadata must publish that helper-confirmed identity while
    // the immutable startup alias remains usable, without transcript hydration.
    let notifications = super::super::notifications::Broker::start(
        &successor,
        crate::notifications::Application::Cagents,
    )
    .unwrap();
    successor
        .services()
        .set_notifications(Some(notifications.handle()));
    handle
        .command(chat::Command::Prompt {
            text: "One explicit prompt after unnamed adoption".into(),
            attachments: Vec::new(),
            mode: chat::PromptMode::Send,
        })
        .unwrap();
    wait_until(
        || root.join("provider-done").exists(),
        "provider never finished its explicit first prompt",
    );
    let mut listed = None;
    wait_until(
        || {
            let (response, _, _) =
                super::super::client::process_request(&successor, 0, ClientRequest::ChatList)
                    .unwrap();
            let ServerResponse::ChatListed { sessions } = response else {
                panic!("public metadata did not return chat inventory");
            };
            listed = sessions.into_iter().find(|session| session.id == id);
            listed.as_ref().is_some_and(|session| {
                session.launch.session_id.is_some()
                    && session.launch.session_id == handle.confirmed_session_id()
            })
        },
        "unopened public inventory did not publish late confirmed identity",
    );
    let listed = listed.unwrap();
    assert_eq!(listed.launch.session_id, handle.confirmed_session_id());
    let mut expected = replacement.clone();
    expected.launch.session_id = handle.confirmed_session_id();
    assert_eq!(listed, expected);
    assert_eq!(handle.actor_identity(), Some(identity.clone()));
    {
        let state = successor.lock().unwrap();
        assert_eq!(state.chats[&id].session(), replacement);
        assert!(!state.chats[&id].has_subscribers());
    }
    let inspection =
        Handle::inspect_remote(&identity.record, listed.proof.clone().unwrap()).unwrap();
    assert_eq!(inspection.identity, identity);
    assert_eq!(inspection.source, replacement);
    assert!(inspection.previous_sources.contains(&listed));
    assert_eq!(
        inspection
            .launch_account_scope
            .as_ref()
            .map_err(String::as_str),
        handle.launch_account_scope()
    );
    assert_eq!(
        fs::read_to_string(root.join("prompts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    handle.close().unwrap();
    retained_actor::finish_close(&successor, &handle, &replacement).unwrap();
    assert!(!identity.record.root.is_current() && identity.record.holder.reaped());
    let registry = super::super::agent_execution::registry(&successor).unwrap();
    let retirement = registry
        .lock()
        .unwrap()
        .native_actor_retirement(identity.instance)
        .unwrap()
        .unwrap();
    assert_eq!(retirement.owner(), &identity.record);
    assert_eq!(
        retirement.confirmed_session(),
        handle.confirmed_session_id().as_deref()
    );
    assert_eq!(
        retirement.scope().unwrap(),
        handle.launch_account_scope().unwrap()
    );
    drop(lease);
}

/// A helper keeps the conversation's rows itself. The one that says what is off
/// in an untrusted project is there once, also for the next daemon.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_helpers_chat_says_that_its_project_is_not_trusted() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let _helper_executable = retained_helper_executable();
    const MODE: &str = "CAGENTS_UNTRUSTED_ACTOR_TEST";
    if std::env::var_os(MODE).is_none() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        for path in [
            "home/.claude",
            "run",
            "data",
            "config",
            "cache",
            "bin",
            "project/.claude",
        ] {
            fs::create_dir_all(root.path().join(path)).unwrap();
        }
        let test = thread::current().name().unwrap().to_owned();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env_clear()
            .envs(crate::retained_fixture::owner_env())
            .env(
                "CAGENTS_TEST_RETAINED_ACTOR_HELPER",
                retained_helper_executable(),
            )
            .env(MODE, "1")
            .env("CAGENTS_RETAINED_ACTOR_FIXTURE", "1")
            .env("CAGENTS_HOLDER_ROOT", root.path())
            .env("HOME", root.path().join("home"))
            .env("CLAUDE_CONFIG_DIR", root.path().join("home/.claude"))
            .env("XDG_RUNTIME_DIR", root.path().join("run"))
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", root.path().join("bin").display()),
            )
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "untrusted actor fixture failed: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_HOLDER_ROOT").unwrap());
    install_provider(&root.join("bin/claude"));
    let project = fs::canonicalize(root.join("project")).unwrap();
    fs::write(
        project.join(".claude/settings.json"),
        r#"{"permissions": {"allow": ["Bash(make)"]}}"#,
    )
    .unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = |name| HostSessionProof {
        host_session_id: "untrusted-actor".into(),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new(name),
    };
    let first = proof("first");
    let mut lease = Some(crate::daemon::HostLease::acquire(&paths, &first).unwrap());
    let registry_path = root.join("registry.sqlite3");
    let mut registry = super::super::model::Registry::at(&registry_path).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: project.clone(),
            name: "project".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let mut state = HostState::new(first);
    state.install_model(registry);
    let host = Arc::new(HostLock::new(state));
    let launch = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        project.clone(),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    let id = launch.id;
    // Started by an agent, for which cagents trusts no project.
    start_execution(
        &host,
        0,
        launch,
        Arc::new(chat::protocol::ExecutionContext::capture(&project).unwrap()),
    )
    .unwrap();
    let handle = host.lock().unwrap().chats[&id].handle();
    let identity = handle.actor_identity().expect("a helper serves the chat");
    struct Cleanup(crate::daemon::holder_registry::Record);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for process in [&self.0.root, &self.0.holder] {
                if process.is_current() {
                    unsafe {
                        libc::kill(process.pid, libc::SIGKILL);
                    }
                }
            }
        }
    }
    let _cleanup = Cleanup(identity.record.clone());
    let says_so = |handle: &Handle| {
        handle.set_visible(true);
        wait_until(
            || {
                handle.snapshot(None).is_some_and(|snapshot| {
                    snapshot.ready
                        && snapshot
                            .items
                            .iter()
                            .filter(|item| {
                                item.id == "cagents-project-not-trusted"
                                    && matches!(
                                        &item.content,
                                        chat::ItemContent::Delivery { body, .. }
                                            if body.contains("permission rule")
                                    )
                            })
                            .count()
                            == 1
                })
            },
            "the chat never said that its project isn't trusted",
        );
    };
    says_so(&handle);
    drop(handle);
    drop(host);
    drop(lease.take());
    let next = proof("successor");
    lease = Some(crate::daemon::HostLease::acquire(&paths, &next).unwrap());
    let mut state = HostState::new(next);
    state.install_model(super::super::model::Registry::at(&registry_path).unwrap());
    let successor = Arc::new(HostLock::new(state));
    restore_orphaned_native(&successor, &[]).unwrap();
    let handle = successor.lock().unwrap().chats[&id].handle();
    assert_eq!(handle.actor_identity(), Some(identity));
    says_so(&handle);
    let replacement = successor.lock().unwrap().chats[&id].session();
    handle.close().unwrap();
    retained_actor::finish_close(&successor, &handle, &replacement).unwrap();
    drop(lease);
}

/// What a project that is off forbids holds in a chat that a helper serves,
/// also over the rules saved with the chat, and is never saved as the chat's.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_helpers_chat_keeps_to_what_a_project_that_is_off_forbids() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let _helper_executable = retained_helper_executable();
    const MODE: &str = "CAGENTS_OFF_PROJECT_ACTOR_TEST";
    if std::env::var_os(MODE).is_none() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let root = directory.path();
        for path in [
            "home/.claude",
            "run",
            "data",
            "config",
            "cache",
            "bin",
            "project/.claude",
        ] {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        fs::write(root.join("persist-history"), "").unwrap();
        let test = thread::current().name().unwrap().to_owned();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env_clear()
            .envs(crate::retained_fixture::owner_env())
            .env(
                "CAGENTS_TEST_RETAINED_ACTOR_HELPER",
                retained_helper_executable(),
            )
            .env(MODE, "1")
            .env("CAGENTS_RETAINED_ACTOR_FIXTURE", "1")
            .env("CAGENTS_HOLDER_ROOT", root)
            .env("HOME", root.join("home"))
            .env("CLAUDE_CONFIG_DIR", root.join("home/.claude"))
            .env("XDG_RUNTIME_DIR", root.join("run"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", root.join("bin").display()),
            )
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "off project fixture failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    use chat::{PermissionBehavior as Behavior, PermissionSettingsUpdate as Update};
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_HOLDER_ROOT").unwrap());
    install_provider(&root.join("bin/claude"));
    let project = fs::canonicalize(root.join("project")).unwrap();
    fs::write(
        project.join(".claude/settings.json"),
        r#"{"permissions": {"deny": ["Bash(curl:*)"], "ask": ["Bash(git push:*)"]}}"#,
    )
    .unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("off-project-fixture"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new("only"),
    };
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut state = HostState::new(proof);
    state.enable_holder_recovery();
    state.install_model(super::super::model::Registry::at(&root.join("registry.sqlite3")).unwrap());
    let host = Arc::new(HostLock::new(state));
    let notifications = super::super::notifications::Broker::start(
        &host,
        crate::notifications::Application::Cagents,
    )
    .unwrap();
    host.services()
        .set_notifications(Some(notifications.handle()));
    struct Cleanup(crate::daemon::holder_registry::Record);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for process in [&self.0.root, &self.0.holder] {
                if process.is_current() {
                    unsafe {
                        libc::kill(process.pid, libc::SIGKILL);
                    }
                }
            }
        }
    }
    let served = |id: TerminalId| {
        let handle = host.lock().unwrap().chats[&id].handle();
        let identity = handle.actor_identity().expect("a helper serves the chat");
        handle.set_visible(true);
        wait_until(
            || handle.attachment_snapshot().ready,
            "the chat never started",
        );
        (handle, Cleanup(identity.record))
    };
    let prompt = |handle: &Handle| {
        handle
            .command(chat::Command::Prompt {
                text: "A turn".into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            })
            .unwrap();
    };
    // Has the chat's provider stop, and resumes the chat with what it saved.
    let resumed = |id: TerminalId, handle: &Handle| {
        let _ = fs::remove_file(root.join("provider-done"));
        prompt(handle);
        wait_until(
            || {
                root.join("provider-done").exists()
                    && handle.confirmed_session_id().is_some()
                    && matches!(
                        handle.check_update_readiness(),
                        Ok(chat::runtime::UpdateReadiness::Idle)
                    )
            },
            "the turn never finished",
        );
        let source = host.lock().unwrap().chats[&id].current_session();
        fs::write(root.join("stop-on-prompt"), "").unwrap();
        prompt(handle);
        wait_until(
            || handle.is_completed() && handle.attachment_snapshot().exited,
            "the provider never stopped",
        );
        let ServerResponse::ChatResumePrepared { session } =
            process_inner(&host, 2, ClientRequest::ChatPrepareResume { source }).unwrap()
        else {
            panic!("a stopped chat must prepare its resume");
        };
        let ServerResponse::ChatAttached { session, .. } = process(
            &host,
            2,
            ClientRequest::ChatStart {
                session,
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            },
        )
        .unwrap() else {
            panic!("the prepared resume did not start");
        };
        session.id
    };
    let change = |handle: &Handle, update: Update| {
        handle.command(chat::Command::UpdatePermissionSettings { update })
    };
    let shows = |handle: &Handle, expected: &[(Behavior, &str, &str)]| {
        wait_until(
            || {
                handle
                    .snapshot(None)
                    .and_then(|snapshot| snapshot.permissions)
                    .is_some_and(|shown| {
                        shown
                            .rules
                            .iter()
                            .map(|rule| (rule.behavior, rule.rule.as_str(), rule.source.as_str()))
                            .eq(expected.iter().copied())
                    })
            },
            &format!("the chat never showed {expected:?}"),
        );
    };
    // The permissions the last provider was given while it ran.
    let applied = || {
        let log = fs::read_to_string(root.join("applied-permissions")).unwrap();
        serde_json::from_str::<serde_json::Value>(log.lines().last().unwrap()).unwrap()
    };
    let settings = crate::instance::settings_path().unwrap();
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let (curl, push, rm, make) = (
        "Bash(curl:*)",
        "Bash(git push:*)",
        "Bash(rm:*)",
        "Bash(make)",
    );

    // The chat gets a rule of its own while nobody turned the project off.
    let launch = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        project.clone(),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    let id = launch.id;
    start_execution(
        &host,
        0,
        launch,
        Arc::new(chat::protocol::ExecutionContext::capture(&project).unwrap()),
    )
    .unwrap();
    let (handle, _first) = served(id);
    let add = Update::AddRule {
        behavior: Behavior::Deny,
        rule: rm.into(),
    };
    change(&handle, add).unwrap();
    shows(&handle, &[(Behavior::Deny, rm, "flagSettings")]);

    // Once it is off, the saved rule joins the project's and doesn't replace
    // them.
    let mut off = crate::settings::AppSettings::default();
    off.project_trust
        .insert(project.to_string_lossy().into_owned(), false);
    crate::settings::save(&settings, &off).unwrap();
    let id = resumed(id, &handle);
    let (handle, _second) = served(id);
    assert_eq!(
        applied(),
        serde_json::json!({"deny": [rm, curl], "ask": [push]})
    );
    handle.command(chat::Command::RefreshPermissions).unwrap();
    shows(
        &handle,
        &[
            (Behavior::Ask, push, "projectSettings"),
            (Behavior::Deny, rm, "flagSettings"),
            (Behavior::Deny, curl, "projectSettings"),
        ],
    );
    // The project's rule stays, however the refusal is reported.
    let _ = change(
        &handle,
        Update::RemoveRule {
            behavior: Behavior::Deny,
            rule: curl.into(),
        },
    );
    let remove = Update::RemoveRule {
        behavior: Behavior::Deny,
        rule: rm.into(),
    };
    change(&handle, remove).unwrap();
    shows(
        &handle,
        &[
            (Behavior::Ask, push, "projectSettings"),
            (Behavior::Deny, curl, "projectSettings"),
        ],
    );
    let add = Update::AddRule {
        behavior: Behavior::Allow,
        rule: make.into(),
    };
    change(&handle, add).unwrap();
    shows(
        &handle,
        &[
            (Behavior::Allow, make, "flagSettings"),
            (Behavior::Ask, push, "projectSettings"),
            (Behavior::Deny, curl, "projectSettings"),
        ],
    );

    // No longer off, the chat comes back with its own changes alone.
    crate::settings::save(&settings, &crate::settings::AppSettings::default()).unwrap();
    let id = resumed(id, &handle);
    let (_handle, _third) = served(id);
    assert_eq!(applied(), serde_json::json!({"allow": [make]}));
    process(&host, 2, ClientRequest::ChatClose { chat_id: id }).unwrap();
}

/// Kill the actual host after the helper has durably retired but before the
/// host has published the registry receipt. A successor must finish that exact
/// commit using the roster and private receipt, without recreating an actor.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn retired_helper_receipt_completes_after_host_sigkill_before_registry_commit() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let _helper_executable = retained_helper_executable();
    const EXACT: &str = "host::chat::retained_actor_tests::retired_helper_receipt_completes_after_host_sigkill_before_registry_commit";
    const ROLE: &str = "CAGENTS_RETIRED_HOST_PROCESS_ROLE";
    #[derive(serde::Serialize, serde::Deserialize)]
    struct Receipt {
        identity: chat::runtime::ActorIdentity,
        source: Session,
        launch_account_scope: crate::account::scope::LaunchAccountScope,
    }
    fn child(root: &Path, role: &str) -> std::process::Command {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", EXACT, "--nocapture"])
            .env_clear()
            .envs(crate::retained_fixture::owner_env())
            .env(
                "CAGENTS_TEST_RETAINED_ACTOR_HELPER",
                retained_helper_executable(),
            )
            .env(ROLE, role)
            .env("CAGENTS_RETAINED_ACTOR_FIXTURE", "1")
            .env("CAGENTS_HOLDER_ROOT", root)
            .env("HOME", root.join("home"))
            .env("CLAUDE_CONFIG_DIR", root.join("home/.claude"))
            .env("XDG_RUNTIME_DIR", root.join("run"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", root.join("bin").display()),
            );
        command
    }
    if std::env::var_os(ROLE).is_none() {
        use std::os::unix::process::ExitStatusExt;
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let root = directory.path();
        for path in [
            "home/.claude",
            "run",
            "data",
            "config",
            "cache",
            "bin",
            "project",
        ] {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        install_provider(&root.join("bin/claude"));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = child(&self.0, "cleanup").output();
            }
        }
        let _cleanup = Cleanup(root.to_owned());
        struct Owner(std::process::Child);
        impl Drop for Owner {
            fn drop(&mut self) {
                if self.0.try_wait().is_ok_and(|status| status.is_none()) {
                    let _ = self.0.kill();
                }
                let _ = self.0.wait();
            }
        }
        let mut owner = Owner(
            child(root, "source")
                .stdout(fs::File::create(root.join("source.stdout")).unwrap())
                .stderr(fs::File::create(root.join("source.stderr")).unwrap())
                .spawn()
                .unwrap(),
        );
        let identity = crate::daemon::holder_registry::Process::read(owner.0.id() as i32).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !root.join("retired-before-sql.json").exists() {
            assert!(
                owner.0.try_wait().unwrap().is_none(),
                "source host failed: {}",
                fs::read_to_string(root.join("source.stderr")).unwrap_or_default()
            );
            assert!(
                Instant::now() < deadline,
                "host never reached the retirement/SQL boundary"
            );
            thread::sleep(Duration::from_millis(20));
        }
        assert!(identity.is_current());
        owner.0.kill().unwrap();
        assert_eq!(owner.0.wait().unwrap().signal(), Some(libc::SIGKILL));
        assert!(!identity.is_current());
        let output = child(root, "successor").output().unwrap();
        assert!(
            output.status.success(),
            "successor failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_HOLDER_ROOT").unwrap());
    let role = std::env::var(ROLE).unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("retired-host-fixture"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new(&role),
    };
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    if role == "cleanup" {
        let directory =
            crate::daemon::holder_registry::directory(crate::daemon::holder_registry::Kind::Native)
                .unwrap();
        if let Ok(records) = crate::daemon::holder_registry::discover(
            &directory,
            &proof.boot_id,
            crate::daemon::holder_registry::Kind::Native,
        ) {
            for record in records {
                // Only records from this fixture's private holder namespace.
                for process in [&record.root, &record.holder] {
                    if process.is_current() {
                        unsafe {
                            libc::kill(process.pid, libc::SIGKILL);
                        }
                    }
                }
            }
        }
        return;
    }
    let path = root.join("registry.sqlite3");
    let mut state = HostState::new(proof.clone());
    state.install_model(super::super::model::Registry::at(&path).unwrap());
    let host = Arc::new(HostLock::new(state));
    if role == "source" {
        let source = chat::fresh_session(
            Provider::Claude,
            TerminalId::new(),
            root.join("project"),
            &crate::account::Account::system(Provider::Claude),
        )
        .unwrap();
        let id = source.id;
        start_execution(
            &host,
            0,
            source,
            Arc::new(chat::protocol::ExecutionContext::capture(&root.join("project")).unwrap()),
        )
        .unwrap();
        let handle = host.lock().unwrap().chats[&id].handle();
        let identity = handle.actor_identity().unwrap();
        struct Cleanup(crate::daemon::holder_registry::Record);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                for process in [&self.0.root, &self.0.holder] {
                    if process.is_current() {
                        unsafe {
                            libc::kill(process.pid, libc::SIGKILL);
                        }
                    }
                }
            }
        }
        let _cleanup = Cleanup(identity.record.clone());
        wait_until(
            || handle.attachment_snapshot().ready,
            "actor never initialized",
        );
        let source = host.lock().unwrap().chats[&id].session();
        assert!(source.launch.session_id.is_none());
        assert!(handle.uncommitted_outcomes().unwrap().is_empty());
        let registry = super::super::agent_execution::registry(&host).unwrap();
        assert!(
            registry
                .lock()
                .unwrap()
                .native_actor_retirement(identity.instance)
                .unwrap()
                .is_none()
        );
        handle.close().unwrap();
        // The real helper's retirement RPC persists its private receipt, checks
        // semantic ACKs and completes discovery teardown. Deliberately stop at
        // the next instruction boundary before the host's SQL receipt commit.
        handle.finish_retained_close().unwrap();
        assert!(identity.record.holder.reaped() && !identity.record.root.is_current());
        assert!(
            registry
                .lock()
                .unwrap()
                .native_actor_retirement(identity.instance)
                .unwrap()
                .is_none()
        );
        let receipt = Receipt {
            identity,
            source,
            launch_account_scope: handle
                .launch_account_scope()
                .expect("fixture captured its existing private Claude account home")
                .clone(),
        };
        let temporary = root.join("retired-before-sql.pending");
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .unwrap();
        serde_json::to_writer(&file, &receipt).unwrap();
        file.sync_all().unwrap();
        fs::rename(temporary, root.join("retired-before-sql.json")).unwrap();
        fs::File::open(&root).unwrap().sync_all().unwrap();
        loop {
            thread::park();
        }
    }
    assert_eq!(role, "successor");
    let receipt: Receipt =
        serde_json::from_slice(&fs::read(root.join("retired-before-sql.json")).unwrap()).unwrap();
    assert!(receipt.identity.record.holder.reaped() && !receipt.identity.record.root.is_current());
    let registry = super::super::agent_execution::registry(&host).unwrap();
    assert!(
        registry
            .lock()
            .unwrap()
            .native_actor_retirement(receipt.identity.instance)
            .unwrap()
            .is_none()
    );
    assert!(host.lock().unwrap().chats.is_empty());
    retained_actor::reconcile_retired_actors(&host).unwrap();
    let committed = registry
        .lock()
        .unwrap()
        .native_actor_retirement(receipt.identity.instance)
        .unwrap()
        .expect("startup must commit the surviving exact retirement proof");
    assert_eq!(committed.actor(), receipt.identity.instance);
    assert_eq!(committed.owner(), &receipt.identity.record);
    assert_eq!(committed.source(), &receipt.source);
    assert_eq!(committed.confirmed_session(), None);
    assert_eq!(
        committed.scope(),
        Ok(&receipt.launch_account_scope),
        "cold reconciliation must preserve the exact captured physical account tuple",
    );
    retained_actor::reconcile_retired_actors(&host).unwrap();
    let replay = registry
        .lock()
        .unwrap()
        .native_actor_retirement(receipt.identity.instance)
        .unwrap()
        .unwrap();
    assert_eq!(replay, committed);
    assert!(
        host.lock().unwrap().chats.is_empty(),
        "receipt recovery must not create a provider handle"
    );
    assert!(
        !root.join("prompts").exists(),
        "retirement recovery must not synthesize provider input"
    );
    drop(registry);
    drop(host);
    let reopened = super::super::model::Registry::at(&path).unwrap();
    assert_eq!(
        reopened
            .native_actor_retirement(receipt.identity.instance)
            .unwrap(),
        Some(committed)
    );
}

/// Host-admission contract only: this cleanup owner is deterministic and does
/// not model an execed helper's pre-discovery lifecycle or process teardown.
#[test]
fn pending_startup_keeps_exact_cleanup_owner_until_retry_proves_teardown() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    struct Cleanup {
        proved: AtomicBool,
        fail: AtomicBool,
        proof: chat::protocol::LaunchOutcome,
        observations: AtomicUsize,
    }
    impl chat::protocol::LaunchCleanup for Cleanup {
        fn cleanup(&self) -> Result<chat::protocol::LaunchOutcome, String> {
            self.observations.fetch_add(1, Ordering::SeqCst);
            if self.fail.load(Ordering::SeqCst) {
                return Err("fixture cleanup remains unconfirmed".into());
            }
            Ok(if self.proved.load(Ordering::SeqCst) {
                self.proof
            } else {
                chat::protocol::LaunchOutcome::Uncertain
            })
        }
    }
    let root = crate::fixture_tempdir().unwrap();
    let provider = root.path().join("provider");
    fs::write(&provider, "#!/bin/sh\nprintf spawned > \"$0.spawned\"\n").unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
    let spawned = provider.with_extension("spawned");
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("pending-startup-fixture"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new("current"),
    };
    let source = Session {
        id: TerminalId::new(),
        launch: chat::Launch {
            provider: Provider::Claude,
            recipe: crate::model::LaunchRecipe {
                program: provider.to_string_lossy().into_owned(),
                arguments: Vec::new(),
                working_directory: root.path().to_owned(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        },
        proof: Some(proof.clone()),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    let host = Arc::new(HostLock::new(HostState::new(proof)));
    let original = Arc::new(chat::protocol::ExecutionContext::capture(root.path()).unwrap());
    let cleanup = Arc::new(Cleanup {
        proved: AtomicBool::new(false),
        fail: AtomicBool::new(false),
        proof: chat::protocol::LaunchOutcome::TeardownProved,
        observations: AtomicUsize::new(0),
    });
    original.claim_owner(cleanup.clone());
    host.lock().unwrap().native_chat_capacity = 1;
    host.lock().unwrap().native_actor_startups.insert(
        source.id,
        retained_actor::Startup {
            local: false,
            owned_codex: None,
            source: source.clone(),
            requested: source.clone(),
            context: original.clone(),
            failed_close: None,
        },
    );
    for _ in 0..2 {
        let retry = Arc::new(chat::protocol::ExecutionContext::capture(root.path()).unwrap());
        assert!(
            start_with_execution(
                &host,
                0,
                source.clone(),
                None,
                false,
                None,
                Default::default(),
                Some(retry),
                None,
                None
            )
            .is_err_and(|error| error
                .message
                .contains("exact retained startup has not proved cleanup"))
        );
        let state = host.lock().unwrap();
        let pending = state.native_actor_startups.get(&source.id).unwrap();
        assert!(Arc::ptr_eq(&pending.context, &original));
        assert_eq!(pending.source, source);
        assert!(state.chat_spawning.is_empty());
        assert!(state.chats.is_empty());
        assert_eq!(capacity::usage(&state), 1);
        assert_eq!(capacity::status_from_state(&state).spawning, 1);
        assert!(
            !spawned.exists(),
            "retry may not start a provider before original cleanup proof"
        );
    }
    assert_eq!(cleanup.observations.load(Ordering::SeqCst), 2);
    let generation = host.lock().unwrap().inventory_generation;
    let mut other = source.clone();
    other.id = TerminalId::new();
    other.launch.recipe.program = "/missing-provider-never-constructed".into();
    let rejected = start(&host, 0, other, None, false, None, Default::default()).unwrap_err();
    assert_eq!(rejected.code, ProtocolErrorCode::ChatCapacity);
    assert!(rejected.retryable);
    assert!(
        rejected
            .message
            .contains("1 chat is open (1 of them starting), and the limit is 1")
    );
    assert_eq!(host.lock().unwrap().inventory_generation, generation);
    cleanup.fail.store(true, Ordering::SeqCst);
    assert!(
        retained_actor::reconcile_startup(&host, &source)
            .unwrap_err()
            .contains("fixture cleanup remains unconfirmed")
    );
    {
        let state = host.lock().unwrap();
        assert_eq!(capacity::usage(&state), 1);
        assert!(state.chat_spawning.is_empty());
        assert!(Arc::ptr_eq(
            &state.native_actor_startups[&source.id].context,
            &original
        ));
        // The failed cleanup acquired and released its exact closing fence.
        assert_eq!(state.inventory_generation, generation + 2);
    }
    cleanup.fail.store(false, Ordering::SeqCst);
    cleanup.proved.store(true, Ordering::SeqCst);
    assert!(retained_actor::reconcile_startup(&host, &source).unwrap());
    assert!(host.lock().unwrap().native_actor_startups.is_empty());
    assert_eq!(capacity::usage(&host.lock().unwrap()), 0);
    // The successful retry also retires the original startup.
    assert_eq!(host.lock().unwrap().inventory_generation, generation + 5);
    assert_eq!(cleanup.observations.load(Ordering::SeqCst), 4);
    assert_eq!(
        original.outcome(),
        chat::protocol::LaunchOutcome::TeardownProved
    );
    assert!(!spawned.exists());

    // A later context under the same exact source cannot be retired by an
    // earlier context's delayed callback. Count it even before claim_owner.
    let successor = Arc::new(chat::protocol::ExecutionContext::capture(root.path()).unwrap());
    let no_provider = Arc::new(Cleanup {
        proved: AtomicBool::new(true),
        fail: AtomicBool::new(false),
        proof: chat::protocol::LaunchOutcome::NoProvider,
        observations: AtomicUsize::new(0),
    });
    host.lock().unwrap().native_actor_startups.insert(
        source.id,
        retained_actor::Startup {
            local: false,
            owned_codex: None,
            source: source.clone(),
            requested: source.clone(),
            context: successor.clone(),
            failed_close: None,
        },
    );
    let generation = host.lock().unwrap().inventory_generation;
    assert_eq!(
        successor.outcome(),
        chat::protocol::LaunchOutcome::NoProvider
    );
    assert_eq!(capacity::usage(&host.lock().unwrap()), 1);
    retained_actor::forget_startup(&host, &source, &original);
    assert_eq!(host.lock().unwrap().inventory_generation, generation);
    assert!(Arc::ptr_eq(
        &host.lock().unwrap().native_actor_startups[&source.id].context,
        &successor
    ));
    successor.claim_owner(no_provider.clone());
    assert!(retained_actor::reconcile_startup(&host, &source).unwrap());
    assert_eq!(no_provider.observations.load(Ordering::SeqCst), 1);
    assert_eq!(capacity::usage(&host.lock().unwrap()), 0);
    assert_eq!(host.lock().unwrap().inventory_generation, generation + 3);
    retained_actor::forget_startup(&host, &source, &successor);
    assert_eq!(host.lock().unwrap().inventory_generation, generation + 3);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn unattached_claude_cleanup_authenticates_old_alias_and_closes_original_pair() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let _helper_executable = retained_helper_executable();
    const MODE: &str = "CAGENTS_UNATTACHED_CLAUDE_CLOSE_TEST";
    if std::env::var_os(MODE).is_none() {
        for mode in ["unpaired", "paired", "removed-home", "replaced-home"] {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let root = directory.path();
            for path in [
                "home/.claude",
                "run",
                "data",
                "config",
                "cache",
                "bin",
                "project",
            ] {
                fs::create_dir_all(root.join(path)).unwrap();
            }
            let test = thread::current().name().unwrap().to_owned();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &test, "--nocapture"])
                .env_clear()
                .envs(crate::retained_fixture::owner_env())
                .env(
                    "CAGENTS_TEST_RETAINED_ACTOR_HELPER",
                    retained_helper_executable(),
                )
                .env(MODE, mode)
                .env("CAGENTS_RETAINED_ACTOR_FIXTURE", "1")
                .env("CAGENTS_HOLDER_ROOT", root)
                .env("HOME", root.join("home"))
                .env("CLAUDE_CONFIG_DIR", root.join("home/.claude"))
                .env("XDG_RUNTIME_DIR", root.join("run"))
                .env("XDG_DATA_HOME", root.join("data"))
                .env("XDG_CONFIG_HOME", root.join("config"))
                .env("XDG_CACHE_HOME", root.join("cache"))
                .env(
                    "PATH",
                    format!("{}:/usr/bin:/bin", root.join("bin").display()),
                )
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "unattached cleanup mode={mode} failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return;
    }
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_HOLDER_ROOT").unwrap());
    let mode = std::env::var(MODE).unwrap();
    let paired = mode == "paired";
    install_provider(&root.join("bin/claude"));
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = |incarnation| HostSessionProof {
        host_session_id: HostSessionId::new("unattached-close-fixture"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new(incarnation),
    };
    let first = proof("first");
    let mut lease = Some(crate::daemon::HostLease::acquire(&paths, &first).unwrap());
    let registry_path = root.join("registry.sqlite3");
    let mut state = HostState::new(first.clone());
    state.enable_holder_recovery();
    state.install_model(super::super::model::Registry::at(&registry_path).unwrap());
    let host = Arc::new(HostLock::new(state));
    let launch = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        root.join("project"),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    let id = launch.id;
    start_execution(
        &host,
        0,
        launch,
        Arc::new(chat::protocol::ExecutionContext::capture(&root.join("project")).unwrap()),
    )
    .unwrap();
    let handle = host.lock().unwrap().chats[&id].handle();
    let identity = handle.actor_identity().unwrap();
    struct Cleanup(Vec<crate::daemon::holder_registry::Record>);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for owner in &self.0 {
                for process in [&owner.root, &owner.holder] {
                    if process.is_current() {
                        unsafe {
                            libc::kill(process.pid, libc::SIGKILL);
                        }
                    }
                }
            }
        }
    }
    let mut cleanup = Cleanup(vec![identity.record.clone()]);
    wait_until(
        || handle.attachment_snapshot().ready,
        "actor never initialized",
    );
    // This alias predates pair publication and the successor daemon's proof.
    let requested = host.lock().unwrap().chats[&id].session();
    let original_scope = handle.launch_account_scope().unwrap().clone();
    // Obtain a real provider-confirmed identity from one explicit offline turn.
    // Neither the issued allocation nor an input correlation UUID proves it.
    handle
        .command(chat::Command::Prompt {
            text: "One explicit turn before cleanup and resume qualification".into(),
            attachments: Vec::new(),
            mode: chat::PromptMode::Send,
        })
        .unwrap();
    wait_until(
        || root.join("provider-done").exists() && handle.confirmed_session_id().is_some(),
        "fixture provider never confirmed its completed conversation",
    );
    let mut confirmed_source = None;
    wait_until(
        || {
            let (response, _, _) =
                super::super::client::process_request(&host, 17, ClientRequest::ChatList).unwrap();
            let ServerResponse::ChatListed { sessions } = response else {
                panic!("public metadata did not return chat inventory");
            };
            confirmed_source = sessions.into_iter().find(|session| session.id == id);
            confirmed_source.as_ref().is_some_and(|session| {
                session.launch.session_id.is_some()
                    && session.launch.session_id == handle.confirmed_session_id()
            })
        },
        "public inventory never published its provider-confirmed descriptor",
    );
    let confirmed_source = confirmed_source.unwrap();
    assert_eq!(
        confirmed_source.launch.session_id,
        handle.confirmed_session_id()
    );
    let mut expected = requested.clone();
    expected.launch.session_id = handle.confirmed_session_id();
    assert_eq!(confirmed_source, expected);
    assert_eq!(host.lock().unwrap().chats[&id].session(), requested);
    assert_eq!(handle.actor_identity(), Some(identity.clone()));
    let inspection = Handle::inspect_remote(&identity.record, first.clone()).unwrap();
    assert_eq!(inspection.identity, identity);
    assert_eq!(inspection.source, requested);
    assert!(inspection.previous_sources.contains(&confirmed_source));
    assert_eq!(inspection.launch_account_scope, Ok(original_scope.clone()));
    let ServerResponse::ChatResumePrepared { session: live } = process_inner(
        &host,
        17,
        ClientRequest::ChatPrepareResume {
            source: confirmed_source.clone(),
        },
    )
    .unwrap() else {
        panic!("a live owner must route to its existing pane");
    };
    assert_eq!(
        live, confirmed_source,
        "live-owner routing must not allocate a new pane or launch"
    );
    assert!(identity.record.holder.is_current() && identity.record.root.is_current());
    assert_eq!(
        fs::read_to_string(root.join("prompts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    let pair = if paired {
        let recipe = crate::model::LaunchRecipe {
            program: "/bin/cat".into(),
            arguments: Vec::new(),
            working_directory: root.join("project"),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        host.lock()
            .unwrap()
            .chats
            .get_mut(&id)
            .unwrap()
            .console_recipe = Some(recipe.clone());
        let terminal =
            crate::terminal_ipc::TerminalDescriptor::relaunchable(id, recipe.clone(), None).session;
        let (descriptor, console) = super::super::state::spawn_terminal_view_owned(
            &host,
            0,
            terminal,
            Default::default(),
            None,
            true,
        )
        .unwrap();
        let owner = console.holder_identity().unwrap().clone();
        cleanup.0.push(owner.clone());
        let mut source = confirmed_source.clone();
        source.terminal = Some(Box::new(descriptor.session));
        handle
            .update_native_source(source.clone(), Some(recipe), Some(owner.clone()))
            .unwrap();
        {
            let mut state = host.lock().unwrap();
            let record = state.chats.get_mut(&id).unwrap();
            record.set_session_for_test(source.clone());
            record.paired_terminal = Some(console.clone());
        }
        retained_actor::register_ownership(&host, &handle, &source).unwrap();
        console.preserve_for_restart().unwrap();
        Some(owner)
    } else {
        None
    };
    drop(handle);
    drop(host);
    drop(lease.take());
    if mode == "removed-home" || mode == "replaced-home" {
        fs::rename(
            root.join("home/.claude"),
            root.join("home/.claude-original"),
        )
        .unwrap();
        if mode == "replaced-home" {
            fs::create_dir(root.join("home/.claude")).unwrap();
        }
        assert!(original_scope.revalidate().is_err());
    }
    assert!(identity.record.holder.is_current() && identity.record.root.is_current());
    let next = proof("successor");
    lease = Some(crate::daemon::HostLease::acquire(&paths, &next).unwrap());
    let mut state = HostState::new(next.clone());
    state.enable_holder_recovery();
    state.install_model(super::super::model::Registry::at(&registry_path).unwrap());
    let successor = Arc::new(HostLock::new(state));
    let _notifications = super::super::notifications::Broker::start(
        &successor,
        crate::notifications::Application::Cagents,
    )
    .unwrap();
    successor
        .services()
        .set_notifications(Some(_notifications.handle()));
    if paired {
        super::super::state::restore_orphaned_holders(&successor).unwrap();
    }
    assert!(successor.lock().unwrap().chats.is_empty());
    if mode == "removed-home" || mode == "replaced-home" {
        assert!(
            retained_actor::restore(&successor, 0, &requested, &next, identity.record.clone())
                .is_err(),
            "normal attachment must retain physical-account admission"
        );
        assert!(successor.lock().unwrap().chats.is_empty());
        assert!(identity.record.holder.is_current() && identity.record.root.is_current());
    }
    let mut changed_account = requested.clone();
    changed_account.launch.recipe.environment.insert(
        "CLAUDE_CONFIG_DIR".into(),
        root.join("other-account").to_string_lossy().into_owned(),
    );
    assert!(super::native_cleanup::close_retained(&successor, &changed_account).is_err());
    assert!(identity.record.holder.is_current() && identity.record.root.is_current());
    assert!(successor.lock().unwrap().chat_spawning.is_empty());
    if paired {
        let fault = rusqlite::Connection::open(&registry_path).unwrap();
        fault.execute_batch("CREATE TRIGGER reject_unattached_retirement BEFORE INSERT ON native_actor_retirements BEGIN SELECT RAISE(ABORT, 'fixture unattached retirement commit failure'); END;").unwrap();
        assert!(
            super::native_cleanup::close_retained(&successor, &requested)
                .is_err_and(|error| error.contains("fixture unattached retirement commit failure"))
        );
        assert!(identity.record.holder.reaped() && !identity.record.root.is_current());
        let state = successor.lock().unwrap();
        assert!(
            state.chats.contains_key(&id),
            "failed durable retirement must retain exact cleanup handle"
        );
        assert!(state.terminals[&id].handle.is_completed());
        assert!(state.chats[&id].handle().is_close_only());
        assert!(state.chat_spawning.is_empty());
        let closed_source = state.chats[&id].session();
        drop(state);
        assert!(
            process_inner(
                &successor,
                17,
                ClientRequest::ChatAttach {
                    session: closed_source
                }
            )
            .is_err(),
            "a cleanup-only owner must not be published as an attached conversation"
        );
        fault
            .execute_batch("DROP TRIGGER reject_unattached_retirement;")
            .unwrap();
        drop(fault);
    }
    super::native_cleanup::close_retained(&successor, &requested).unwrap();
    assert!(identity.record.holder.reaped() && !identity.record.root.is_current());
    if let Some(pair) = pair {
        assert!(pair.holder.reaped() && !pair.root.is_current());
    }
    let state = successor.lock().unwrap();
    assert!(!state.chats.contains_key(&id));
    assert!(!state.terminals.contains_key(&id));
    assert!(state.chat_spawning.is_empty());
    drop(state);
    let registry = super::super::agent_execution::registry(&successor).unwrap();
    let retirement = registry
        .lock()
        .unwrap()
        .native_actor_retirement(identity.instance)
        .unwrap()
        .unwrap();
    assert_eq!(retirement.owner(), &identity.record);
    assert_eq!(
        retirement.scope(),
        Ok(&original_scope),
        "cleanup retains the originally captured account tuple"
    );
    let canonical = retirement.source().clone();
    let confirmed = retirement
        .confirmed_session()
        .expect("actual completed fixture turn must confirm a conversation");
    assert_eq!(
        canonical.launch.session_id.as_deref(),
        Some(confirmed),
        "resume must use the actual canonical retirement descriptor"
    );
    // The saved unnamed card resumes exactly the conversation its retirement
    // records as confirmed, through the same account checks.
    let unnamed = process_inner(
        &successor,
        17,
        ClientRequest::ChatPrepareResume {
            source: requested.clone(),
        },
    );
    if mode == "removed-home" || mode == "replaced-home" {
        assert!(unnamed.is_err());
    } else {
        let ServerResponse::ChatResumePrepared { session } = unnamed.unwrap() else {
            panic!("an unnamed card whose actor retired resumes what it confirmed");
        };
        assert!(chat::is_retained_resume_successor(&requested, &session));
        assert_eq!(session.launch.session_id.as_deref(), Some(confirmed));
    }
    let mut wrong_recipe = canonical.clone();
    wrong_recipe
        .launch
        .recipe
        .arguments
        .push("--not-the-issued-recipe".into());
    assert!(
        process_inner(
            &successor,
            17,
            ClientRequest::ChatPrepareResume {
                source: wrong_recipe
            }
        )
        .is_err()
    );
    let mut wrong_protocol = canonical.clone();
    wrong_protocol.native_continuity = chat::NativeContinuity::RetainedClaudeActor { protocol: 1 };
    assert!(
        process_inner(
            &successor,
            17,
            ClientRequest::ChatPrepareResume {
                source: wrong_protocol
            }
        )
        .is_err()
    );
    let prepared = process_inner(
        &successor,
        17,
        ClientRequest::ChatPrepareResume {
            source: canonical.clone(),
        },
    );
    if mode == "removed-home" || mode == "replaced-home" {
        assert!(
            prepared.is_err(),
            "close-only authority must not authorize resume through a changed account home"
        );
    } else {
        let ServerResponse::ChatResumePrepared { session } = prepared.unwrap() else {
            panic!("qualified retirement must prepare the exact saved conversation");
        };
        assert_ne!(session.id, canonical.id);
        assert_eq!(session.launch, canonical.launch);
        assert_eq!(session.launch.session_id.as_deref(), Some(confirmed));
        assert_eq!(session.proof, None);
        assert_eq!(session.terminal, None);
        assert_eq!(session.owned_codex_listener, None);
        assert_eq!(
            session.native_continuity,
            chat::NativeContinuity::ReconnectOnly
        );
        let registry = registry.lock().unwrap();
        let predecessor = registry
            .session_lineage(canonical.id)
            .unwrap()
            .unwrap_or(crate::agent_execution::Lineage(canonical.id));
        assert_eq!(
            registry.session_lineage(session.id).unwrap(),
            Some(predecessor)
        );
    }
    assert!(
        successor.lock().unwrap().chats.is_empty(),
        "resume preparation must not launch a provider"
    );
    assert!(identity.record.holder.reaped() && !identity.record.root.is_current());
    assert_eq!(
        fs::read_to_string(root.join("prompts"))
            .unwrap()
            .lines()
            .count(),
        1,
        "cleanup and resume preparation must never replay the one explicit fixture prompt"
    );
    drop(lease);
}

/// A conversation with an open CLI view reopens after a daemon stop. An
/// ordinary exit closes the view with proof and retires the actor ("healthy").
/// One that ends between closing the provider and retiring its helper either
/// still stopped the view ("console-closed") or was killed first and left it
/// running ("console-alive"); the next daemon finishes that exit before any
/// client connects, so the saved pane reopens instead of waiting on a closed
/// owner. When that finish fails ("console-alive-retry"), the pane's resume
/// finishes it rather than attaching to the closed helper (#5841).
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn paired_conversation_reopens_after_an_ordinary_or_interrupted_exit() {
    paired_exit_cases(&[
        "healthy",
        "console-closed",
        "console-alive",
        "console-alive-retry",
        "retirement-refused",
        "retirement-refused-twice",
    ]);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_watched_chat_keeps_its_exact_console_until_the_retried_resume_starts() {
    paired_exit_cases(&["watched-retry"]);
}

fn paired_exit_cases(modes: &[&str]) {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let _helper_executable = retained_helper_executable();
    const MODE: &str = "CAGENTS_PAIRED_INTERRUPTED_EXIT_TEST";
    if std::env::var_os(MODE).is_none() {
        for mode in modes {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let root = directory.path();
            for path in [
                "home/.claude",
                "run",
                "data",
                "config",
                "cache",
                "bin",
                "project",
            ] {
                fs::create_dir_all(root.join(path)).unwrap();
            }
            let test = thread::current().name().unwrap().to_owned();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &test, "--nocapture"])
                .env_clear()
                .envs(crate::retained_fixture::owner_env())
                .env(
                    "CAGENTS_TEST_RETAINED_ACTOR_HELPER",
                    retained_helper_executable(),
                )
                .env(MODE, mode)
                .env("CAGENTS_RETAINED_ACTOR_FIXTURE", "1")
                .env("CAGENTS_HOLDER_ROOT", root)
                .env("HOME", root.join("home"))
                .env("CLAUDE_CONFIG_DIR", root.join("home/.claude"))
                .env("XDG_RUNTIME_DIR", root.join("run"))
                .env("XDG_DATA_HOME", root.join("data"))
                .env("XDG_CONFIG_HOME", root.join("config"))
                .env("XDG_CACHE_HOME", root.join("cache"))
                .env(
                    "PATH",
                    format!("{}:/usr/bin:/bin", root.join("bin").display()),
                )
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "paired interrupted exit mode={mode} failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return;
    }
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_HOLDER_ROOT").unwrap());
    let mode = std::env::var(MODE).unwrap();
    let interrupted = mode != "healthy";
    let console_survives = mode.starts_with("console-alive");
    let retry = mode == "console-alive-retry";
    let retirement_refused = mode.starts_with("retirement-refused");
    if mode == "watched-retry" {
        fs::write(root.join("persist-history"), "").unwrap();
    }
    install_provider(&root.join("bin/claude"));
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = |incarnation| HostSessionProof {
        host_session_id: HostSessionId::new("paired-interrupted-exit"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new(incarnation),
    };
    let first = proof("first");
    let lease = crate::daemon::HostLease::acquire(&paths, &first).unwrap();
    let registry_path = root.join("registry.sqlite3");
    let mut state = HostState::new(first.clone());
    state.enable_holder_recovery();
    state.install_model(super::super::model::Registry::at(&registry_path).unwrap());
    let host = Arc::new(HostLock::new(state));
    let notifications = super::super::notifications::Broker::start(
        &host,
        crate::notifications::Application::Cagents,
    )
    .unwrap();
    host.services()
        .set_notifications(Some(notifications.handle()));
    let launch = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        root.join("project"),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    let id = launch.id;
    start_execution(
        &host,
        0,
        launch,
        Arc::new(chat::protocol::ExecutionContext::capture(&root.join("project")).unwrap()),
    )
    .unwrap();
    let handle = host.lock().unwrap().chats[&id].handle();
    let identity = handle.actor_identity().unwrap();
    struct Cleanup(Vec<crate::daemon::holder_registry::Record>);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for owner in &self.0 {
                for process in [&owner.root, &owner.holder] {
                    if process.is_current() {
                        unsafe {
                            libc::kill(process.pid, libc::SIGKILL);
                        }
                    }
                }
            }
        }
    }
    let mut cleanup = Cleanup(vec![identity.record.clone()]);
    wait_until(
        || handle.attachment_snapshot().ready,
        "actor never initialized",
    );
    handle
        .command(chat::Command::Prompt {
            text: "One explicit turn before the interrupted exit".into(),
            attachments: Vec::new(),
            mode: chat::PromptMode::Send,
        })
        .unwrap();
    // The provider's marker follows its result frame, which the actor may not
    // have read yet; the second prompt below is refused until the turn ends.
    wait_until(
        || {
            root.join("provider-done").exists()
                && handle.confirmed_session_id().is_some()
                && handle.is_idle()
        },
        "fixture provider never confirmed its completed conversation",
    );
    let mut confirmed_source = host.lock().unwrap().chats[&id].session();
    confirmed_source.launch.session_id = handle.confirmed_session_id();
    // Pair the console the way an execution console is published.
    let recipe = crate::model::LaunchRecipe {
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: root.join("project"),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    host.lock()
        .unwrap()
        .chats
        .get_mut(&id)
        .unwrap()
        .console_recipe = Some(recipe.clone());
    let terminal =
        crate::terminal_ipc::TerminalDescriptor::relaunchable(id, recipe.clone(), None).session;
    let (descriptor, console) = super::super::state::spawn_terminal_view_owned(
        &host,
        0,
        terminal,
        Default::default(),
        None,
        true,
    )
    .unwrap();
    let pair = console.holder_identity().unwrap().clone();
    cleanup.0.push(pair.clone());
    let mut saved = confirmed_source.clone();
    saved.terminal = Some(Box::new(descriptor.session));
    handle
        .update_native_source(saved.clone(), Some(recipe), Some(pair.clone()))
        .unwrap();
    {
        let mut state = host.lock().unwrap();
        let record = state.chats.get_mut(&id).unwrap();
        record.set_session_for_test(saved.clone());
        record.paired_terminal = Some(console.clone());
    }
    retained_actor::register_ownership(&host, &handle, &saved).unwrap();
    if mode == "watched-retry" {
        let phone = 17;
        let _reader = host.lock().unwrap().register_client(phone);
        let _window = host.lock().unwrap().register_client(18);
        process_inner(
            &host,
            phone,
            ClientRequest::ChatAttach {
                session: saved.clone(),
            },
        )
        .unwrap();
        host.lock()
            .unwrap()
            .watch_mobile(phone, crate::terminal_ipc::MobileWatch::Conversation(id))
            .unwrap();
        handle.close().unwrap();
        wait_until(|| handle.is_completed(), "provider did not stop");
        let prepare = || {
            process_inner(
                &host,
                18,
                ClientRequest::ChatPrepareResume {
                    source: saved.clone(),
                },
            )
        };
        // The first attempt cannot prove the console closed, so both records
        // must still identify the exact owners for the next attempt.
        retained_actor::paired_close_fault::arm(id);
        let refusal = prepare().unwrap_err();
        assert!(
            refusal
                .message
                .contains(retained_actor::paired_close_fault::REFUSAL),
            "{refusal:?}"
        );
        assert!(pair.holder.is_current());
        assert!(host.watchers().mobile_follows(id));

        let ServerResponse::ChatResumePrepared { session } = prepare().unwrap() else {
            panic!("the paired chat did not prepare its retry");
        };
        assert_ne!(session.id, id);
        assert!(console.is_completed());
        assert!(crate::terminal::holder::cleanup::confirmed_owner(&pair, &first).unwrap());
        {
            let state = host.lock().unwrap();
            assert!(state.terminals[&id].handle.same_worker(&console));
            assert!(state.chats[&id].handle().same_attachment(&handle));
        }
        assert!(host.watchers().mobile_follows(id));

        let ServerResponse::ChatAttached { session, .. } = process_inner(
            &host,
            18,
            ClientRequest::ChatStart {
                session,
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            },
        )
        .unwrap() else {
            panic!("the window did not resume the paired chat");
        };
        assert_eq!(session.launch.session_id, saved.launch.session_id);
        {
            let state = host.lock().unwrap();
            assert!(!state.chats.contains_key(&id));
            assert!(!state.terminals.contains_key(&id));
            assert!(state.chats.contains_key(&session.id));
        }
        assert!(!host.watchers().mobile_follows(id));
        super::super::finish_chat_shutdown(&host).unwrap();
        return;
    }
    // When interrupted, the second turn's outcomes cannot commit, so the exit
    // closes the provider but cannot retire its helper.
    let fault = rusqlite::Connection::open(&registry_path).unwrap();
    if interrupted {
        fault.execute_batch("CREATE TRIGGER reject_exit_commit BEFORE INSERT ON native_actor_cursors BEGIN SELECT RAISE(ABORT, 'fixture exit commit failure'); END;").unwrap();
    }
    fs::remove_file(root.join("provider-done")).unwrap();
    let outcome_clock = || {
        handle
            .retained_outcome_clock_until(Instant::now() + Duration::from_secs(2))
            .map(|(_, latest)| latest)
    };
    let journaled_before = outcome_clock().unwrap();
    handle
        .command(chat::Command::Prompt {
            text: "A second turn before the exit".into(),
            attachments: Vec::new(),
            mode: chat::PromptMode::Send,
        })
        .unwrap();
    // The provider's marker follows its result frame, which the actor may not
    // have read yet. Exit only once the actor has journaled the turn's outcome.
    wait_until(
        || {
            root.join("provider-done").exists()
                && outcome_clock().is_ok_and(|latest| latest > journaled_before)
        },
        "the actor never journaled its second turn's outcome",
    );
    if console_survives {
        // Killed right after closing the provider, before its CLI view or
        // its final outcomes were dealt with.
        host.lock().unwrap().graceful_shutdown();
        handle.close().unwrap();
        console.preserve_for_restart().unwrap();
        assert!(
            pair.holder.is_current(),
            "the console must outlive this exit"
        );
    } else {
        let mut error = None;
        assert!(super::super::finish_shutdown_owners(
            &host, &mut error, false
        ));
        if interrupted {
            let error = error.unwrap_or_else(|| {
                panic!(
                    "the unfinished retirement must be reported; provider trace:\n{}",
                    fs::read_to_string(root.join("provider-trace.jsonl")).unwrap_or_default()
                )
            });
            assert!(
                error.to_string().contains("fixture exit commit failure"),
                "{error}"
            );
        } else {
            assert!(error.is_none(), "{error:?}");
        }
        assert!(
            pair.holder.reaped() && !pair.root.is_current(),
            "ordinary exit must stop the paired console"
        );
        assert!(
            crate::terminal::holder::cleanup::confirmed_owner(&pair, &first).unwrap(),
            "ordinary exit must leave proof the paired console closed"
        );
    }
    fault
        .execute_batch("DROP TRIGGER IF EXISTS reject_exit_commit;")
        .unwrap();
    drop(fault);
    assert!(
        !identity.record.root.is_current(),
        "the exit closes the provider"
    );
    if interrupted {
        assert!(
            identity.record.holder.is_current(),
            "the interrupted exit must leave an unretired helper"
        );
    }
    let old_host = Arc::downgrade(&host);
    let old_proxy_alive = handle.resource_lifetime();
    drop((handle, console, notifications, host, lease));
    wait_until(
        || old_host.strong_count() == 0 && !old_proxy_alive(),
        "the exiting daemon did not detach from its helper",
    );
    let next = proof("successor");
    let _next_lease = crate::daemon::HostLease::acquire(&paths, &next).unwrap();
    let mut state = HostState::new(next.clone());
    state.enable_holder_recovery();
    state.install_model(super::super::model::Registry::at(&registry_path).unwrap());
    let successor = Arc::new(HostLock::new(state));
    let notifications = super::super::notifications::Broker::start(
        &successor,
        crate::notifications::Application::Cagents,
    )
    .unwrap();
    successor
        .services()
        .set_notifications(Some(notifications.handle()));
    // The reconciliation a daemon runs before its listener admits a client.
    retained_actor::reconcile_previous_boot_history(&successor).unwrap();
    super::super::state::restore_orphaned_holders(&successor).unwrap();
    if retry {
        retained_actor::paired_close_fault::arm(id);
    }
    // The helper retires, but its receipt is not committed: once, so startup
    // finishes it afterwards, or twice, so the pane's resume does.
    let retirement_fault = retirement_refused.then(|| {
        let fault = rusqlite::Connection::open(&registry_path).unwrap();
        fault.execute_batch("CREATE TRIGGER reject_exit_retirement BEFORE INSERT ON native_actor_retirements BEGIN SELECT RAISE(ABORT, 'fixture exit retirement commit failure'); END;").unwrap();
        fault
    });
    let commit_again = || {
        if let Some(fault) = &retirement_fault {
            fault
                .execute_batch("DROP TRIGGER IF EXISTS reject_exit_retirement;")
                .unwrap();
        }
    };
    super::restore_orphaned_native(&successor, &[]).unwrap();
    if retirement_refused {
        assert!(
            successor.lock().unwrap().chats[&id]
                .handle()
                .is_close_only()
        );
        wait_until(
            || {
                matches!(
                    chat::runtime::Handle::inspect_retained_retirement(&identity.record, &next),
                    Ok(chat::runtime::RetirementInspection::Verified(_))
                )
            },
            "the closed helper never retired",
        );
        if mode == "retirement-refused" {
            commit_again();
        }
    }
    // One chat that cannot be finished never fails startup for the others.
    retained_actor::reconcile_retired_actors(&successor).unwrap();
    commit_again();
    // Startup's finish takes bounded waits, such as the paired console's
    // close receipt, which a loaded computer can outlast; `retry` forces that.
    // A failed finish may keep only a cleanup attachment of the closed helper,
    // never a live conversation, and the pane's resume then finishes it.
    let resume = || {
        let ServerResponse::ChatResumePrepared { session } = process_inner(
            &successor,
            17,
            ClientRequest::ChatPrepareResume {
                source: saved.clone(),
            },
        )
        .unwrap() else {
            panic!("the saved paired pane must reopen its conversation");
        };
        session
    };
    let left_for_cleanup = {
        let state = successor.lock().unwrap();
        for (chat, record) in &state.chats {
            assert!(
                *chat == id
                    && record.handle().is_close_only()
                    && record.handle().is_completed()
                    && !record.handle().owns_work(),
                "a closed helper must not be adopted as a live conversation: \
                 chat={chat} close_only={} completed={} owns_work={}",
                record.handle().is_close_only(),
                record.handle().is_completed(),
                record.handle().owns_work(),
            );
        }
        assert!(state.chat_spawning.is_empty());
        !state.chats.is_empty()
    };
    if retirement_refused {
        assert_eq!(left_for_cleanup, mode == "retirement-refused-twice");
    } else if retry {
        assert!(
            !retained_actor::paired_close_fault::take(id),
            "startup's finish must reach the paired close the fault fails"
        );
        assert!(
            left_for_cleanup,
            "a failed startup finish keeps its cleanup attachment"
        );
    } else if left_for_cleanup {
        // A healthy exit was retired by its own daemon; nothing is finished.
        assert!(interrupted, "a retired actor must leave no attachment");
        eprintln!("startup's finish of the interrupted exit failed; the resume retries it");
    }
    let resumed = left_for_cleanup.then(resume);
    {
        let state = successor.lock().unwrap();
        assert!(
            state.chats.is_empty(),
            "the finished exit must leave no attachment"
        );
        assert!(
            !state.terminals.contains_key(&id),
            "the paired console must end with its actor"
        );
        assert!(state.chat_spawning.is_empty());
    }
    wait_until(
        || !identity.record.holder.is_current() && !pair.holder.is_current(),
        "the finished helper and its console must exit",
    );
    let registry = super::super::agent_execution::registry(&successor).unwrap();
    let retired = registry
        .lock()
        .unwrap()
        .native_actor_retirement(identity.instance)
        .unwrap()
        .expect("the next daemon must durably retire the exact actor");
    assert_eq!(retired.owner(), &identity.record);
    let confirmed = retired
        .confirmed_session()
        .expect("retirement names the conversation")
        .to_owned();
    assert_eq!(
        confirmed_source.launch.session_id.as_deref(),
        Some(confirmed.as_str())
    );
    let session = resumed.unwrap_or_else(resume);
    assert!(chat::is_retained_resume_successor(&saved, &session));
    assert_eq!(
        session.launch.session_id.as_deref(),
        Some(confirmed.as_str())
    );
    assert!(successor.lock().unwrap().chats.is_empty());
    assert_eq!(
        fs::read_to_string(root.join("prompts"))
            .unwrap()
            .lines()
            .count(),
        2,
        "finishing the exit must never replay an explicit prompt"
    );
}

#[test]
fn unattached_claude_cleanup_refuses_unsupported_protocol_before_reservation() {
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("unsupported-claude-close"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new("current"),
    };
    let source = Session {
        id: TerminalId::new(),
        launch: chat::Launch {
            provider: Provider::Claude,
            recipe: crate::model::LaunchRecipe {
                program: "/not-a-real-provider".into(),
                arguments: Vec::new(),
                working_directory: "/var/tmp".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        },
        proof: Some(proof.clone()),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: chat::NativeContinuity::RetainedClaudeActor { protocol: 1 },
    };
    let host = Arc::new(HostLock::new(HostState::new(proof)));
    assert!(
        super::native_cleanup::close_retained(&host, &source)
            .is_err_and(|error| error.contains("protocol is unsupported"))
    );
    let state = host.lock().unwrap();
    assert!(state.chat_spawning.is_empty());
    assert!(state.chats.is_empty());
    assert!(state.native_closing.is_empty());
}

/// Kills an actor the way a crash takes it down with its daemon, helper
/// first. A helper still alive when its provider dies terminates the
/// provider's whole process group, which would remove a survivor the test
/// means to leave behind.
fn kill_helper_then_provider(record: &crate::daemon::holder_registry::Record) {
    for process in [&record.holder, &record.root] {
        unsafe {
            libc::kill(process.pid, libc::SIGKILL);
        }
        wait_until(|| !process.is_current(), "the killed actor never exited");
    }
}

/// A same-boot actor that died without writing retirement grants disk resume
/// only once its helper, its provider and every process left in either's
/// process group or session are gone. A survivor in the provider's group
/// refuses, and its exit then allows exactly one proved successor.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn abandoned_claude_actor_resumes_only_without_a_surviving_group_member() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let _helper_executable = retained_helper_executable();
    const MODE: &str = "CAGENTS_ABANDONED_CLAUDE_RESUME_TEST";
    if std::env::var_os(MODE).is_none() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let root = directory.path();
        for path in [
            "home/.claude",
            "run",
            "data",
            "config",
            "cache",
            "bin",
            "project",
        ] {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        let test = thread::current().name().unwrap().to_owned();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env_clear()
            .envs(crate::retained_fixture::owner_env())
            .env(
                "CAGENTS_TEST_RETAINED_ACTOR_HELPER",
                retained_helper_executable(),
            )
            .env(MODE, "1")
            .env("CAGENTS_RETAINED_ACTOR_FIXTURE", "1")
            .env("CAGENTS_HOLDER_ROOT", root)
            .env("HOME", root.join("home"))
            .env("CLAUDE_CONFIG_DIR", root.join("home/.claude"))
            .env("XDG_RUNTIME_DIR", root.join("run"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", root.join("bin").display()),
            )
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "abandoned resume fixture failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_HOLDER_ROOT").unwrap());
    install_provider(&root.join("bin/claude"));
    // The provider leaves a process in its group. The successful prepare
    // after that process exits is the same proof as an actor that left
    // nothing behind: the survivor's refusal changes no state.
    fs::write(root.join("leave-survivor"), "").unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = |incarnation| HostSessionProof {
        host_session_id: HostSessionId::new("abandoned-resume-fixture"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new(incarnation),
    };
    let first = proof("first");
    let lease = crate::daemon::HostLease::acquire(&paths, &first).unwrap();
    let registry_path = root.join("registry.sqlite3");
    let mut state = HostState::new(first.clone());
    state.enable_holder_recovery();
    state.install_model(super::super::model::Registry::at(&registry_path).unwrap());
    let host = Arc::new(HostLock::new(state));
    let launch = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        root.join("project"),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    let id = launch.id;
    start_execution(
        &host,
        0,
        launch,
        Arc::new(chat::protocol::ExecutionContext::capture(&root.join("project")).unwrap()),
    )
    .unwrap();
    let handle = host.lock().unwrap().chats[&id].handle();
    let identity = handle.actor_identity().unwrap();
    struct Cleanup(crate::daemon::holder_registry::Record, std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for process in [&self.0.root, &self.0.holder] {
                if process.is_current() {
                    unsafe {
                        libc::kill(process.pid, libc::SIGKILL);
                    }
                }
            }
            if let Ok(pid) = fs::read_to_string(self.1.join("survivor-pid")) {
                unsafe {
                    libc::kill(pid.trim().parse().unwrap(), libc::SIGKILL);
                }
            }
        }
    }
    let _cleanup = Cleanup(identity.record.clone(), root.clone());
    wait_until(
        || handle.attachment_snapshot().ready,
        "actor never initialized",
    );
    handle
        .command(chat::Command::Prompt {
            text: "One explicit turn before the actor is abandoned".into(),
            attachments: Vec::new(),
            mode: chat::PromptMode::Send,
        })
        .unwrap();
    wait_until(
        || root.join("provider-done").exists() && handle.confirmed_session_id().is_some(),
        "fixture provider never confirmed its completed conversation",
    );
    let mut confirmed = None;
    wait_until(
        || {
            let (response, _, _) =
                super::super::client::process_request(&host, 17, ClientRequest::ChatList).unwrap();
            let ServerResponse::ChatListed { sessions } = response else {
                panic!("public metadata did not return chat inventory");
            };
            confirmed = sessions.into_iter().find(|session| {
                session.id == id
                    && session.launch.session_id.is_some()
                    && session.launch.session_id == handle.confirmed_session_id()
            });
            confirmed.is_some()
        },
        "public inventory never published its provider-confirmed descriptor",
    );
    let confirmed = confirmed.unwrap();
    // The daemon and the actor die together without any retirement: nothing
    // writes a receipt, as when a crash takes both down.
    drop(handle);
    drop(host);
    drop(lease);
    kill_helper_then_provider(&identity.record);
    let next = proof("successor");
    let _lease = crate::daemon::HostLease::acquire(&paths, &next).unwrap();
    let mut state = HostState::new(next.clone());
    state.enable_holder_recovery();
    state.install_model(super::super::model::Registry::at(&registry_path).unwrap());
    let successor = Arc::new(HostLock::new(state));
    let registry = super::super::agent_execution::registry(&successor).unwrap();
    assert!(
        registry
            .lock()
            .unwrap()
            .native_actor_retirement(identity.instance)
            .unwrap()
            .is_none(),
        "the fixture must exercise an actor with no retirement at all"
    );
    let prepare = || {
        process_inner(
            &successor,
            17,
            ClientRequest::ChatPrepareResume {
                source: confirmed.clone(),
            },
        )
    };
    let pid: i32 = fs::read_to_string(root.join("survivor-pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let refused = prepare()
        .expect_err("a process left in the provider's group may still write the conversation");
    assert!(
        refused.message.contains("without verified retirement"),
        "{}",
        refused.message
    );
    // A window that comes back rejoins what runs and starts nothing. It
    // learns that the conversation stopped once that is certain. The end of a
    // login session takes the helper's record too.
    use crate::daemon::holder_registry::{self as holders, Kind};
    let record = holders::socket(&holders::directory(Kind::Native).unwrap(), confirmed.id)
        .with_extension("json");
    let away = root.join("holder-record");
    fs::rename(&record, &away).unwrap();
    let _window = successor.lock().unwrap().register_client(17);
    let rejoin = || {
        upgrade_resolution::resolve_existing(&successor, 17, &confirmed)
            .expect_err("nothing hosts the conversation")
    };
    let unknown = rejoin();
    assert_eq!(unknown.code, ProtocolErrorCode::TerminalUnavailable);
    assert!(unknown.retryable);
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
    wait_until(
        || !Path::new(&format!("/proc/{pid}")).exists(),
        "the survivor never exited",
    );
    let stopped = rejoin();
    assert_eq!(
        stopped.code,
        ProtocolErrorCode::TerminalNotFound,
        "{}",
        stopped.message
    );
    assert!(stopped.retryable);
    assert!(
        successor.lock().unwrap().chats.is_empty(),
        "rejoining must not launch a provider"
    );
    fs::rename(&away, &record).unwrap();
    let ServerResponse::ChatResumePrepared { session } = prepare().unwrap() else {
        panic!("a proved abandoned actor must prepare its exact saved conversation");
    };
    assert_ne!(session.id, confirmed.id);
    assert_eq!(session.launch, confirmed.launch);
    assert_eq!(session.proof, None);
    assert_eq!(
        session.native_continuity,
        chat::NativeContinuity::ReconnectOnly
    );
    assert!(
        successor.lock().unwrap().chats.is_empty(),
        "resume preparation must not launch a provider"
    );
    assert_eq!(
        fs::read_to_string(root.join("prompts"))
            .unwrap()
            .lines()
            .count(),
        1,
        "nothing the abandoned actor held is resubmitted"
    );
}

/// #2484: a retained Claude actor killed in this boot leaves no verified
/// retirement, and its pane's Close refused every time. It closes once its
/// helper, its provider and everything in their process groups and sessions
/// are gone, and a survivor keeps the refusal, saying what still runs.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_same_boot_claude_actor_killed_without_retirement_closes_once_nothing_survives() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let _helper_executable = retained_helper_executable();
    const MODE: &str = "CAGENTS_ABANDONED_CLAUDE_CLOSE_TEST";
    if std::env::var_os(MODE).is_none() {
        for mode in ["abandoned", "survivor", "open", "paired", "settled"] {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let root = directory.path();
            for path in [
                "home/.claude",
                "run",
                "data",
                "config",
                "cache",
                "bin",
                "project",
            ] {
                fs::create_dir_all(root.join(path)).unwrap();
            }
            let test = thread::current().name().unwrap().to_owned();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &test, "--nocapture"])
                .env_clear()
                .envs(crate::retained_fixture::owner_env())
                .env(
                    "CAGENTS_TEST_RETAINED_ACTOR_HELPER",
                    retained_helper_executable(),
                )
                .env(MODE, mode)
                .env("CAGENTS_RETAINED_ACTOR_FIXTURE", "1")
                .env("CAGENTS_HOLDER_ROOT", root)
                .env("HOME", root.join("home"))
                .env("CLAUDE_CONFIG_DIR", root.join("home/.claude"))
                .env("XDG_RUNTIME_DIR", root.join("run"))
                .env("XDG_DATA_HOME", root.join("data"))
                .env("XDG_CONFIG_HOME", root.join("config"))
                .env("XDG_CACHE_HOME", root.join("cache"))
                .env(
                    "PATH",
                    format!("{}:/usr/bin:/bin", root.join("bin").display()),
                )
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "abandoned close mode={mode} failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return;
    }
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_HOLDER_ROOT").unwrap());
    let mode = std::env::var(MODE).unwrap();
    let survivor = mode == "survivor";
    install_provider(&root.join("bin/claude"));
    if survivor || mode == "open" {
        fs::write(root.join("leave-survivor"), "").unwrap();
    }
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = |incarnation| HostSessionProof {
        host_session_id: HostSessionId::new("abandoned-close-fixture"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new(incarnation),
    };
    let first = proof("first");
    let lease = crate::daemon::HostLease::acquire(&paths, &first).unwrap();
    let registry_path = root.join("registry.sqlite3");
    let mut state = HostState::new(first.clone());
    state.enable_holder_recovery();
    state.install_model(super::super::model::Registry::at(&registry_path).unwrap());
    let host = Arc::new(HostLock::new(state));
    let launch = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        root.join("project"),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    let id = launch.id;
    start_execution(
        &host,
        0,
        launch,
        Arc::new(chat::protocol::ExecutionContext::capture(&root.join("project")).unwrap()),
    )
    .unwrap();
    let handle = host.lock().unwrap().chats[&id].handle();
    let identity = handle.actor_identity().unwrap();
    struct Cleanup(crate::daemon::holder_registry::Record, std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for process in [&self.0.root, &self.0.holder] {
                if process.is_current() {
                    unsafe {
                        libc::kill(process.pid, libc::SIGKILL);
                    }
                }
            }
            if let Ok(pid) = fs::read_to_string(self.1.join("survivor-pid")) {
                unsafe {
                    libc::kill(pid.trim().parse().unwrap(), libc::SIGKILL);
                }
            }
        }
    }
    let _cleanup = Cleanup(identity.record.clone(), root.clone());
    wait_until(
        || handle.attachment_snapshot().ready,
        "actor never initialized",
    );
    handle
        .command(chat::Command::Prompt {
            text: "One explicit turn before the actor is abandoned".into(),
            attachments: Vec::new(),
            mode: chat::PromptMode::Send,
        })
        .unwrap();
    wait_until(
        || root.join("provider-done").exists() && handle.confirmed_session_id().is_some(),
        "fixture provider never confirmed its completed conversation",
    );
    let mut confirmed = None;
    wait_until(
        || {
            let (response, _, _) =
                super::super::client::process_request(&host, 17, ClientRequest::ChatList).unwrap();
            let ServerResponse::ChatListed { sessions } = response else {
                panic!("public metadata did not return chat inventory");
            };
            confirmed = sessions.into_iter().find(|session| {
                session.id == id
                    && session.launch.session_id.is_some()
                    && session.launch.session_id == handle.confirmed_session_id()
            });
            confirmed.is_some()
        },
        "public inventory never published its provider-confirmed descriptor",
    );
    let confirmed = confirmed.unwrap();
    if mode == "paired" {
        // Its console is paired the way an execution console is published,
        // and then only the helper dies, while the pane is open: nothing of
        // the conversation runs but the console's own worker.
        let recipe = crate::model::LaunchRecipe {
            program: "/bin/cat".into(),
            arguments: Vec::new(),
            working_directory: root.join("project"),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        host.lock()
            .unwrap()
            .chats
            .get_mut(&id)
            .unwrap()
            .console_recipe = Some(recipe.clone());
        let terminal =
            crate::terminal_ipc::TerminalDescriptor::relaunchable(id, recipe.clone(), None).session;
        let (descriptor, console) = super::super::state::spawn_terminal_view_owned(
            &host,
            0,
            terminal,
            Default::default(),
            None,
            true,
        )
        .unwrap();
        let pair = console.holder_identity().unwrap().clone();
        let _console = Cleanup(pair.clone(), root.clone());
        let mut saved = host.lock().unwrap().chats[&id].session();
        saved.launch.session_id = handle.confirmed_session_id();
        saved.terminal = Some(Box::new(descriptor.session));
        handle
            .update_native_source(saved.clone(), Some(recipe), Some(pair.clone()))
            .unwrap();
        {
            let mut state = host.lock().unwrap();
            let record = state.chats.get_mut(&id).unwrap();
            record.set_session_for_test(saved.clone());
            record.paired_terminal = Some(console.clone());
        }
        retained_actor::register_ownership(&host, &handle, &saved).unwrap();
        drop(handle);
        unsafe { libc::kill(identity.record.holder.pid, libc::SIGKILL) };
        wait_until(
            || !identity.record.holder.is_current() && !identity.record.root.is_current(),
            "the helper and its provider never exited",
        );
        process(&host, 0, ClientRequest::ChatClose { chat_id: id })
            .expect_err("a dead helper answers no attached close");
        super::close_retained_from_pane(&host, &saved)
            .expect("a paired pane whose helper died closes when nothing of it runs");
        let state = host.lock().unwrap();
        assert!(state.chats.is_empty());
        assert!(!state.terminals.contains_key(&saved.terminal.unwrap().id));
        drop(state);
        assert!(
            !pair.root.is_current(),
            "closing the pane closes its paired console"
        );
        return;
    }
    if mode == "settled" {
        // Nobody closes it: the daemon finds the helper dead, and the window
        // showing the conversation loses its connection, so it opens the
        // conversation again.
        let window = {
            let mut state = host.lock().unwrap();
            let window = state.register_client(17);
            state.chats[&id].stream().subscribers.insert(17, false);
            window
        };
        assert!(!retained_actor::settle_lost_helpers(&host));
        assert!(
            host.lock().unwrap().chats.contains_key(&id),
            "a conversation whose helper runs is left alone"
        );
        unsafe { libc::kill(identity.record.holder.pid, libc::SIGKILL) };
        wait_until(
            || !identity.record.holder.is_current() && !identity.record.root.is_current(),
            "the helper and its provider never exited",
        );
        wait_until(|| handle.lost_helper(), "the loss was never noticed");
        drop(handle);
        assert!(!window.is_closed());
        assert!(!retained_actor::settle_lost_helpers(&host));
        assert!(host.lock().unwrap().chats.is_empty());
        assert!(window.is_closed());
        // The conversation starts again where it was, from what the provider
        // saved of it.
        let saved = root.join("home/.claude/projects").join(
            confirmed
                .launch
                .recipe
                .working_directory
                .to_str()
                .unwrap()
                .replace(|character: char| !character.is_ascii_alphanumeric(), "-"),
        );
        fs::create_dir_all(&saved).unwrap();
        fs::write(
            saved.join(format!(
                "{}.jsonl",
                confirmed.launch.session_id.as_deref().unwrap()
            )),
            "{}\n",
        )
        .unwrap();
        let ServerResponse::ChatResumePrepared { session } = process(
            &host,
            0,
            ClientRequest::ChatPrepareResume {
                source: confirmed.clone(),
            },
        )
        .unwrap() else {
            panic!("expected a prepared resume");
        };
        assert_eq!(session.launch.session_id, confirmed.launch.session_id);
        let reopened = session.id;
        start_execution(
            &host,
            0,
            session,
            Arc::new(chat::protocol::ExecutionContext::capture(&root.join("project")).unwrap()),
        )
        .expect("a conversation whose helper died can be opened again");
        let successor = host.lock().unwrap().chats[&reopened].handle();
        assert_ne!(successor.actor_identity().unwrap(), identity);
        process(&host, 0, ClientRequest::ChatClose { chat_id: reopened }).unwrap();
        return;
    }
    if mode == "open" {
        // Only the helper dies, while the pane is open in this daemon. Claude
        // reads end of input and exits after it, but the tool it started runs
        // on in their group and session.
        drop(handle);
        unsafe { libc::kill(identity.record.holder.pid, libc::SIGKILL) };
        wait_until(
            || !identity.record.holder.is_current() && !identity.record.root.is_current(),
            "the helper and its provider never exited",
        );
        // The pane's Close asks its attachment first, then the retained
        // close; both name what runs, in the same words.
        let attached = || process(&host, 0, ClientRequest::ChatClose { chat_id: id });
        let close = || super::close_retained_from_pane(&host, &confirmed);
        let refused = attached().expect_err("its provider still runs").message;
        assert_eq!(close().expect_err("its tool still runs"), refused);
        assert!(
            refused.contains("is still running for this conversation"),
            "{refused}"
        );
        let found = super::lost_processes(&host, &confirmed, &[]).unwrap();
        let tool: i32 = fs::read_to_string(root.join("survivor-pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            found
                .iter()
                .any(|process| process.process.pid == tool && process.proved),
            "{tool} missing from {found:?}"
        );
        assert_eq!(
            super::lost_processes(&host, &confirmed, &super::shown(&found)).unwrap(),
            []
        );
        attached().expect_err("a dead helper answers no attached close");
        close().expect("an open pane whose helper died closes once nothing of it runs");
        assert!(host.lock().unwrap().chats.is_empty());
        return;
    }
    // The daemon and the actor die together without any retirement: nothing
    // writes a receipt, as when a crash takes both down.
    drop(handle);
    drop(host);
    drop(lease);
    kill_helper_then_provider(&identity.record);
    let next = proof("successor");
    let _lease = crate::daemon::HostLease::acquire(&paths, &next).unwrap();
    let mut state = HostState::new(next.clone());
    state.enable_holder_recovery();
    state.install_model(super::super::model::Registry::at(&registry_path).unwrap());
    let successor = Arc::new(HostLock::new(state));
    let registry = super::super::agent_execution::registry(&successor).unwrap();
    assert!(
        registry
            .lock()
            .unwrap()
            .native_actor_retirement(identity.instance)
            .unwrap()
            .is_none(),
        "the fixture must exercise an actor with no retirement at all"
    );
    let close = || super::close_retained_from_pane(&successor, &confirmed);
    if survivor {
        let pid: i32 = fs::read_to_string(root.join("survivor-pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let refused = close().expect_err("a process left in the provider's group still runs");
        assert!(
            refused.contains("is still running for this conversation"),
            "{refused}"
        );
        // The pane names it as the conversation's, and the person ends it
        // from there.
        let found = super::lost_processes(&successor, &confirmed, &[]).unwrap();
        assert!(
            found
                .iter()
                .any(|process| process.process.pid == pid && process.proved),
            "{found:?}"
        );
        assert!(
            super::lost_processes(&successor, &confirmed, &super::shown(&found))
                .unwrap()
                .iter()
                .all(|process| process.process.pid != pid)
        );
        wait_until(
            || !Path::new(&format!("/proc/{pid}")).exists(),
            "the survivor never exited",
        );
    }
    close().expect("an actor proved gone closes without its retirement");
    assert!(successor.lock().unwrap().chats.is_empty());
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn unnamed_claude_card_resumes_only_what_its_ended_actor_confirmed() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let _helper_executable = retained_helper_executable();
    const MODE: &str = "CAGENTS_UNNAMED_CLAUDE_RESUME_TEST";
    if std::env::var_os(MODE).is_none() {
        for mode in ["unconfirmed", "confirmed", "abandoned"] {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let root = directory.path();
            for path in [
                "home/.claude",
                "run",
                "data",
                "config",
                "cache",
                "bin",
                "project",
            ] {
                fs::create_dir_all(root.join(path)).unwrap();
            }
            let test = thread::current().name().unwrap().to_owned();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &test, "--nocapture"])
                .env_clear()
                .envs(crate::retained_fixture::owner_env())
                .env(
                    "CAGENTS_TEST_RETAINED_ACTOR_HELPER",
                    retained_helper_executable(),
                )
                .env(MODE, mode)
                .env("CAGENTS_RETAINED_ACTOR_FIXTURE", "1")
                .env("CAGENTS_HOLDER_ROOT", root)
                .env("HOME", root.join("home"))
                .env("CLAUDE_CONFIG_DIR", root.join("home/.claude"))
                .env("XDG_RUNTIME_DIR", root.join("run"))
                .env("XDG_DATA_HOME", root.join("data"))
                .env("XDG_CONFIG_HOME", root.join("config"))
                .env("XDG_CACHE_HOME", root.join("cache"))
                .env(
                    "PATH",
                    format!("{}:/usr/bin:/bin", root.join("bin").display()),
                )
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "unnamed resume mode={mode} failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return;
    }
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_HOLDER_ROOT").unwrap());
    let mode = std::env::var(MODE).unwrap();
    install_provider(&root.join("bin/claude"));
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = |incarnation| HostSessionProof {
        host_session_id: HostSessionId::new("unnamed-resume-fixture"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new(incarnation),
    };
    let registry_path = root.join("registry.sqlite3");
    let start_host = |proof: HostSessionProof| {
        let mut state = HostState::new(proof);
        state.enable_holder_recovery();
        state.install_model(super::super::model::Registry::at(&registry_path).unwrap());
        let host = Arc::new(HostLock::new(state));
        let notifications = super::super::notifications::Broker::start(
            &host,
            crate::notifications::Application::Cagents,
        )
        .unwrap();
        host.services()
            .set_notifications(Some(notifications.handle()));
        (host, notifications)
    };
    let first = proof("first");
    let lease = crate::daemon::HostLease::acquire(&paths, &first).unwrap();
    let (host, notifications) = start_host(first);
    let launch = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        root.join("project"),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    let id = launch.id;
    start_execution(
        &host,
        0,
        launch,
        Arc::new(chat::protocol::ExecutionContext::capture(&root.join("project")).unwrap()),
    )
    .unwrap();
    let handle = host.lock().unwrap().chats[&id].handle();
    let identity = handle.actor_identity().unwrap();
    struct Cleanup(crate::daemon::holder_registry::Record);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for process in [&self.0.root, &self.0.holder] {
                if process.is_current() {
                    unsafe {
                        libc::kill(process.pid, libc::SIGKILL);
                    }
                }
            }
        }
    }
    let _cleanup = Cleanup(identity.record.clone());
    wait_until(
        || handle.attachment_snapshot().ready,
        "actor never initialized",
    );
    // The card saved the descriptor before its provider named anything, as a
    // card does whose UI never saw the conversation ID.
    let unnamed = host.lock().unwrap().chats[&id].session();
    assert!(unnamed.has_unnamed_retained_actor());
    process(
        &host,
        0,
        ClientRequest::ChatCommand {
            chat_id: id,
            command: chat::Command::SetPermissionMode {
                mode: "plan".into(),
            },
        },
    )
    .unwrap();
    wait_until(
        || handle.permission_mode().as_deref() == Some("plan"),
        "the permission mode never changed",
    );
    let mut conversation = None;
    if mode != "unconfirmed" {
        handle
            .command(chat::Command::Prompt {
                text: "One turn the card never learned the ID of".into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            })
            .unwrap();
        wait_until(
            || root.join("provider-done").exists() && handle.confirmed_session_id().is_some(),
            "fixture provider never confirmed its conversation",
        );
        conversation = handle.confirmed_session_id();
    }
    drop(handle);
    if mode == "abandoned" {
        // The daemon and the actor die together after it confirmed a
        // conversation, so no retirement records which one.
        drop(notifications);
        drop(host);
        drop(lease);
        kill_helper_then_provider(&identity.record);
    } else {
        // An ordinary close retires the actor with a verified receipt that
        // records the conversation it confirmed, if any.
        process(&host, 0, ClientRequest::ChatClose { chat_id: id }).unwrap();
        drop(notifications);
        drop(host);
        drop(lease);
    }
    wait_until(
        || !identity.record.holder.is_current() && !identity.record.root.is_current(),
        "the ended actor never exited",
    );
    let next = proof("successor");
    let _lease = crate::daemon::HostLease::acquire(&paths, &next).unwrap();
    let (successor, _notifications) = start_host(next);
    let prepared = process_inner(
        &successor,
        17,
        ClientRequest::ChatPrepareResume {
            source: unnamed.clone(),
        },
    );
    if mode == "abandoned" {
        let refused = prepared
            .expect_err("an actor that may have confirmed a conversation never starts a new one");
        assert!(
            refused
                .message
                .contains("without a retirement that records which conversation"),
            "{}",
            refused.message
        );
        return;
    }
    let ServerResponse::ChatResumePrepared { session } = prepared.unwrap() else {
        panic!("an unnamed card whose actor retired must prepare a successor");
    };
    assert_ne!(session.id, unnamed.id);
    assert_eq!(
        session.launch.session_id, conversation,
        "the successor resumes exactly what the ended actor confirmed, and nothing when it confirmed nothing"
    );
    assert!(chat::is_retained_resume_successor(&unnamed, &session));
    assert_eq!(
        super::super::agent_execution::continuation::chosen_mode(&successor, &session, None)
            .as_deref(),
        Some("plan"),
        "the mode chosen before the conversation had an ID"
    );
    assert_eq!(session.proof, None);
    assert_eq!(
        session.native_continuity,
        chat::NativeContinuity::ReconnectOnly
    );
    assert!(
        successor.lock().unwrap().chats.is_empty(),
        "resume preparation must not launch a provider"
    );
    let prompts = fs::read_to_string(root.join("prompts")).unwrap_or_default();
    assert_eq!(
        prompts.lines().count(),
        usize::from(mode == "confirmed"),
        "nothing the ended actor held is resubmitted"
    );
    if mode != "confirmed" {
        return;
    }
    // A prepared successor the card never started resumes again in the same
    // lineage, so the agent it was prepared to take over still follows it.
    let ServerResponse::ChatResumePrepared { session: again } = process_inner(
        &successor,
        18,
        ClientRequest::ChatPrepareResume {
            source: session.clone(),
        },
    )
    .unwrap() else {
        panic!("an unstarted successor must prepare again");
    };
    assert_ne!(again.id, session.id);
    let mut expected = session.clone();
    expected.id = again.id;
    assert_eq!(again, expected, "only the allocation changes");
    let registry = super::super::agent_execution::registry(&successor).unwrap();
    {
        let registry = registry.lock().unwrap();
        let lineage = registry.session_lineage(session.id).unwrap();
        assert!(lineage.is_some());
        assert_eq!(registry.session_lineage(again.id).unwrap(), lineage);
    }
    assert!(successor.lock().unwrap().chats.is_empty());

    // One no lineage records resumes as a conversation of its own.
    let mut unrecorded = session.clone();
    unrecorded.id = TerminalId::new();
    let ServerResponse::ChatResumePrepared { session: own } = process_inner(
        &successor,
        19,
        ClientRequest::ChatPrepareResume {
            source: unrecorded.clone(),
        },
    )
    .unwrap() else {
        panic!("an unrecorded successor resumes on its own");
    };
    assert_ne!(own.id, unrecorded.id);
    let mut expected = unrecorded.clone();
    expected.id = own.id;
    assert_eq!(own, expected);
    assert_eq!(
        registry.lock().unwrap().session_lineage(own.id).unwrap(),
        None
    );

    // A daemon that ends before it installs a start's helper leaves only a
    // pending entry. It refuses the conversation while that helper runs, and
    // no longer once the helper has left with its daemon.
    let saved = root.join("home/.claude/projects").join(
        session
            .launch
            .recipe
            .working_directory
            .to_str()
            .unwrap()
            .replace(|character: char| !character.is_ascii_alphanumeric(), "-"),
    );
    fs::create_dir_all(&saved).unwrap();
    fs::write(
        saved.join(format!(
            "{}.jsonl",
            session.launch.session_id.as_deref().unwrap()
        )),
        "{}\n",
    )
    .unwrap();
    let mut lost = session.clone();
    lost.id = TerminalId::new();
    let current = successor.lock().unwrap().proof().clone();
    lost.proof = Some(current.clone());
    let context =
        Arc::new(chat::protocol::ExecutionContext::capture(&root.join("project")).unwrap());
    let (mut spec, adapter) = chat::protocol::create(&lost.launch).unwrap();
    spec.execution = Some(context.clone());
    let environment = spec.environment.clone();
    let uninstalled = Handle::start_remote_owned(
        spec,
        lost.clone(),
        chat::protocol::Prepared::of(&lost.launch, adapter.as_ref()).unwrap(),
        environment,
        Vec::new(),
        |_| {},
    )
    .unwrap();
    let helper = uninstalled.actor_identity().unwrap();
    let _uninstalled_cleanup = Cleanup(helper.record.clone());
    registry
        .lock()
        .unwrap()
        .register_pending_native_actor_ownership(
            helper.instance,
            &helper.record,
            &lost,
            uninstalled.launch_account_scope(),
        )
        .unwrap();
    let mut elsewhere = unrecorded.clone();
    elsewhere.id = TerminalId::new();
    let refused = process_inner(
        &successor,
        24,
        ClientRequest::ChatPrepareResume {
            source: elsewhere.clone(),
        },
    )
    .expect_err("a helper that still runs keeps its conversation");
    assert!(
        refused
            .message
            .contains("may still be writing to this conversation"),
        "{}",
        refused.message
    );
    context.request_startup_cancel();
    drop(uninstalled);
    drop(context);
    wait_until(
        || Handle::inspect_abandoned_actor(&helper.record, &current).is_ok_and(|ended| ended),
        "the uninstalled helper never left",
    );
    let ServerResponse::ChatResumePrepared { session: released } = process_inner(
        &successor,
        25,
        ClientRequest::ChatPrepareResume {
            source: elsewhere.clone(),
        },
    )
    .unwrap() else {
        panic!("a start that was never installed must release its conversation");
    };
    assert_eq!(released.launch.session_id, elsewhere.launch.session_id);
    assert!(
        registry
            .lock()
            .unwrap()
            .native_actor_ownership(helper.instance)
            .unwrap()
            .is_none()
    );

    // While any process runs a conversation, no successor of it is
    // prepared, whether or not it holds work: that would be a second writer.
    let fresh = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        root.join("project"),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    let running = fresh.id;
    start_execution(
        &successor,
        20,
        fresh,
        Arc::new(chat::protocol::ExecutionContext::capture(&root.join("project")).unwrap()),
    )
    .unwrap();
    let live = successor.lock().unwrap().chats[&running].handle();
    let _live_cleanup = Cleanup(live.actor_identity().unwrap().record.clone());
    wait_until(
        || live.attachment_snapshot().ready,
        "the second conversation never initialized",
    );
    live.command(chat::Command::Prompt {
        text: "A turn that names the running conversation".into(),
        attachments: Vec::new(),
        mode: chat::PromptMode::Send,
    })
    .unwrap();
    wait_until(
        || live.confirmed_session_id().is_some(),
        "the second conversation never named itself",
    );
    let mut second = unrecorded.clone();
    second.launch.session_id = live.confirmed_session_id();
    // Also one its lineage records.
    let mut recorded = session.clone();
    recorded.launch.session_id = second.launch.session_id.clone();
    for (client, source) in [(21, second), (22, recorded)] {
        let refused = process_inner(
            &successor,
            client,
            ClientRequest::ChatPrepareResume { source },
        )
        .expect_err("a running conversation is never prepared again");
        assert!(
            refused
                .message
                .contains("may still be writing to this conversation"),
            "{}",
            refused.message
        );
    }
    assert_eq!(successor.lock().unwrap().chats.len(), 1);
    // The client that started it closes it.
    process(
        &successor,
        20,
        ClientRequest::ChatClose { chat_id: running },
    )
    .unwrap();
    let ended = live.actor_identity().unwrap().record;
    wait_until(
        || !ended.holder.is_current() && !ended.root.is_current(),
        "the closed conversation never exited",
    );
    // A card that started, but closed before it saved its proof, resumes
    // once its own retired actor is proved ended. It is not sent back to
    // the pane being reopened.
    let mut closed_early = unrecorded.clone();
    closed_early.id = running;
    closed_early.launch.session_id = live.confirmed_session_id();
    let ServerResponse::ChatResumePrepared { session: reopened } = process_inner(
        &successor,
        23,
        ClientRequest::ChatPrepareResume {
            source: closed_early.clone(),
        },
    )
    .unwrap() else {
        panic!("a pane whose own actor retired resumes");
    };
    assert_ne!(reopened.id, running);
    assert_eq!(reopened.launch.session_id, closed_early.launch.session_id);
    assert!(successor.lock().unwrap().chats.is_empty());
}

/// A card whose provider died under a running daemon, as under an
/// out-of-memory kill, resumes the exact conversation in a successor started
/// by that same daemon: once, however often it is asked, with nothing the
/// ended actor held sent again.
#[cfg(target_os = "linux")]
#[test]
fn exited_claude_card_resumes_its_conversation_once_in_the_same_daemon() {
    resume_exited_claude(ExitedClaudeCase::ProviderExit);
}

/// A card whose provider died doesn't keep an update from installing, though
/// its helper lives on. The next daemon finds it stopped, with its queue and
/// what it left running, and it resumes there.
#[cfg(target_os = "linux")]
#[test]
fn exited_claude_card_resumes_its_conversation_after_an_update() {
    resume_exited_claude(ExitedClaudeCase::ProviderExitThenUpdate);
}

#[cfg(target_os = "linux")]
#[test]
fn closing_an_exited_claude_card_ends_its_helper() {
    resume_exited_claude(ExitedClaudeCase::ProviderExitThenClose);
}

#[cfg(target_os = "linux")]
#[test]
fn a_late_switch_failure_can_resume_the_exact_retained_claude_conversation() {
    resume_exited_claude(ExitedClaudeCase::LateSwitchFailure);
}

#[cfg(target_os = "linux")]
#[test]
fn a_retained_claude_conversation_can_switch_accounts_twice() {
    resume_exited_claude(ExitedClaudeCase::ConsecutiveSwitches);
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum ExitedClaudeCase {
    ProviderExit,
    ProviderExitThenUpdate,
    ProviderExitThenClose,
    LateSwitchFailure,
    ConsecutiveSwitches,
}

#[cfg(target_os = "linux")]
fn resume_exited_claude(case: ExitedClaudeCase) {
    let late_switch = case == ExitedClaudeCase::LateSwitchFailure;
    let update = case == ExitedClaudeCase::ProviderExitThenUpdate;
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let _helper_executable = retained_helper_executable();
    const MODE: &str = "CAGENTS_EXITED_CLAUDE_RESUME_TEST";
    const STILL_WAITING: &str = "A message still waiting when the provider dies";
    if std::env::var_os(MODE).is_none() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let root = directory.path();
        for path in [
            "home/.claude",
            "run",
            "data",
            "config",
            "cache",
            "bin",
            "project",
        ] {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        // The provider keeps Claude's history, which the resumed start reads.
        fs::write(root.join("persist-history"), "").unwrap();
        let test = thread::current().name().unwrap().to_owned();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env_clear()
            .envs(crate::retained_fixture::owner_env())
            .env(
                "CAGENTS_TEST_RETAINED_ACTOR_HELPER",
                retained_helper_executable(),
            )
            .env(MODE, "1")
            .env("CAGENTS_RETAINED_ACTOR_FIXTURE", "1")
            .env("CAGENTS_HOLDER_ROOT", root)
            .env("HOME", root.join("home"))
            .env("CLAUDE_CONFIG_DIR", root.join("home/.claude"))
            .env("XDG_RUNTIME_DIR", root.join("run"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", root.join("bin").display()),
            )
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "exited resume failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_HOLDER_ROOT").unwrap());
    install_provider(&root.join("bin/claude"));
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let start_daemon = |incarnation: &str| {
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("exited-resume-fixture"),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: HostIncarnation::new(incarnation),
        };
        let lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
        let mut state = HostState::new(proof.clone());
        state.enable_holder_recovery();
        state.install_model(
            super::super::model::Registry::at(&root.join("registry.sqlite3")).unwrap(),
        );
        let host = Arc::new(HostLock::new(state));
        let broker = super::super::notifications::Broker::start(
            &host,
            crate::notifications::Application::Cagents,
        )
        .unwrap();
        host.services().set_notifications(Some(broker.handle()));
        (proof, lease, host, broker)
    };
    let (proof, mut _lease, mut host, mut _notifications) = start_daemon("only");
    struct Cleanup(crate::daemon::holder_registry::Record);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for process in [&self.0.root, &self.0.holder] {
                if process.is_current() {
                    unsafe {
                        libc::kill(process.pid, libc::SIGKILL);
                    }
                }
            }
        }
    }
    let lines = |name: &str| {
        fs::read_to_string(root.join(name))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let idle = |handle: &Handle| {
        matches!(
            handle.check_update_readiness(),
            Ok(chat::runtime::UpdateReadiness::Idle)
        )
    };
    let prompt = |handle: &Handle, text: &str| {
        handle
            .command(chat::Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            })
            .unwrap();
    };
    let mut launch = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        root.join("project"),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    let original_home = root.join("home/.claude");
    if late_switch {
        fs::write(root.join("leave-detached-work"), "").unwrap();
    }
    if case != ExitedClaudeCase::ProviderExit {
        launch.launch.recipe.environment.extend([
            (crate::account::routing::AUTOMATIC_MARKER.into(), "1".into()),
            (
                "CLAUDE_CONFIG_DIR".into(),
                original_home.to_str().unwrap().into(),
            ),
        ]);
    }
    let id = launch.id;
    start_execution(
        &host,
        0,
        launch,
        Arc::new(chat::protocol::ExecutionContext::capture(&root.join("project")).unwrap()),
    )
    .unwrap();
    let mut handle = host.lock().unwrap().chats[&id].handle();
    let identity = handle.actor_identity().unwrap();
    let _cleanup = Cleanup(identity.record.clone());
    wait_until(
        || handle.attachment_snapshot().ready,
        "actor never initialized",
    );
    prompt(&handle, "A turn that names the conversation");
    // The marker follows the provider's result frame. The actor can still
    // be processing that result when the file first appears.
    wait_until(
        || {
            root.join("provider-done").exists()
                && handle.confirmed_session_id().is_some()
                && idle(&handle)
        },
        "fixture provider never confirmed its completed conversation",
    );
    let conversation = handle.confirmed_session_id();
    // The card holds the descriptor the daemon publishes for its chat.
    let ServerResponse::ChatListed { sessions } =
        process(&host, 1, ClientRequest::ChatList).unwrap()
    else {
        panic!("the daemon did not list its chats");
    };
    let mut card = sessions
        .into_iter()
        .find(|session| session.id == id)
        .unwrap();
    assert_eq!(card.launch.session_id, conversation);
    assert_eq!(card.proof.as_ref(), Some(&proof));
    process(
        &host,
        1,
        ClientRequest::ChatAttach {
            session: card.clone(),
        },
    )
    .unwrap();

    if case == ExitedClaudeCase::ConsecutiveSwitches {
        let mut source = card;
        let mut owner = handle;
        let mut cleanup = Vec::new();
        for (index, home) in ["first-alternate", "second-alternate"]
            .into_iter()
            .enumerate()
        {
            let alternate_home = root.join("home").join(home);
            fs::create_dir(&alternate_home).unwrap();
            wait_until(
                || idle(&owner),
                "the source actor must settle before its automatic switch",
            );
            // The exact readiness reply can be ahead of the proxy's snapshot.
            let generation = owner
                .snapshot(None)
                .expect("live actor snapshot")
                .generation;
            let mut replacement = source.clone();
            replacement.id = TerminalId::new();
            replacement.proof = None;
            replacement.native_continuity = Default::default();
            replacement.launch.recipe.environment.insert(
                "CLAUDE_CONFIG_DIR".into(),
                alternate_home.to_str().unwrap().into(),
            );
            let id = replacement.id;
            let response = process(
                &host,
                1,
                ClientRequest::ChatRecoverAccount {
                    source: source.clone(),
                    replacement,
                    idle_generation: Some(generation),
                    execution_environment: Default::default(),
                },
            )
            .unwrap_or_else(|error| {
                panic!(
                    "automatic account switch {} was refused: {error:?}",
                    index + 1
                )
            });
            let ServerResponse::ChatAttached { session, .. } = response else {
                panic!("successful automatic account switch did not attach: {response:?}");
            };
            assert_eq!(session.id, id);
            assert_eq!(session.launch.session_id, conversation);
            let state = host.lock().unwrap();
            let record = &state.chats[&id];
            source = record.current_session();
            owner = record.handle();
            cleanup.push(Cleanup(owner.actor_identity().unwrap().record));
        }
        assert_eq!(
            lines("launches"),
            [
                "new".to_owned(),
                conversation.clone().unwrap(),
                conversation.unwrap()
            ],
        );
        process(&host, 1, ClientRequest::ChatClose { chat_id: source.id }).unwrap();
        return;
    }

    let detached = late_switch.then(|| DetachedFixtureWork::pin(&root));
    let original_sends = if late_switch {
        let alternate_home = root.join("home/alternate-claude");
        fs::create_dir(&alternate_home).unwrap();
        let mut replacement = card.clone();
        replacement.id = TerminalId::new();
        replacement.proof = None;
        replacement.native_continuity = Default::default();
        replacement.launch.recipe.environment.insert(
            "CLAUDE_CONFIG_DIR".into(),
            alternate_home.to_str().unwrap().into(),
        );
        wait_until(|| idle(&handle), "the first turn never settled");
        fs::write(root.join("fail-handoff-on-shutdown"), "").unwrap();
        // Read the actor after its readiness reply. The proxy's resident
        // snapshot can still be one publication behind the conditional close.
        let generation = handle
            .snapshot(None)
            .expect("live actor snapshot")
            .generation;
        let Err(refusal) = process(
            &host,
            1,
            ClientRequest::ChatRecoverAccount {
                source: card.clone(),
                replacement: replacement.clone(),
                idle_generation: Some(generation),
                execution_environment: Default::default(),
            },
        ) else {
            panic!("the fixture must make publication fail after the source closes");
        };
        assert_eq!(
            refusal.code,
            crate::terminal_ipc::ProtocolErrorCode::AccountSwitchSourceClosed,
            "{refusal:?}"
        );
        detached.as_ref().unwrap().assert_running();
        assert!(!host.lock().unwrap().chats.contains_key(&replacement.id));
        let path = crate::agent::claude_transcript(
            &original_home,
            &card.launch.recipe.working_directory,
            conversation.as_deref().unwrap(),
        )
        .unwrap();
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("fixture_shutdown")
        );
        let divergent = alternate_home.join(path.strip_prefix(&original_home).unwrap());
        assert_eq!(
            fs::read_to_string(divergent).unwrap(),
            "{\"fixture_conflict\":true}\n"
        );
        1
    } else {
        // The provider dies mid-turn; its helper and the daemon keep running.
        fs::remove_file(root.join("provider-done")).unwrap();
        fs::write(root.join("stop-on-prompt"), "").unwrap();
        if update {
            fs::write(root.join("stop-with-one-waiting"), "").unwrap();
            fs::write(root.join("leave-detached-work"), "").unwrap();
        }
        prompt(&handle, "A turn the provider dies during");
        if update {
            wait_until(
                || {
                    handle
                        .snapshot(None)
                        .is_some_and(|snapshot| snapshot.capabilities.queue)
                },
                "the provider never said it takes queued messages",
            );
            // The fixture provider waits on stdin to acknowledge a wire-queued
            // message before exiting; Claude writes Steer prompts to the wire
            // while buffering Queue prompts locally.
            handle
                .command(chat::Command::Prompt {
                    text: STILL_WAITING.into(),
                    attachments: Vec::new(),
                    mode: chat::PromptMode::Steer,
                })
                .unwrap();
        }
        wait_until(
            || handle.is_completed() && handle.attachment_snapshot().exited,
            "the provider's death never reached the card",
        );
        assert!(!root.join("stop-on-prompt").exists());
        2
    };
    assert!(
        identity.record.holder.is_current(),
        "the helper outlives its provider"
    );
    if !late_switch {
        use crate::update::impact::{Disposition, Policy, SessionCause};
        assert!(!identity.record.root.is_current());
        let impact = host
            .lock()
            .unwrap()
            .upgrade_impact(Policy::WhenIdle)
            .unwrap();
        assert!(impact.blockers.is_empty(), "{:?}", impact.blockers);
        let [session] = impact.sessions.as_slice() else {
            panic!("expected only the stopped chat, got {:?}", impact.sessions);
        };
        assert_eq!(session.id, id);
        assert_eq!(
            (session.disposition, session.reason.clone()),
            (Disposition::Resumes, SessionCause::ProviderEnded),
            "a stopped chat must not hold up the update"
        );
    }
    if case == ExitedClaudeCase::ProviderExitThenClose {
        process(&host, 1, ClientRequest::ChatClose { chat_id: id }).unwrap();
        wait_until(
            || !identity.record.holder.is_current(),
            "closing the stopped card left its helper running",
        );
        assert!(!host.lock().unwrap().chats.contains_key(&id));
        return;
    }
    // Resuming decides what becomes of it, as without an update.
    let left_running = update.then(|| DetachedFixtureWork::pin(&root));
    if update {
        let queued = handle.exited_recovery_queue().unwrap();
        assert_eq!(
            queued
                .iter()
                .map(|message| message.text.as_str())
                .collect::<Vec<_>>(),
            [STILL_WAITING]
        );
        let control_gate = host.lock().unwrap().control_gate.clone();
        let control = control_gate.exclusive();
        let capability = host
            .lock()
            .unwrap()
            .shutdown_preflight(Instant::now())
            .unwrap()
            .capability;
        super::super::state::prepare_upgrade(&host, capability, false).unwrap();
        drop(control);
        super::super::finish_chat_shutdown(&host).unwrap();
        let old_host = Arc::downgrade(&host);
        let proxy_alive = handle.resource_lifetime();
        drop((handle, _notifications, host));
        wait_until(
            || old_host.strong_count() == 0 && !proxy_alive(),
            "the updated daemon did not detach from its helper",
        );
        drop(_lease);
        (_, _lease, host, _notifications) = start_daemon("updated");
        assert!(
            super::super::state::restore_upgrade(&host)
                .unwrap()
                .is_empty()
        );
        super::restore_orphaned_native(&host, &[]).unwrap();
        {
            let state = host.lock().unwrap();
            handle = state.chats[&id].handle();
            card = state.chats[&id].current_session();
        }
        assert_eq!(handle.actor_identity(), Some(identity.clone()));
        assert!(handle.is_completed());
        assert_eq!(card.launch.session_id, conversation);
        assert_eq!(
            handle.exited_recovery_queue(),
            Some(queued),
            "the update lost what was queued"
        );
        left_running.as_ref().unwrap().assert_running();
    }
    // Attaching again, all Reconnect used to do, only brings it back stopped.
    let ServerResponse::ChatAttached { snapshot, .. } = process(
        &host,
        1,
        ClientRequest::ChatAttach {
            session: card.clone(),
        },
    )
    .unwrap() else {
        panic!("the stopped chat did not attach");
    };
    assert!(snapshot.exited);
    assert_eq!(lines("launches"), ["new"]);

    // A second window is observing the daemon's saved pane. Publish it
    // before prepare so the real successor reserves this pane's allocation.
    use crate::workspace_model::views::{Change, Pane, Scope};
    let scope = Scope::Worktree {
        repository: root.join("project"),
        path: root.join("project"),
    };
    let pane = Pane {
        id: crate::model::CardId::new(),
        title: "Retained Claude".into(),
        user_title: None,
        agent_title: None,
        kind: crate::model::CardKind::Chat(card.clone()),
        width_fraction: 1.0,
        scope: Some(root.join("project")),
        pending_terminal_start: false,
    };
    let registry = super::super::workspace::writer(&host).unwrap();
    let revision = {
        let mut registry = registry.lock().unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: root.join("project"),
                name: "Retained fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        registry
            .apply(&ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![pane.clone()],
                closed: vec![],
            })
            .unwrap();
        registry.view_revision(&scope).unwrap()
    };

    // Resume retires the stopped actor and prepares one successor on the
    // same conversation, without starting anything itself.
    let ServerResponse::ChatResumePrepared { session: successor } = process_inner(
        &host,
        2,
        ClientRequest::ChatPrepareResume {
            source: card.clone(),
        },
    )
    .unwrap() else {
        panic!("a stopped card must prepare its resume");
    };
    assert!(
        chat::is_retained_resume_successor(&card, &successor),
        "not a successor of {card:?}: {successor:?}"
    );
    assert_eq!(successor.launch.session_id, conversation);
    assert!(
        !host.lock().unwrap().chats.contains_key(&id),
        "the stopped actor is retired before its successor starts"
    );
    wait_until(
        || !identity.record.holder.is_current() && !identity.record.root.is_current(),
        "the stopped actor never exited",
    );
    // If a second preparation wins, its reservation supersedes the first.
    // Only the current allocation can start from the saved pane.
    let (successor, superseded) = match process_inner(
        &host,
        3,
        ClientRequest::ChatPrepareResume {
            source: card.clone(),
        },
    ) {
        Ok(ServerResponse::ChatResumePrepared { session }) if session.id != successor.id => {
            (session, Some(successor))
        }
        _ => (successor, None),
    };
    let ServerResponse::ChatAttached {
        session: started,
        snapshot,
    } = process(
        &host,
        2,
        ClientRequest::ChatStart {
            session: successor.clone(),
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap()
    else {
        panic!("the prepared successor did not start");
    };
    assert!(chat::is_retained_resume_commit(&card, &started));
    let resumed = host.lock().unwrap().chats[&started.id].handle();
    let _resumed_cleanup = Cleanup(resumed.actor_identity().unwrap().record);
    if let Some(superseded) = superseded {
        assert!(
            process(
                &host,
                3,
                ClientRequest::ChatStart {
                    session: superseded,
                    source: None,
                    terminate_source: false,
                    execution_environment: Default::default(),
                },
            )
            .is_err(),
            "a second successor must not start beside the first"
        );
    }
    assert!(
        process_inner(
            &host,
            4,
            ClientRequest::ChatPrepareResume {
                source: card.clone(),
            },
        )
        .is_err(),
        "a running successor is never prepared again"
    );
    assert_eq!(host.lock().unwrap().chats.len(), 1);
    wait_until(
        || resumed.attachment_snapshot().ready,
        "the successor never initialized",
    );
    assert_eq!(
        registry
            .lock()
            .unwrap()
            .chat_pane_descriptor(started.id)
            .unwrap(),
        Some(started.clone()),
        "plain chat start adopts its predecessor pane immediately"
    );
    let current_revision = registry.lock().unwrap().view_revision(&scope).unwrap();
    assert!(current_revision > revision);
    assert!(
        registry
            .lock()
            .unwrap()
            .model()
            .unwrap()
            .chat_pane_keeps_draft(pane.id, &card, &started)
    );
    let published = super::super::workspace::edit_delta(
        &host,
        2,
        ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: current_revision,
            operation: uuid::Uuid::new_v4(),
            change: Change::Update {
                before: pane.clone(),
                pane: Pane {
                    kind: crate::model::CardKind::Chat(started.clone()),
                    ..pane.clone()
                },
            },
        },
    )
    .unwrap();
    assert!(published.effects.views.is_empty());
    assert!(
        registry
            .lock()
            .unwrap()
            .model()
            .unwrap()
            .chat_pane_keeps_draft(pane.id, &card, &started)
    );
    if let Some(detached) = &detached {
        detached.assert_running();
    }
    assert!(snapshot.session_id.is_none() || snapshot.session_id == conversation);
    assert_eq!(
        lines("launches"),
        ["new".to_owned(), conversation.clone().unwrap()],
        "exactly one provider resumed the exact conversation"
    );
    assert_eq!(
        lines("prompts").len(),
        original_sends,
        "nothing the stopped actor held is sent again"
    );
    // The successor shows the conversation read back from its history.
    resumed.set_visible(true);
    wait_until(
        || {
            resumed.snapshot(None).is_some_and(|snapshot| {
                snapshot
                    .items
                    .iter()
                    .any(|item| item.role == chat::Role::User)
            })
        },
        "the resumed conversation lost its transcript",
    );
    // The conversation continues in the successor.
    if late_switch {
        fs::remove_file(root.join("provider-done")).unwrap();
    }
    prompt(&resumed, "A follow-up after resuming");
    wait_until(
        || {
            root.join("provider-done").exists()
                && resumed.confirmed_session_id() == conversation
                && idle(&resumed)
        },
        "the resumed conversation never finished answering",
    );
    assert_eq!(lines("prompts").len(), original_sends + 1);
    process(
        &host,
        2,
        ClientRequest::ChatClose {
            chat_id: started.id,
        },
    )
    .unwrap();
}

/// A full daemon makes room for a new chat by stopping the provider of a
/// finished Claude chat no window shows, never one on screen. The stopped
/// chat stays resident, holds no slot, and resumes in place, making room in
/// turn.
#[test]
fn a_full_daemon_stops_a_finished_hidden_chat_to_make_room() {
    let _helper_executable = retained_helper_executable();
    const MODE: &str = "CAGENTS_MAKE_ROOM_TEST";
    if std::env::var_os(MODE).is_none() {
        let directory = crate::fixture_tempdir().unwrap();
        let root = directory.path();
        for path in [
            "home/.claude",
            "run",
            "data",
            "config",
            "cache",
            "bin",
            "project",
        ] {
            fs::create_dir_all(root.join(path)).unwrap();
        }
        fs::write(root.join("persist-history"), "").unwrap();
        let test = thread::current().name().unwrap().to_owned();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env_clear()
            .env(
                "CAGENTS_TEST_RETAINED_ACTOR_HELPER",
                retained_helper_executable(),
            )
            .env(MODE, "1")
            .env("CAGENTS_RETAINED_ACTOR_FIXTURE", "1")
            .env("CAGENTS_HOLDER_ROOT", root)
            .env("HOME", root.join("home"))
            .env("CLAUDE_CONFIG_DIR", root.join("home/.claude"))
            .env("XDG_RUNTIME_DIR", root.join("run"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", root.join("bin").display()),
            )
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "making room failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_HOLDER_ROOT").unwrap());
    install_provider(&root.join("bin/claude"));
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("make-room-fixture"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new("only"),
    };
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut state = HostState::new(proof.clone());
    state.enable_holder_recovery();
    state.install_model(super::super::model::Registry::at(&root.join("registry.sqlite3")).unwrap());
    state.native_chat_capacity = 1;
    let host = Arc::new(HostLock::new(state));
    // A stopped actor commits its final outcomes, attention included, before
    // its resume can retire it.
    let notifications = super::super::notifications::Broker::start(
        &host,
        crate::notifications::Application::Cagents,
    )
    .unwrap();
    host.services()
        .set_notifications(Some(notifications.handle()));
    struct Cleanup(Vec<crate::daemon::holder_registry::Record>);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for record in &self.0 {
                for process in [&record.root, &record.holder] {
                    if process.is_current() {
                        unsafe {
                            libc::kill(process.pid, libc::SIGKILL);
                        }
                    }
                }
            }
        }
    }
    let mut cleanup = Cleanup(Vec::new());
    let lines = |name: &str| {
        fs::read_to_string(root.join(name))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let start = |client: ClientId| {
        let launch = chat::fresh_session(
            Provider::Claude,
            TerminalId::new(),
            root.join("project"),
            &crate::account::Account::system(Provider::Claude),
        )
        .unwrap();
        let id = launch.id;
        start_execution(
            &host,
            client,
            launch,
            Arc::new(chat::protocol::ExecutionContext::capture(&root.join("project")).unwrap()),
        )
        .map(|_| id)
    };
    // A finished turn, after which no window shows the chat.
    let finish_turn = |id: TerminalId, cleanup: &mut Cleanup| {
        let handle = host.lock().unwrap().chats[&id].handle();
        cleanup.0.push(handle.actor_identity().unwrap().record);
        wait_until(
            || handle.attachment_snapshot().ready,
            "actor never initialized",
        );
        let _ = fs::remove_file(root.join("provider-done"));
        handle
            .command(chat::Command::Prompt {
                text: "A turn that finishes".into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            })
            .unwrap();
        wait_until(
            || {
                root.join("provider-done").exists()
                    && handle.finished_at().is_some()
                    && handle.is_idle()
                    && handle.update_activity() == (false, true)
            },
            "the turn never finished",
        );
        host.lock()
            .unwrap()
            .chats
            .get_mut(&id)
            .unwrap()
            .stream()
            .subscribers
            .clear();
        handle
    };
    let set_visible = |id: TerminalId, visible: bool| {
        host.lock()
            .unwrap()
            .chats
            .get_mut(&id)
            .unwrap()
            .stream()
            .subscribers
            .insert(9, visible);
    };

    // A shell left running in the background keeps a hidden chat: stopping
    // Claude would end it.
    fs::write(
        root.join("background-level"),
        r#"[{"task_id":"bserve","task_type":"local_bash","description":"Serve"}]"#,
    )
    .unwrap();
    let first = start(0).unwrap();
    let first_handle = finish_turn(first, &mut cleanup);
    wait_until(
        || first_handle.background_tasks() == Some(1),
        "the background shell was never reported",
    );
    // Deleting its worktree would end the shell too, so the review says it works.
    let directory = host.lock().unwrap().chats[&first]
        .session()
        .launch
        .recipe
        .working_directory
        .clone();
    let reviewed = crate::host::client::worktree_sessions(&host, 1, &directory).unwrap();
    assert!(
        reviewed
            .iter()
            .any(|session| session.id == first && session.working)
    );
    let refused = start(1).unwrap_err();
    assert_eq!(refused.code, ProtocolErrorCode::ChatCapacity, "{refused:?}");
    assert!(!first_handle.is_completed());
    // Once the shell ends, nothing keeps it.
    fs::write(root.join("background-level"), "[]").unwrap();
    finish_turn(first, &mut cleanup);
    wait_until(
        || first_handle.background_tasks() == Some(0),
        "the background shell never ended",
    );
    let conversation = first_handle.confirmed_session_id();
    assert!(conversation.is_some());
    // The card holds the descriptor the daemon publishes for its chat.
    let ServerResponse::ChatListed { sessions } =
        process(&host, 1, ClientRequest::ChatList).unwrap()
    else {
        panic!("the daemon did not list its chats");
    };
    let card = sessions
        .into_iter()
        .find(|session| session.id == first)
        .unwrap();

    // A chat on screen is never stopped for another.
    set_visible(first, true);
    let refused = start(1).unwrap_err();
    assert_eq!(refused.code, ProtocolErrorCode::ChatCapacity, "{refused:?}");
    assert!(!first_handle.is_completed());

    // An update handed this chat over; stopping it for room records that,
    // so the update accounts for the chat it no longer lists.
    let current = host.lock().unwrap().chats[&first].current_session();
    let handed = crate::host::agent_execution::tests::HandedOver::record(&host, &current);
    assert!(!handed.closed_on_purpose());

    // The chat's pane is saved, as every window's is.
    {
        use crate::workspace_model::views::{Pane, Scope};
        let registry = super::super::workspace::writer(&host).unwrap();
        let mut registry = registry.lock().unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: root.join("project"),
                name: "Make room fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        registry
            .apply(&ModelEdit::SeedView {
                scope: Scope::Worktree {
                    repository: root.join("project"),
                    path: root.join("project"),
                },
                panes: vec![Pane {
                    id: crate::model::CardId::new(),
                    title: "Finished Claude".into(),
                    user_title: None,
                    agent_title: None,
                    kind: crate::model::CardKind::Chat(current),
                    width_fraction: 1.0,
                    scope: Some(root.join("project")),
                    pending_terminal_start: false,
                }],
                closed: vec![],
            })
            .unwrap();
    }

    // A window that holds follow-ups for the chat would have none to send
    // them to.
    set_visible(first, false);
    host.held_followups().set_held(first, 9, true);
    let refused = start(1).unwrap_err();
    assert_eq!(refused.code, ProtocolErrorCode::ChatCapacity, "{refused:?}");
    assert!(!first_handle.is_completed());
    host.held_followups().set_held(first, 9, false);

    // Hidden, the finished chat makes room.
    let second = start(1).unwrap();
    assert!(first_handle.is_completed() && first_handle.attachment_snapshot().exited);
    assert!(!first_handle.owns_work());
    assert!(
        first_handle.provider_parked(),
        "a message to the stopped chat could not reopen it"
    );
    assert!(handed.closed_on_purpose());
    {
        let state = host.lock().unwrap();
        assert!(state.chats.contains_key(&first), "the stopped chat stays");
        assert_eq!(capacity::usage(&state), 1);
        let status = capacity::status_from_state(&state);
        let row = status.residents.iter().find(|row| row.chat_id == first);
        assert_eq!(row.unwrap().status, "stopped (no slot)");
    }

    // Resuming the stopped chat while full stops the other finished one, also
    // when that one wrote more since the daemon last heard from it.
    fs::write(root.join("output-after-turn"), "").unwrap();
    let second_handle = finish_turn(second, &mut cleanup);
    fs::remove_file(root.join("output-after-turn")).unwrap();
    wait_until(
        || {
            second_handle.snapshot(None).is_some_and(|snapshot| {
                snapshot.generation > second_handle.resident_generation()
                    && snapshot.items.iter().any(|item| item.id == "trailing-4")
            })
        },
        "the output after the turn was announced or never arrived",
    );
    let ServerResponse::ChatResumePrepared { session: successor } = process_inner(
        &host,
        2,
        ClientRequest::ChatPrepareResume {
            source: card.clone(),
        },
    )
    .unwrap() else {
        panic!("a stopped card must prepare its resume");
    };
    let ServerResponse::ChatAttached {
        session: started, ..
    } = process(
        &host,
        2,
        ClientRequest::ChatStart {
            session: successor,
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap()
    else {
        panic!("the resumed chat did not start");
    };
    let resumed = host.lock().unwrap().chats[&started.id].handle();
    cleanup.0.push(resumed.actor_identity().unwrap().record);
    assert!(second_handle.is_completed());
    assert!(
        !second_handle.provider_parked(),
        "no saved pane could reopen it, so a message to it must be refused"
    );
    assert_eq!(capacity::usage(&host.lock().unwrap()), 1);
    wait_until(
        || resumed.attachment_snapshot().ready,
        "the resumed chat never initialized",
    );
    assert_eq!(
        lines("launches").last(),
        conversation.as_ref(),
        "the stopped conversation resumed"
    );
    process(
        &host,
        2,
        ClientRequest::ChatClose {
            chat_id: started.id,
        },
    )
    .unwrap();
}

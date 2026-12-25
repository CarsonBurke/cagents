use super::*;
use crate::instance::state_claim::BootComputer;
use crate::model::{HostIncarnation, HostSessionId, TerminalContinuity, TerminalId};
use handoff::{AbandonedArchive, Carried, Checkpoint, EndedByReboot, Phase, Store, Terminal};

#[test]
fn unreadable_process_has_one_wire_layout_on_all_platforms() {
    let process = UnreadableProcess {
        pid: 7,
        start: Some(70),
        boot: BootId::new("boot"),
        name: Some("agent".into()),
        cgroup: Some("/scope".into()),
    };
    let wire = b"\x07\x01\x46\x04boot\x01\x05agent\x01\x06/scope";
    assert_eq!(postcard::to_allocvec(&process).unwrap(), wire);
    assert_eq!(
        postcard::from_bytes::<UnreadableProcess>(wire).unwrap(),
        process
    );
}

#[cfg(all(target_os = "macos", feature = "ui"))]
#[test]
fn a_macos_device_window_can_read_the_local_update_reservation() {
    const CHILD: &str = "CAGENTS_TEST_REMOTE_WINDOW_RESERVATION";
    if std::env::var_os(CHILD).is_none() {
        let root = crate::test_fixture::tempdir().unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "upgrade::tests::a_macos_device_window_can_read_the_local_update_reservation",
            ])
            .env(CHILD, "1")
            .env("HOME", root.path())
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }

    let dirs = crate::instance::project_dirs().unwrap();
    let directory = dirs.data_local_dir().join("daemon-upgrade");
    let store = Store::open(&directory).unwrap();
    store
        .create_installed_activation(b"local reservation")
        .unwrap();
    let config = crate::device::configuration_path().unwrap();
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(
        &config,
        br#"{"devices":[{"name":"fixture","host":"fixture.invalid"}]}"#,
    )
    .unwrap();
    crate::device::select(Some("fixture")).unwrap();
    assert_eq!(
        crate::fs_safety::Root::open(&directory).unwrap_err().kind(),
        std::io::ErrorKind::Unsupported
    );
    let observed = Store::observe_existing().unwrap().unwrap();
    assert_eq!(
        observed.installed_activation().unwrap().as_deref(),
        Some(b"local reservation".as_slice())
    );
}

fn retained_claude_checkpoint(directory: &Path) -> Checkpoint {
    let mut checkpoint = checkpoint(directory);
    checkpoint.terminals.clear();
    let source = crate::chat::Session {
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: LaunchRecipe {
                program: "claude".into(),
                arguments: vec!["--model".into(), "fixture-haiku".into()],
                working_directory: directory.into(),
                environment: [(
                    "CLAUDE_CONFIG_DIR".into(),
                    directory.join("account").to_string_lossy().into_owned(),
                )]
                .into(),
                unset_environment: ["ANTHROPIC_API_KEY".into()].into(),
            },
            session_id: None,
            draft_model: None,
        },
        proof: Some(checkpoint.proof.clone()),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
    };
    checkpoint.chats.push(handoff::Chat {
        launch: source.launch.clone(),
        source,
        previous_sources: Vec::new(),
    });
    checkpoint
}

/// #3095: abandoning says which conversations only the checkpoint
/// identifies, and the next daemon reads them from the archive.
#[test]
fn abandoning_names_conversations_only_the_checkpoint_identifies() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(&directory.path().join("upgrade")).unwrap();
    let mut checkpoint = retained_claude_checkpoint(directory.path());
    let thread = uuid::Uuid::new_v4().to_string();
    checkpoint.chats[0].launch.session_id = Some(thread.clone());
    let unnamed = checkpoint.chats[0].source.clone();
    // Its descriptor already carries its ID.
    let mut named = checkpoint.chats[0].clone();
    named.source.id = TerminalId::new();
    named.source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    named.launch.session_id = named.source.launch.session_id.clone();
    // Its provider never named it.
    let mut nameless = checkpoint.chats[0].clone();
    nameless.source.id = TerminalId::new();
    nameless.launch.session_id = None;
    checkpoint.chats.extend([named, nameless]);
    store.save(&checkpoint).unwrap();
    assert_eq!(
        store.checkpoint_only_identities(),
        Some(vec![handoff::CheckpointIdentity {
            id: unnamed.id,
            provider: crate::agent::Provider::Claude,
            conversation: thread,
            working_directory: directory.path().into(),
        }])
    );
    store.archive().unwrap();
    assert_eq!(store.checkpoint_only_identities(), None);
    assert_eq!(
        store
            .abandoned_checkpoints()
            .unwrap()
            .next()
            .map(read_archive)
            .unwrap()
            .chats
            .len(),
        3,
        "the daemon reads the archive it saves identities from"
    );
}

#[test]
fn claimed_update_abandonment_keeps_prior_archives_and_retries_only_its_job() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path()).unwrap();
    let checkpoint = |session| {
        handoff::Checkpoint::new(
            HostSessionProof {
                host_session_id: HostSessionId::new(session),
                boot_id: BootId::new("same-boot"),
                host_incarnation: HostIncarnation::new(session),
            },
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
    };
    let prior = checkpoint("prior-source");
    store.save(&prior).unwrap();
    let prior_path = store.archive().unwrap();
    let prior_bytes = fs::read(&prior_path).unwrap();

    let mut current = checkpoint("current-source");
    current.phase = Phase::Restoring;
    store.save(&current).unwrap();
    let current_bytes = fs::read(&store.path).unwrap();
    let job = uuid::Uuid::new_v4().to_string();
    assert!(!store.has_archived_claim(&job).unwrap());
    let archive = store.archive_claimed_update(&job, &current.proof).unwrap();
    assert!(store.has_archived_claim(&job).unwrap());
    assert!(
        !store
            .has_archived_claim(&uuid::Uuid::new_v4().to_string())
            .unwrap()
    );
    assert_ne!(archive, prior_path);
    assert_eq!(fs::read(&archive).unwrap(), current_bytes);
    assert_eq!(fs::read(&prior_path).unwrap(), prior_bytes);
    assert!(store.load().unwrap().is_none());
    assert_eq!(
        store.archive_claimed_update(&job, &current.proof).unwrap(),
        archive
    );
    assert!(store.archive_claimed_update(&job, &prior.proof).is_err());
    assert!(
        store
            .archive_claimed_update(&uuid::Uuid::new_v4().to_string(), &current.proof)
            .is_err()
    );
    assert_eq!(
        store
            .abandoned_checkpoints()
            .unwrap()
            .map(|archive| read_archive(archive).proof)
            .collect::<Vec<_>>(),
        vec![prior.proof, current.proof],
    );
}

#[cfg(feature = "host")]
#[test]
fn issued_retained_source_matches_only_recorded_raw_or_confirmed_alias() {
    let directory = tempfile::tempdir().unwrap();
    let checkpoint = retained_claude_checkpoint(directory.path());
    let mut saved = handoff::ChatSource {
        source: checkpoint.chats[0].source.clone(),
        launch: checkpoint.chats[0].launch.clone(),
    };
    saved.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    let raw = saved.source.clone();
    let mut confirmed = raw.clone();
    confirmed.launch.session_id = saved.launch.session_id.clone();
    assert!(handoff::issued_chat_source_matches(&saved, &raw));
    assert!(handoff::issued_chat_source_matches(&saved, &confirmed));
    let known_only = handoff::ChatSource {
        source: confirmed.clone(),
        launch: saved.launch.clone(),
    };
    assert!(
        !handoff::issued_chat_source_matches(&known_only, &raw),
        "a known issued identity cannot manufacture a pre-ID alias"
    );
    for mutation in 0..8 {
        let mut claimed = confirmed.clone();
        match mutation {
            0 => claimed.launch.session_id = Some(uuid::Uuid::new_v4().to_string()),
            1 => claimed.native_continuity = crate::chat::NativeContinuity::ReconnectOnly,
            2 => {
                claimed
                    .launch
                    .recipe
                    .environment
                    .insert("CLAUDE_CONFIG_DIR".into(), "/other-account".into());
            }
            3 => claimed.launch.recipe.working_directory = "/other-project".into(),
            4 => claimed.launch.recipe.arguments.push("--other-model".into()),
            5 => claimed.proof.as_mut().unwrap().host_incarnation = "other-daemon".into(),
            6 => claimed.id = TerminalId::new(),
            _ => {
                claimed.owned_codex_listener = Some(crate::chat::OwnedCodexListener {
                    socket: "/other-listener".into(),
                    allocator: claimed.proof.clone().unwrap(),
                })
            }
        }
        assert!(
            !handoff::issued_chat_source_matches(&saved, &claimed),
            "mutation {mutation}"
        );
    }
}

#[cfg(feature = "host")]
#[test]
fn issued_generic_source_preserves_only_actual_pre_id_and_confirmed_aliases() {
    let directory = tempfile::tempdir().unwrap();
    for provider in [crate::agent::Provider::Codex, crate::agent::Provider::Omp] {
        let checkpoint = retained_claude_checkpoint(directory.path());
        let mut source = checkpoint.chats[0].source.clone();
        source.launch.provider = provider;
        source.launch.recipe.program = provider.executable().into();
        source.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
        let mut effective = source.launch.clone();
        effective.session_id = Some(uuid::Uuid::new_v4().to_string());
        let saved = handoff::ChatSource {
            source: source.clone(),
            launch: effective.clone(),
        };
        let mut confirmed = source.clone();
        confirmed.launch.session_id = effective.session_id.clone();
        assert!(handoff::issued_chat_source_matches(&saved, &source));
        assert!(handoff::issued_chat_source_matches(&saved, &confirmed));
        let known_only = handoff::ChatSource {
            source: confirmed.clone(),
            launch: effective,
        };
        assert!(handoff::issued_chat_source_matches(&known_only, &confirmed));
        assert!(
            !handoff::issued_chat_source_matches(&known_only, &source),
            "{provider:?}: a known source cannot manufacture a pre-ID alias"
        );
        confirmed.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        assert!(
            !handoff::issued_chat_source_matches(&saved, &confirmed),
            "{provider:?}: neither recorded alias authorizes another conversation"
        );
    }
}

#[test]
fn retained_claude_pre_id_checkpoint_requires_actor_aware_reader_and_exact_launch() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path()).unwrap();
    let checkpoint = retained_claude_checkpoint(directory.path());
    checkpoint.validate().unwrap();
    store.save(&checkpoint).unwrap();
    let restored = store.load().unwrap().unwrap();
    restored.validate().unwrap();
    assert_eq!(restored.chats[0].source, checkpoint.chats[0].source);
    assert_eq!(restored.chats[0].launch, checkpoint.chats[0].launch);
    assert!(restored.chats[0].launch.terminal_recipe().is_none());
    let mut saved: serde_json::Value =
        serde_json::from_slice(&fs::read(&store.path).unwrap()).unwrap();
    assert_eq!(saved["version"], 5);
    saved["version"] = 4.into();
    fs::write(&store.path, serde_json::to_vec(&saved).unwrap()).unwrap();
    assert!(
        store.load().is_err(),
        "old readers must not relaunch an unnamed retained actor"
    );

    for mutation in 0..6 {
        let mut changed = checkpoint.clone();
        let launch = &mut changed.chats[0].launch;
        match mutation {
            0 => launch.recipe.program = "another-claude".into(),
            1 => launch.recipe.arguments.push("--different-option".into()),
            2 => launch.recipe.working_directory = "/another-project".into(),
            3 => {
                launch
                    .recipe
                    .environment
                    .insert("CLAUDE_CONFIG_DIR".into(), "/other-account".into());
            }
            4 => launch.recipe.unset_environment.clear(),
            _ => launch.provider = crate::agent::Provider::Codex,
        }
        assert!(
            changed.validate().is_err(),
            "effective launch mutation {mutation}"
        );
    }
}

#[test]
fn retained_claude_pre_id_checkpoint_rejects_invalid_owner_and_recipe_evidence() {
    let directory = tempfile::tempdir().unwrap();
    let checkpoint = retained_claude_checkpoint(directory.path());
    for mutation in 0..8 {
        let mut changed = checkpoint.clone();
        let chat = &mut changed.chats[0];
        match mutation {
            0 => {
                chat.source.native_continuity =
                    crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 1 }
            }
            1 => {
                chat.source.native_continuity =
                    crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 3 }
            }
            2 => chat.source.native_continuity = crate::chat::NativeContinuity::ReconnectOnly,
            3 => chat.source.proof = None,
            4 => {
                chat.source.proof.as_mut().unwrap().host_incarnation =
                    crate::model::HostIncarnation::new("")
            }
            5 => chat.source.launch.provider = crate::agent::Provider::Codex,
            6 => chat.source.launch.recipe.program = "bash".into(),
            _ => chat.source.proof.as_mut().unwrap().boot_id = "wrong-boot".into(),
        }
        chat.launch = chat.source.launch.clone();
        assert!(
            changed.validate().is_err(),
            "owner/recipe mutation {mutation}"
        );
    }
    let mut duplicate = checkpoint.clone();
    duplicate.chats.push(duplicate.chats[0].clone());
    assert!(
        duplicate.validate().is_err(),
        "one pane cannot describe two retained owners"
    );
}

#[test]
fn upgrades_relaunch_agents_unless_settings_say_otherwise() {
    let directory = tempfile::tempdir().unwrap();
    let settings = directory.path().join("settings.toml");
    assert_eq!(relaunch_agents_by_default(&settings), Ok(true));
    // Other preferences, including tables, are none of the CLI's business.
    std::fs::write(
        &settings,
        "schema_version = 3\nshow_status_bar = false\n\n[keyboard_shortcuts]\nnew_terminal = \"Ctrl+T\"\n",
    )
    .unwrap();
    assert_eq!(relaunch_agents_by_default(&settings), Ok(true));
    std::fs::write(&settings, "relaunch_agents_on_upgrade = false\n").unwrap();
    assert_eq!(relaunch_agents_by_default(&settings), Ok(false));
    // A file that may be saying no is never read as yes.
    std::fs::write(&settings, "relaunch_agents_on_upgrade = \"no\"\n").unwrap();
    assert!(relaunch_agents_by_default(&settings).is_err());
    std::fs::write(&settings, "relaunch_agents_on_upgrade = false\n[").unwrap();
    assert!(relaunch_agents_by_default(&settings).is_err());
    assert!(relaunch_agents_by_default(directory.path()).is_err());
}

fn checkpoint(directory: &Path) -> Checkpoint {
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("upgrade-source"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    };
    let recipe = LaunchRecipe::shell(directory.to_owned()).unwrap();
    let source = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: Some(directory.join("terminal.log")),
        resume_hint: None,
        continuity: TerminalContinuity::DetachedSameBoot {
            host_session_id: proof.host_session_id.clone(),
            boot_id: proof.boot_id.clone(),
            host_incarnation: proof.host_incarnation.clone(),
        },
    };
    Checkpoint::new(
        proof,
        vec![Terminal {
            source,
            previous_sources: Vec::new(),
            relaunches: Vec::new(),
            recipe,
            options: crate::terminal_ipc::TerminalSpawnOptions::default(),
        }],
        Vec::new(),
        Vec::new(),
    )
}

#[test]
fn full_checkpoint_byte_validation_requires_recipes_options_and_valid_ownership() {
    let directory = tempfile::tempdir().unwrap();
    let checkpoint = checkpoint(directory.path());
    let mut full = serde_json::to_value(&checkpoint).unwrap();
    full["version"] = serde_json::json!(5);
    let validate = |value: &serde_json::Value| {
        handoff::validate_checkpoint_bytes(&serde_json::to_vec(value).unwrap())
    };
    validate(&full).unwrap();
    for field in ["recipe", "options"] {
        let mut incomplete = full.clone();
        incomplete["terminals"][0]
            .as_object_mut()
            .unwrap()
            .remove(field);
        assert!(
            validate(&incomplete).is_err(),
            "missing {field} must refuse a receipt"
        );
    }
    let mut carried = full.clone();
    carried["terminals"] = serde_json::json!([]);
    carried["carried"] = serde_json::json!([{
        "source": full["terminals"][0]["source"],
        "options": full["terminals"][0]["options"],
    }]);
    validate(&carried).unwrap();
    carried["carried"][0]
        .as_object_mut()
        .unwrap()
        .remove("options");
    assert!(validate(&carried).is_err());
    let mut foreign = full.clone();
    foreign["proof"]["host_incarnation"] = serde_json::json!("foreign");
    assert!(validate(&foreign).is_err());
    let mut future = full.clone();
    future["version"] = serde_json::json!(6);
    assert!(validate(&future).is_err());
    let mut unsafe_recipe = full;
    unsafe_recipe["terminals"][0]["recipe"]["arguments"] = serde_json::json!(["-c", "replay"]);
    assert!(validate(&unsafe_recipe).is_err());
}

#[test]
fn full_checkpoint_byte_validation_rejects_status_only_payload_and_byte_overflow() {
    let status = br#"{"version":5,"proof":{"host_session_id":"host","boot_id":"boot","host_incarnation":"daemon"},"phase":"Prepared","payload":{"unknown":"read only"}}"#;
    assert!(handoff::validate_checkpoint_bytes(status).is_err());
    assert!(
        handoff::validate_checkpoint_bytes(&vec![b' '; 8 * 1024 * 1024 + 1])
            .unwrap_err()
            .contains("8 MiB")
    );
}

#[test]
fn safe_recovery_accepts_shell_and_exact_agent_but_never_arbitrary_commands() {
    let directory = tempfile::tempdir().unwrap();
    let mut checkpoint = checkpoint(directory.path());
    checkpoint.validate().unwrap();
    let source = &mut checkpoint.terminals[0].source;
    source.launch.arguments = vec!["-c".into(), "touch already-ran".into()];
    assert!(recovery_recipe(source).is_err());
    source.launch.program = "claude".into();
    source.launch.arguments = vec![
        "--resume".into(),
        "12345678-1234-4234-8234-123456789abc".into(),
    ];
    assert_eq!(
        exact_conversation(&recovery_recipe(source).unwrap())
            .unwrap()
            .1,
        uuid::Uuid::parse_str("12345678-1234-4234-8234-123456789abc").unwrap()
    );
    // A recognised agent without exact identity reopens its picker, never
    // the newest conversation its latest-session shortcut would pick.
    source.launch.arguments = vec!["--continue".into()];
    assert_eq!(
        recovery_plan(source).unwrap(),
        (
            LaunchRecipe {
                arguments: vec!["--resume".into()],
                ..source.launch.clone()
            },
            RecoveryKind::Picker
        )
    );
    source.launch.arguments = vec!["repeat this prompt".into()];
    assert!(recovery_recipe(source).is_err());
}

#[test]
fn shell_recovery_keeps_selected_provider_homes_without_accepting_other_overrides() {
    let directory = tempfile::tempdir().unwrap();
    let mut checkpoint = checkpoint(directory.path());
    let source = &mut checkpoint.terminals[0].source;
    source.launch.environment.insert(
        "CODEX_HOME".into(),
        directory.path().join("codex").display().to_string(),
    );
    source.launch.environment.insert(
        "CLAUDE_CONFIG_DIR".into(),
        directory.path().join("claude").display().to_string(),
    );
    assert_eq!(recovery_plan(source).unwrap().1, RecoveryKind::Shell);
    source
        .launch
        .environment
        .insert("PATH".into(), "/another/bin".into());
    assert!(recovery_plan(source).is_err());
}

#[test]
fn a_shell_restarts_after_the_login_shell_changes() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let mut checkpoint = checkpoint(directory.path());
    let source = &mut checkpoint.terminals[0].source;
    let install = |name: &str| {
        let program = directory.path().join(name);
        fs::write(&program, "").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        program.display().to_string()
    };
    source.launch.program = install("fish");
    assert_eq!(recovery_plan(source).unwrap().1, RecoveryKind::Shell);
    source.launch.arguments = vec!["-c".into(), "touch already-ran".into()];
    assert!(recovery_plan(source).is_err());
    source.launch.arguments.clear();
    source.launch.program = install("deploy");
    assert!(recovery_plan(source).is_err());
    // A shell that is no longer installed starts nothing.
    source.launch.program = directory.path().join("zsh").display().to_string();
    assert!(recovery_plan(source).is_err());
}

#[test]
fn agent_without_exact_identity_reopens_its_picker_from_the_best_evidence() {
    let directory = tempfile::tempdir().unwrap();
    let mut checkpoint = checkpoint(directory.path());
    let source = &mut checkpoint.terminals[0].source;
    let shell = source.launch.clone();
    let claude = |arguments: &[&str]| LaunchRecipe {
        program: "claude".into(),
        arguments: arguments
            .iter()
            .map(|argument| (*argument).into())
            .collect(),
        ..shell.clone()
    };
    // An agent observed inside the shell reopens as that agent.
    source.resume_hint =
        crate::model::agent_recovery::observed_hint_from_launch(&claude(&["--model", "sonnet"]));
    let (recipe, kind) = recovery_plan(source).unwrap();
    assert_eq!(kind, RecoveryKind::Picker);
    assert_eq!(recipe, claude(&["--model", "sonnet", "--resume"]));
    // An observation the picker cannot carry falls back to the terminal's
    // own agent command, and to its shell when that is all it ran.
    source.resume_hint =
        crate::model::agent_recovery::observed_hint_from_launch(&claude(&["--unknown"]));
    assert_eq!(
        recovery_plan(source).unwrap(),
        (shell.clone(), RecoveryKind::Shell)
    );
    source.launch = claude(&["--bare"]);
    assert_eq!(
        recovery_plan(source).unwrap(),
        (claude(&["--bare", "--resume"]), RecoveryKind::Picker)
    );
    // Recognition-only evidence still withholds a stale exact selector
    // from the terminal's original launch.
    source.launch = claude(&["--resume", "12345678-1234-4234-8234-123456789abc"]);
    assert_eq!(
        recovery_plan(source).unwrap(),
        (claude(&["--resume"]), RecoveryKind::Picker)
    );
    // An authoritative exact hint wins over the picker.
    source.resume_hint = crate::model::agent_recovery::hint_from_launch(&source.launch);
    assert_eq!(
        recovery_plan(source).unwrap(),
        (source.launch.clone(), RecoveryKind::Exact)
    );
}

#[test]
fn relaunch_acceptance_is_explicit_source_bound_and_never_replays_a_prompt() {
    let directory = tempfile::tempdir().unwrap();
    let mut checkpoint = checkpoint(directory.path());
    let terminal = &mut checkpoint.terminals[0];
    terminal.source.launch.program = "claude".into();
    terminal.source.launch.arguments = Vec::new();
    terminal.recipe = terminal.source.launch.clone();
    assert!(checkpoint.validate().is_err());
    let terminal = &mut checkpoint.terminals[0];
    terminal
        .relaunches
        .push(crate::terminal_ipc::UpgradeRelaunch {
            source: terminal.source.clone(),
            recipe: terminal.recipe.clone(),
        });
    checkpoint.validate().unwrap();
    let mut forged = checkpoint.clone();
    forged.terminals[0].relaunches[0].source.id = TerminalId::new();
    assert!(forged.validate().is_err());
    let mut prompt = checkpoint.clone();
    prompt.terminals[0].relaunches[0].recipe.arguments = vec!["run this again".into()];
    assert!(prompt.validate().is_err());
    let mut duplicate = checkpoint.clone();
    let accepted = duplicate.terminals[0].relaunches[0].clone();
    duplicate.terminals[0].relaunches.push(accepted);
    assert!(duplicate.validate().is_err());
    let mut picker = checkpoint.clone();
    picker.terminals[0].relaunches[0].recipe.arguments = vec!["--resume".into()];
    picker.terminals[0].recipe = picker.terminals[0].relaunches[0].recipe.clone();
    picker.validate().unwrap();
    let mut exact = picker.clone();
    exact.terminals[0].relaunches[0]
        .recipe
        .arguments
        .push("12345678-1234-4234-8234-123456789abc".into());
    exact.terminals[0].recipe = exact.terminals[0].relaunches[0].recipe.clone();
    assert!(exact.validate().is_err());
}

#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn detached_browser_helpers_do_not_own_inherited_terminal_markers() {
    use std::os::unix::fs::{FileTypeExt, symlink};

    let directory = tempfile::tempdir().unwrap();
    let source = checkpoint(directory.path()).terminals.remove(0).source;
    let process = directory.path().join("42");
    fs::create_dir_all(process.join("fd")).unwrap();
    // A double-forked crash handler need not be its own session leader.
    fs::write(process.join("stat"), "42 (helper) S 1 41 41 0").unwrap();
    fs::write(process.join("cmdline"), b"browser-helper\0").unwrap();
    for fd in ["0", "1", "2"] {
        symlink("/dev/null", process.join("fd").join(fd)).unwrap();
    }
    for marker in ["CAGENTS_TERMINAL_ID", "CAGENTS_RECOVERY_ORIGIN"] {
        fs::write(process.join("environ"), format!("{marker}={}\0", source.id)).unwrap();
        for executable in [
            "agent-browser-linux-x64",
            "agent-browser-linux-arm64",
            "agent-browser-linux-musl-x64",
            "agent-browser-linux-musl-arm64",
            "chrome_crashpad_handler",
            "chrome_crashpad_handler (deleted)",
        ] {
            symlink(Path::new("/tools").join(executable), process.join("exe")).unwrap();
            assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_ok());
            fs::remove_file(process.join("exe")).unwrap();
        }
    }

    // Unknown detached writers, including providers and custom wrappers,
    // retain protection. argv alone must not grant the helper exception.
    fs::write(process.join("cmdline"), b"agent-browser-linux-x64\0").unwrap();
    for executable in ["codex", "claude", "omp", "custom-agent"] {
        symlink(Path::new("/tools").join(executable), process.join("exe")).unwrap();
        assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());
        fs::remove_file(process.join("exe")).unwrap();
    }
    assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());
    symlink("/tools/chrome_crashpad_handler", process.join("exe")).unwrap();

    // A diagnostic pipe is normal for detached crash handlers.
    let stderr = process.join("fd/2");
    fs::remove_file(&stderr).unwrap();
    let path = std::ffi::CString::new(stderr.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: path is a live, NUL-terminated name inside the fixture.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_ok());

    fs::write(process.join("stat"), "42 (helper) S 1 41 41 34816").unwrap();
    assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());
    fs::write(process.join("stat"), "42 (helper) S 1 41 41 0").unwrap();
    // A non-null character device on any descriptor prevents the exemption.
    let device = process.join("fd/7");
    symlink("/dev/zero", &device).unwrap();
    assert!(fs::metadata(&device).unwrap().file_type().is_char_device());
    assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());
    fs::remove_file(device).unwrap();
    fs::remove_file(process.join("fd/0")).unwrap();
    assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());
    symlink("/dev/null", process.join("fd/0")).unwrap();
}

/// A synthetic `/proc/<pid>/stat`. PIDs above `i32::MAX` keep the real
/// user-manager session check, which asks the kernel, from matching one.
#[cfg(any(feature = "host", feature = "ui"))]
fn process_stat(pid: u32, state: &str, parent: u32, session: u32, start: u64) -> String {
    let mut fields = vec!["0".to_owned(); 20];
    fields[stat_field::STATE] = state.into();
    fields[stat_field::PARENT] = parent.to_string();
    fields[stat_field::SESSION] = session.to_string();
    fields[stat_field::START] = start.to_string();
    format!("{pid} (process) {}", fields.join(" "))
}

/// A process whose environment the kernel won't show this user, as it
/// won't for ssh-agent or an SSH login's sshd-session.
#[cfg(any(feature = "host", feature = "ui"))]
fn protected_process(root: &Path, pid: u32, name: &str, session: u32, start: u64) {
    use std::os::unix::fs::PermissionsExt;
    let process = root.join(pid.to_string());
    // A PID that named another process names this one now.
    if process.exists() {
        fs::remove_dir_all(&process).unwrap();
    }
    fs::create_dir_all(&process).unwrap();
    fs::write(
        process.join("stat"),
        process_stat(pid, "S", 1, session, start),
    )
    .unwrap();
    fs::write(process.join("comm"), format!("{name}\n")).unwrap();
    fs::write(process.join("cmdline"), format!("{name}\0")).unwrap();
    fs::write(process.join("environ"), b"PATH=/bin\0").unwrap();
    fs::set_permissions(process.join("environ"), fs::Permissions::from_mode(0o000)).unwrap();
    assert_eq!(
        fs::read(process.join("environ")).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied,
        "the test must exercise an unreadable environment"
    );
}

#[cfg(any(feature = "host", feature = "ui"))]
fn readable_process(root: &Path, pid: u32, state: &str, environment: &str, start: u64) {
    let process = root.join(pid.to_string());
    fs::create_dir_all(&process).unwrap();
    fs::write(
        process.join("stat"),
        process_stat(pid, state, 1, pid, start),
    )
    .unwrap();
    fs::write(process.join("comm"), "fish\n").unwrap();
    fs::write(process.join("cmdline"), b"fish\0").unwrap();
    fs::write(process.join("environ"), environment).unwrap();
}

#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn transcript_readers_are_not_conversation_survivors() {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir().unwrap();
    let mut source = checkpoint(directory.path()).terminals.remove(0).source;
    let id = "12345678-1234-4234-8234-123456789abc";
    source.launch.program = "claude".into();
    source.launch.arguments = vec!["--resume".into(), id.into()];
    let pid = u32::MAX - 1;
    readable_process(directory.path(), pid, "S", "PATH=/bin\0", 100);
    let process = directory.path().join(pid.to_string());
    let scan = || {
        surviving_process(&source, u32::MAX, directory.path(), &[])
            .unwrap()
            .map(|found| found.link)
    };

    for (executable, argv, expected) in [
        (
            "/usr/bin/tail",
            format!("tail\0-f\0/tmp/{id}.jsonl\0"),
            None,
        ),
        (
            "/usr/bin/watch",
            format!("watch\0--exec\0cat\0/tmp/{id}.jsonl\0"),
            None,
        ),
        ("/usr/bin/cat", format!("claude\0--resume\0{id}\0"), None),
        ("/usr/bin/claude", format!("claude\0--model\0{id}\0"), None),
        (
            "/usr/bin/claude",
            format!("claude\0--resume\0--\0--resume\0{id}\0"),
            None,
        ),
        (
            "/usr/bin/claude",
            format!("claude\0--print\0--resume={id}\0"),
            Some(SurvivorLink::Conversation),
        ),
        (
            "/home/user/.local/share/claude/versions/2.1.317 (deleted)",
            format!("claude\0--session-id\0{id}\0"),
            Some(SurvivorLink::Conversation),
        ),
        (
            "/usr/bin/node",
            format!("node\0/pkg/@anthropic-ai/claude-code/cli.js\0-r\0{id}\0"),
            Some(SurvivorLink::Conversation),
        ),
        (
            "/home/user/npm/lib/node_modules/@anthropic-ai/claude-code/bin/claude.exe",
            format!("claude\0--resume\0{id}\0"),
            Some(SurvivorLink::Conversation),
        ),
        // An npm update moves the package aside before deleting it.
        (
            "/home/user/npm/lib/node_modules/@anthropic-ai/.claude-code-G1K15LAC/bin/claude.exe (deleted)",
            format!("claude\0--resume\0{id}\0"),
            Some(SurvivorLink::Conversation),
        ),
        // Another chat's Claude, one that names none, and other programs.
        (
            "/home/user/npm/lib/node_modules/@anthropic-ai/claude-code/bin/claude.exe",
            "claude\0--resume\x0012345678-1234-4234-8234-123456789def\0".to_owned(),
            None,
        ),
        (
            "/home/user/npm/lib/node_modules/@anthropic-ai/claude-code/bin/claude.exe",
            "claude\0".to_owned(),
            None,
        ),
        (
            "/home/user/npm/lib/node_modules/@example/claude-code/bin/claude.exe",
            format!("claude\0--resume\0{id}\0"),
            None,
        ),
    ] {
        symlink(executable, process.join("exe")).unwrap();
        fs::write(process.join("cmdline"), &argv).unwrap();
        assert_eq!(scan(), expected, "{executable} {argv:?}");
        fs::remove_file(process.join("exe")).unwrap();
    }

    fs::write(process.join("cmdline"), format!("claude\0--resume\0{id}\0")).unwrap();
    assert!(matches!(
        surviving_process(&source, u32::MAX, directory.path(), &[]),
        Err(ScanError::Incomplete(_))
    ));
    fs::write(
        process.join("environ"),
        format!("CAGENTS_RECOVERY_ORIGIN={}\0", source.id),
    )
    .unwrap();
    assert_eq!(scan(), Some(SurvivorLink::Lineage));
    fs::write(
        process.join("cmdline"),
        format!("tail\0-f\0/tmp/{id}.jsonl\0"),
    )
    .unwrap();
    assert_eq!(scan(), Some(SurvivorLink::Lineage));
}

#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn packaged_providers_are_conversation_survivors_only_with_their_own_selector() {
    use std::os::unix::fs::symlink;

    const CLAUDE_IMAGE: &str =
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-claude-code-2.1.317/bin/.claude-wrapped";
    const OMP_IMAGE: &str =
        "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-omp-19.3.0/bin/.omp-wrapped (deleted)";
    const OMP_SCRIPT: &str =
        "/home/user/.bun/install/global/node_modules/@oh-my-pi/pi-coding-agent/dist/cli.js";

    let directory = tempfile::tempdir().unwrap();
    let mut source = checkpoint(directory.path()).terminals.remove(0).source;
    let id = "12345678-1234-4234-8234-123456789abc";
    let other = "12345678-1234-4234-8234-123456789def";
    let session = format!("/home/user/.omp/sessions/project/2026-11-28_{id}.jsonl");
    let pid = u32::MAX - 1;
    readable_process(directory.path(), pid, "S", "PATH=/bin\0", 100);
    let process = directory.path().join(pid.to_string());
    for (program, executable, argv, owns) in [
        (
            "claude",
            CLAUDE_IMAGE,
            vec!["/run/current-system/sw/bin/claude", "--resume", id],
            true,
        ),
        (
            "claude",
            CLAUDE_IMAGE,
            vec!["claude", "--resume", other],
            false,
        ),
        (
            "claude",
            "/tmp/bin/.claude-wrapped",
            vec!["claude", "--resume", id],
            false,
        ),
        (
            "claude",
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-transcript-reader-1.0/bin/.claude-wrapped",
            vec!["claude", "--resume", id],
            false,
        ),
        (
            "omp",
            OMP_IMAGE,
            vec!["/run/current-system/sw/bin/omp", "--session", &session],
            true,
        ),
        ("omp", OMP_IMAGE, vec!["omp", "--model", id], false),
        ("omp", "/tmp/bin/.omp-wrapped", vec!["omp", "-r", id], false),
        (
            "omp",
            "/usr/bin/bun",
            vec!["bun", OMP_SCRIPT, "--session", &session],
            true,
        ),
        (
            "omp",
            "/usr/bin/bun",
            vec!["bun", "run", OMP_SCRIPT, "-r", id],
            true,
        ),
        (
            "omp",
            "/usr/bin/bun",
            vec!["bun", OMP_SCRIPT, "--resume", other],
            false,
        ),
        (
            "omp",
            "/usr/bin/bun",
            vec!["bun", OMP_SCRIPT, "--", "--resume", id],
            false,
        ),
        (
            "omp",
            "/usr/bin/bun",
            vec!["bun", "run", "/tmp/dist/cli.js", "--session", &session],
            false,
        ),
        (
            "omp",
            "/usr/bin/bun",
            vec![
                "bun",
                "/tmp/node_modules/@oh-my-pi/pi-coding-agent-reader/dist/cli.js",
                "--session",
                &session,
            ],
            false,
        ),
        (
            "omp",
            "/usr/bin/bun",
            vec!["bun", "/tmp/reader.js", OMP_SCRIPT, "--resume", id],
            false,
        ),
        (
            "omp",
            "/usr/bin/node",
            vec!["bun", OMP_SCRIPT, "--resume", id],
            false,
        ),
        ("omp", "/usr/bin/tail", vec!["tail", "-f", &session], false),
    ] {
        source.launch.program = program.into();
        source.launch.arguments = vec!["--resume".into(), id.into()];
        symlink(executable, process.join("exe")).unwrap();
        fs::write(process.join("cmdline"), argv.join("\0") + "\0").unwrap();
        let found = surviving_process(&source, u32::MAX, directory.path(), &[]).unwrap();
        assert_eq!(
            found.map(|survivor| (survivor.pid, survivor.link)),
            owns.then_some((pid, SurvivorLink::Conversation)),
            "{executable} {argv:?}"
        );
        fs::remove_file(process.join("exe")).unwrap();
    }
}

#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn codex_survivors_require_an_exact_resume_positional() {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir().unwrap();
    let mut source = checkpoint(directory.path()).terminals.remove(0).source;
    let id = "12345678-1234-4234-8234-123456789abc";
    let other = "12345678-1234-4234-8234-123456789def";
    source.launch.program = "codex".into();
    source.launch.arguments = vec!["resume".into(), id.into()];
    let pid = u32::MAX - 1;
    readable_process(directory.path(), pid, "S", "PATH=/bin\0", 100);
    let process = directory.path().join(pid.to_string());
    for (executable, arguments, owns) in [
        ("/usr/bin/codex", vec!["resume", id], true),
        (
            "/usr/bin/codex",
            vec![
                "--config",
                "key=value",
                "resume",
                "--model",
                "MODEL",
                id,
                "continue",
            ],
            true,
        ),
        (
            "/usr/bin/codex-x86_64-unknown-linux-musl",
            vec!["resume", "--model=MODEL", id],
            true,
        ),
        (
            "/usr/bin/codex",
            vec![
                "resume", "--image", "one.png", "two.png", "--model", "MODEL", id,
            ],
            true,
        ),
        (
            "/usr/bin/codex",
            vec!["resume", "--image=one.png", id],
            true,
        ),
        ("/usr/bin/codex", vec!["resume", "--", id], true),
        ("/usr/bin/codex", vec!["resume", id, "--", "--last"], true),
        (
            "/usr/bin/codex",
            vec![
                "e",
                "resume",
                "--model",
                "MODEL",
                "--image",
                "prompt.png",
                id,
            ],
            true,
        ),
        (
            "/usr/bin/node",
            vec!["/pkg/codex.js", "resume", "-m", "MODEL", id],
            true,
        ),
        ("/usr/bin/cat", vec!["resume", id], false),
        ("/usr/bin/codex-app-server", vec!["resume", id], false),
        ("/usr/bin/codex", vec!["app-server", "resume", id], false),
        ("/usr/bin/codex", vec!["--", "resume", id], false),
        ("/usr/bin/codex", vec!["exec", "--", "resume", id], false),
        ("/usr/bin/codex", vec!["--model", "resume", id], false),
        ("/usr/bin/codex", vec!["resume", "--model", id], false),
        (
            "/usr/bin/codex",
            vec!["resume", "--image", "one.png", id, "--model", "MODEL"],
            false,
        ),
        ("/usr/bin/codex", vec!["resume", other, id], false),
        ("/usr/bin/codex", vec!["resume", "--last", id], false),
        ("/usr/bin/codex", vec!["resume", id, "--last"], false),
        (
            "/usr/bin/codex",
            vec!["exec", "resume", "--last", id],
            false,
        ),
    ] {
        symlink(executable, process.join("exe")).unwrap();
        let mut argv = String::from("codex\0");
        for argument in arguments {
            argv.push_str(argument);
            argv.push('\0');
        }
        fs::write(process.join("cmdline"), &argv).unwrap();
        assert_eq!(
            surviving_process(&source, u32::MAX, directory.path(), &[])
                .unwrap()
                .map(|found| found.link),
            owns.then_some(SurvivorLink::Conversation),
            "{executable} {argv:?}"
        );
        fs::remove_file(process.join("exe")).unwrap();
    }
}

/// A saved agent terminal whose conversation another pane resumed: that
/// pane's writer keeps Retry from starting a second one, but is not this
/// terminal's survivor, so it doesn't keep this pane from closing. Only a
/// writer carrying this terminal's own lineage, or no terminal at all, does.
#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn a_writer_another_terminal_started_keeps_retry_but_not_close() {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir().unwrap();
    let mut source = checkpoint(directory.path()).terminals.remove(0).source;
    let id = "12345678-1234-4234-8234-123456789abc";
    source.launch.program = "claude".into();
    source.launch.arguments = vec!["--resume".into(), id.into()];
    let pid = u32::MAX - 1;
    readable_process(directory.path(), pid, "S", "PATH=/bin\0", 100);
    let process = directory.path().join(pid.to_string());
    symlink("/usr/bin/claude", process.join("exe")).unwrap();
    fs::write(process.join("cmdline"), format!("claude\0--resume\0{id}\0")).unwrap();
    let another = crate::model::TerminalId::new();
    let links = |environment: String| {
        fs::write(process.join("environ"), environment).unwrap();
        let link = |found: Result<Option<SurvivingProcess>, ScanError>| {
            found.unwrap().map(|survivor| survivor.link)
        };
        (
            link(surviving_process(&source, u32::MAX, directory.path(), &[])),
            link(surviving_process_of_terminal(
                &source,
                [another, source.id],
                None,
                u32::MAX,
                directory.path(),
                &[],
            )),
        )
    };
    // The pane that resumed the conversation started this writer.
    assert_eq!(
        links(format!(
            "PATH=/bin\0CAGENTS_TERMINAL_ID={another}\0CAGENTS_RECOVERY_ORIGIN={another}\0"
        )),
        (Some(SurvivorLink::Conversation), None)
    );
    // A terminal the daemon no longer hosts keeps no pane that could
    // claim the writer, and neither does a terminal ID nothing lists.
    let gone = crate::model::TerminalId::new();
    assert_eq!(
        links(format!("PATH=/bin\0CAGENTS_TERMINAL_ID={gone}\0")).1,
        Some(SurvivorLink::Conversation)
    );
    // An older writer of this terminal carries only its terminal ID.
    assert_eq!(
        links(format!(
            "CAGENTS_TERMINAL_ID={}\0CAGENTS_TERMINAL_ID={another}\0",
            source.id
        ))
        .1,
        Some(SurvivorLink::Conversation)
    );
    // Started outside Cagents, it may be what this terminal left behind.
    assert_eq!(
        links("PATH=/bin\0".into()),
        (
            Some(SurvivorLink::Conversation),
            Some(SurvivorLink::Conversation)
        )
    );
    // An empty marker names no terminal.
    assert_eq!(
        links("PATH=/bin\0CAGENTS_TERMINAL_ID=\0".into()).1,
        Some(SurvivorLink::Conversation)
    );
    // Another terminal's recovery origin without its ID names no
    // terminal the daemon lists.
    assert_eq!(
        links(format!("PATH=/bin\0CAGENTS_RECOVERY_ORIGIN={another}\0")).1,
        Some(SurvivorLink::Conversation)
    );
    // A replacement of this terminal carries its recovery origin.
    assert_eq!(
        links(format!(
            "CAGENTS_TERMINAL_ID={another}\0CAGENTS_RECOVERY_ORIGIN={}\0",
            source.id
        )),
        (
            Some(SurvivorLink::Conversation),
            Some(SurvivorLink::Conversation)
        )
    );
    // An unreadable environment can't show where it was started.
    fs::remove_file(process.join("environ")).unwrap();
    fs::create_dir(process.join("environ")).unwrap();
    assert_eq!(
        surviving_process_of_terminal(&source, [another], None, u32::MAX, directory.path(), &[])
            .unwrap()
            .map(|survivor| survivor.link),
        Some(SurvivorLink::Conversation)
    );
}

#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn an_adopted_native_provider_keeps_retry_but_not_close() {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir().unwrap();
    let mut source = checkpoint(directory.path()).terminals.remove(0).source;
    let id = "12345678-1234-4234-8234-123456789abc";
    source.launch.program = "claude".into();
    source.launch.arguments = vec!["--resume".into(), id.into()];
    let pid = 4242;
    readable_process(directory.path(), pid, "S", "PATH=/bin\0", 100);
    let process = directory.path().join(pid.to_string());
    symlink("/usr/bin/claude", process.join("exe")).unwrap();
    fs::write(process.join("cmdline"), format!("claude\0--resume={id}\0")).unwrap();

    let hosted = |actual, start| actual == pid && start == 100;
    let close = |hosted| {
        surviving_process_of_terminal(&source, [], hosted, u32::MAX, directory.path(), &[])
            .unwrap()
            .map(|survivor| survivor.link)
    };
    assert_eq!(close(Some(&hosted)), None);
    assert_eq!(close(None), Some(SurvivorLink::Conversation));
    assert_eq!(
        surviving_process(&source, u32::MAX, directory.path(), &[])
            .unwrap()
            .map(|survivor| survivor.link),
        Some(SurvivorLink::Conversation)
    );
    fs::write(
        process.join("environ"),
        format!("CAGENTS_RECOVERY_ORIGIN={}\0", source.id),
    )
    .unwrap();
    assert_eq!(close(Some(&hosted)), Some(SurvivorLink::Lineage));
    readable_process(directory.path(), pid, "S", "PATH=/bin\0", 101);
    fs::write(process.join("cmdline"), format!("claude\0--resume={id}\0")).unwrap();
    assert_eq!(close(Some(&hosted)), Some(SurvivorLink::Conversation));
}

/// #2365: an unreadable process can't be ruled out, but the refusal names
/// every one of them so a person knows what is in the way.
#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn unreadable_processes_are_named_rather_than_left_unknown() {
    let directory = tempfile::tempdir().unwrap();
    let source = checkpoint(directory.path()).terminals.remove(0).source;
    let agent = u32::MAX - 2;
    let sftp = u32::MAX - 1;
    protected_process(directory.path(), agent, "ssh-agent", agent, 100);
    protected_process(directory.path(), sftp, "sshd-session", sftp, 200);

    let error = surviving_process(&source, u32::MAX, directory.path(), &[]).unwrap_err();
    let ScanError::Unreadable(processes) = &error else {
        panic!("{error:?}");
    };
    let named: Vec<_> = processes
        .iter()
        .map(|process| (process.pid, process.name.as_deref()))
        .collect();
    assert_eq!(
        named,
        [(agent, Some("ssh-agent")), (sftp, Some("sshd-session"))]
    );
    let message = ensure_no_surviving_process(&source, u32::MAX, directory.path()).unwrap_err();
    for expected in [
        format!("ssh-agent ({agent})"),
        format!("sshd-session ({sftp})"),
    ] {
        assert!(message.contains(&expected), "{message}");
    }

    // A live survivor is the answer even beside a process that can't be read.
    readable_process(
        directory.path(),
        u32::MAX - 3,
        "S",
        &format!("CAGENTS_TERMINAL_ID={}\0", source.id),
        300,
    );
    let survivor = surviving_process(&source, u32::MAX, directory.path(), &[])
        .unwrap()
        .unwrap();
    assert_eq!(survivor.pid, u32::MAX - 3);
    fs::remove_dir_all(directory.path().join((u32::MAX - 3).to_string())).unwrap();

    // An unfinished read is not narrowed to the unreadable processes it saw.
    let blank = directory.path().join((u32::MAX - 4).to_string());
    fs::create_dir(&blank).unwrap();
    fs::write(blank.join("stat"), process_stat(u32::MAX - 4, "R", 1, 1, 1)).unwrap();
    fs::write(blank.join("cmdline"), b"").unwrap();
    assert!(matches!(
        surviving_process(&source, u32::MAX, directory.path(), &[]),
        Err(ScanError::Incomplete(_))
    ));
}

/// Leaving a process running covers that one process: not another one that
/// takes its PID later, and not one whose start couldn't be read.
#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn a_process_left_running_is_passed_over_only_while_it_is_the_same_process() {
    let directory = tempfile::tempdir().unwrap();
    let source = checkpoint(directory.path()).terminals.remove(0).source;
    let pid = u32::MAX - 1;
    protected_process(directory.path(), pid, "ssh-agent", pid, 100);
    let Err(ScanError::Unreadable(seen)) =
        surviving_process(&source, u32::MAX, directory.path(), &[])
    else {
        panic!("the process must be unreadable");
    };
    assert_eq!(
        surviving_process(&source, u32::MAX, directory.path(), &seen),
        Ok(None)
    );

    // PID and start ticks can recur across reboots.
    assert_eq!(seen[0].boot, crate::daemon::read_boot_id().unwrap());
    let mut previous_boot = seen.clone();
    previous_boot[0].boot = BootId::new("previous-boot");
    assert_eq!(
        surviving_process(&source, u32::MAX, directory.path(), &previous_boot),
        Err(ScanError::Unreadable(seen.clone()))
    );

    // The PID now names a later process.
    protected_process(directory.path(), pid, "ssh-agent", pid, 101);
    assert!(matches!(
        surviving_process(&source, u32::MAX, directory.path(), &seen),
        Err(ScanError::Unreadable(processes)) if processes.len() == 1
    ));

    // Another unreadable process is still named.
    protected_process(directory.path(), pid, "ssh-agent", pid, 100);
    protected_process(directory.path(), pid - 1, "gpg-agent", pid - 1, 50);
    assert!(matches!(
        surviving_process(&source, u32::MAX, directory.path(), &seen),
        Err(ScanError::Unreadable(processes))
            if processes.len() == 1 && processes[0].pid == pid - 1
    ));
    fs::remove_dir_all(directory.path().join((pid - 1).to_string())).unwrap();

    // Without a start time a PID alone identifies nothing.
    fs::write(
        directory.path().join(pid.to_string()).join("stat"),
        format!("{pid} (ssh-agent) S 1 {pid} {pid} 0"),
    )
    .unwrap();
    let Err(ScanError::Unreadable(unstarted)) =
        surviving_process(&source, u32::MAX, directory.path(), &[])
    else {
        panic!("the process must be unreadable");
    };
    assert!(surviving_process(&source, u32::MAX, directory.path(), &unstarted).is_err());
}

#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn an_unreadable_process_reusing_a_snapshotted_pid_cannot_inherit_its_identity() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let source = checkpoint(root).terminals.remove(0).source;
    let pid = u32::MAX - 1;
    protected_process(root, pid, "ssh-agent", pid, 100);
    let table = ProcessTable::read(root).unwrap();
    let scan = Scan::new(
        SurvivorEvidence::new(&source),
        &source,
        root,
        &table,
        BootId::new("current-boot"),
    );
    assert!(matches!(
        scan.inspect(pid),
        Ok(Inspected::Unreadable { process, .. }) if process.start == Some(100)
    ));

    protected_process(root, pid, "ssh-agent", pid, 200);
    assert!(matches!(scan.inspect(pid), Err(error) if error.contains("identity changed")));
}

#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn an_unreadable_process_reusing_a_snapshotted_pid_cannot_inherit_its_session_exclusion() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let source = checkpoint(root).terminals.remove(0).source;
    let pid = u32::MAX - 1;
    let leader = pid - 1;
    readable_process(root, leader, "S", "PATH=/bin\0", 50);
    protected_process(root, pid, "ssh-agent", leader, 100);
    let table = ProcessTable::read(root).unwrap();
    let scan = Scan::new(
        SurvivorEvidence::new(&source),
        &source,
        root,
        &table,
        BootId::new("current-boot"),
    );
    assert!(matches!(scan.inspect(pid), Ok(Inspected::Unrelated)));

    protected_process(root, pid, "ssh-agent", pid, 200);
    assert!(matches!(scan.inspect(pid), Err(error) if error.contains("identity changed")));
}

/// #2365: what the lineage's records prove rules an unreadable process out,
/// and nothing short of that does.
#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn a_lineage_record_rules_out_only_what_it_proves() {
    let directory = tempfile::tempdir().unwrap();
    let source = checkpoint(directory.path()).terminals.remove(0).source;
    let pid = u32::MAX - 1;
    protected_process(directory.path(), pid, "sshd-session", pid, 100);
    let uid = crate::daemon::current_uid();
    let set_cgroup = |cgroup: &str| {
        fs::write(
            directory.path().join(pid.to_string()).join("cgroup"),
            format!("0::{cgroup}\n"),
        )
        .unwrap();
    };
    let login = format!("/user.slice/user-{uid}.slice/session-4.scope");
    set_cgroup(&login);
    let ruled_out = |birth: Option<LineageBirth>, namespace: Option<&str>| match scan_for_survivor(
        SurvivorEvidence::new(&source),
        &source,
        u32::MAX,
        directory.path(),
        &[],
        || birth,
        namespace.map(str::to_owned),
    ) {
        Ok(None) => true,
        Err(ScanError::Unreadable(processes)) if processes.len() == 1 => false,
        other => panic!("{other:?}"),
    };
    let born = |since, contained_in: Option<&str>| {
        Some(LineageBirth::Born {
            since,
            contained_in: contained_in.map(str::to_owned),
            audit_sessions: None,
        })
    };
    assert!(!ruled_out(None, Some("ns")), "no records to go by");
    assert!(ruled_out(Some(LineageBirth::Unborn), None));
    assert!(
        ruled_out(born(101, None), None),
        "started before the lineage"
    );
    assert!(
        !ruled_out(born(100, None), None),
        "the same tick isn't before"
    );
    assert!(
        ruled_out(born(50, Some("ns")), Some("ns")),
        "outside the user manager"
    );
    assert!(
        !ruled_out(born(50, Some("ns")), Some("other")),
        "another view"
    );
    assert!(!ruled_out(born(50, Some("ns")), None));
    assert!(
        !ruled_out(born(50, None), Some("ns")),
        "a launch was outside"
    );
    set_cgroup(&format!(
        "/user.slice/user-{uid}.slice/user@{uid}.service/app.slice/ssh-agent.service"
    ));
    assert!(
        !ruled_out(born(50, Some("ns")), Some("ns")),
        "reachable from the lineage"
    );
    set_cgroup("ssh-agent.service");
    assert!(
        !ruled_out(born(50, Some("ns")), Some("ns")),
        "not a path from the root"
    );
    fs::remove_file(directory.path().join(pid.to_string()).join("cgroup")).unwrap();
    assert!(
        !ruled_out(born(50, Some("ns")), Some("ns")),
        "no cgroup to read"
    );
    assert!(ruled_out(born(101, Some("ns")), Some("ns")));
}

/// #7017: an unrelated SSH login can start after the terminal on a
/// system with no user manager. Its worker keeps the root monitor's
/// POSIX and audit sessions even when its environment is unreadable.
#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn an_unreadable_ssh_login_is_ruled_out_without_a_user_manager() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let source = checkpoint(root).terminals.remove(0).source;
    let monitor = u32::MAX - 2;
    let worker = u32::MAX - 1;
    let monitor_path = root.join(monitor.to_string());
    let worker_path = root.join(worker.to_string());
    fs::create_dir(&monitor_path).unwrap();
    fs::write(
        monitor_path.join("stat"),
        process_stat(monitor, "S", 1, monitor, 80),
    )
    .unwrap();
    fs::write(monitor_path.join("comm"), "sshd-session\n").unwrap();
    protected_process(root, worker, "sshd-session", monitor, 100);
    let set_worker = |parent, session| {
        fs::write(
            worker_path.join("stat"),
            process_stat(worker, "S", parent, session, 100),
        )
        .unwrap();
    };
    set_worker(monitor, monitor);
    let root_status = "Uid:\t0\t0\t0\t0\n";
    fs::write(monitor_path.join("status"), root_status).unwrap();
    fs::write(monitor_path.join("sessionid"), "12").unwrap();
    fs::write(worker_path.join("sessionid"), "12").unwrap();
    let ruled_out = |audit_sessions: Option<&[u32]>| match scan_for_survivor(
        SurvivorEvidence::new(&source),
        &source,
        u32::MAX,
        root,
        &[],
        || {
            Some(LineageBirth::Born {
                since: 50,
                contained_in: None,
                audit_sessions: audit_sessions.map(|sessions| sessions.iter().copied().collect()),
            })
        },
        None,
    ) {
        Ok(None) => true,
        Err(ScanError::Unreadable(processes)) if processes.len() == 1 => {
            assert_eq!(processes[0].pid, worker);
            false
        }
        other => panic!("{other:?}"),
    };
    assert!(ruled_out(Some(&[3, 7])), "another SSH login");
    assert!(
        !ruled_out(Some(&[3, 12])),
        "a login the lineage launched in"
    );
    assert!(!ruled_out(None), "a launch had no audit session");
    assert!(!ruled_out(Some(&[])), "an empty audit record");
    assert!(
        !ruled_out(Some(&[3, u32::MAX])),
        "an unknown recorded audit session"
    );

    set_worker(monitor, worker);
    assert!(!ruled_out(Some(&[3])), "a command in its own POSIX session");
    set_worker(1, monitor);
    assert!(!ruled_out(Some(&[3])), "a reparented descendant");
    set_worker(monitor, monitor);
    fs::write(monitor_path.join("status"), "Uid:\t1000\t0\t0\t0\n").unwrap();
    assert!(!ruled_out(Some(&[3])), "a parent with a non-root UID");
    fs::write(monitor_path.join("status"), root_status).unwrap();
    fs::write(worker_path.join("comm"), "ssh-agent\n").unwrap();
    assert!(!ruled_out(Some(&[3])), "another process in that login");
    fs::write(worker_path.join("comm"), "sshd-session\n").unwrap();
    fs::write(worker_path.join("sessionid"), "13").unwrap();
    assert!(
        !ruled_out(Some(&[3])),
        "a different audit session from the monitor"
    );
    fs::write(worker_path.join("sessionid"), u32::MAX.to_string()).unwrap();
    assert!(!ruled_out(Some(&[3])), "no audit session");
    fs::remove_file(worker_path.join("sessionid")).unwrap();
    assert!(!ruled_out(Some(&[3])), "a kernel without audit sessions");
}

/// An `ssh-agent -D` started in another shell is in that shell's session.
/// Nothing this terminal started can be, so a readable, unmarked leader rules
/// it out. Every way that inference could be wrong keeps it unreadable.
#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn an_unreadable_process_in_an_unmarked_session_is_ruled_out() {
    let directory = tempfile::tempdir().unwrap();
    let source = checkpoint(directory.path()).terminals.remove(0).source;
    let leader = u32::MAX - 2;
    let agent = u32::MAX - 1;
    let other = "CAGENTS_TERMINAL_ID=other-terminal\0";
    let unreadable = |directory: &Path| {
        matches!(
            surviving_process(&source, u32::MAX, directory, &[]),
            Err(ScanError::Unreadable(processes))
                if processes.iter().map(|process| process.pid).eq([agent])
        )
    };
    protected_process(directory.path(), agent, "ssh-agent", leader, 200);
    assert!(unreadable(directory.path()), "no leader to read");

    readable_process(directory.path(), leader, "S", other, 100);
    assert_eq!(
        surviving_process(&source, u32::MAX, directory.path(), &[]),
        Ok(None)
    );

    // The leader is this terminal's (and is itself a survivor), or its
    // evidence is a moment of exec, or a zombie, or a later process.
    readable_process(
        directory.path(),
        leader,
        "S",
        &format!("CAGENTS_RECOVERY_ORIGIN={}\0", source.id),
        100,
    );
    assert_eq!(
        surviving_process(&source, u32::MAX, directory.path(), &[])
            .unwrap()
            .map(|survivor| survivor.pid),
        Some(leader)
    );
    for (state, start) in [("Z", 100), ("S", 300)] {
        readable_process(directory.path(), leader, state, other, start);
        assert!(unreadable(directory.path()), "{state} {start}");
    }
    // The blank leader can't be ruled out itself either.
    readable_process(directory.path(), leader, "S", "", 100);
    assert!(matches!(
        surviving_process(&source, u32::MAX, directory.path(), &[]),
        Err(ScanError::Incomplete(_))
    ));

    // A process at the session's PID that doesn't lead it isn't its leader.
    readable_process(directory.path(), leader, "S", other, 100);
    fs::write(
        directory.path().join(leader.to_string()).join("stat"),
        process_stat(leader, "S", 1, 1, 100),
    )
    .unwrap();
    assert!(unreadable(directory.path()));

    // A leader whose own environment can't be read rules nothing out, as
    // for an SSH login's sshd-session under its root-owned monitor.
    protected_process(directory.path(), leader, "sshd-session", leader, 100);
    assert!(matches!(
        surviving_process(&source, u32::MAX, directory.path(), &[]),
        Err(ScanError::Unreadable(processes))
            if processes.iter().any(|process| process.pid == agent)
    ));
}

/// Linux cuts a process name at 15 bytes, which can split a character. One
/// such program mustn't block every Close and Retry, nor hide a survivor.
#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn a_process_name_cut_inside_a_character_neither_stops_a_scan_nor_hides_a_survivor() {
    let directory = tempfile::tempdir().unwrap();
    let source = checkpoint(directory.path()).terminals.remove(0).source;
    let name = &"обработка".as_bytes()[..15];
    assert!(std::str::from_utf8(name).is_err());
    let pid = u32::MAX - 1;
    readable_process(directory.path(), pid, "S", "PATH=/bin\0", 100);
    let process = directory.path().join(pid.to_string());
    let stat = process_stat(pid, "S", 1, pid, 100);
    let (before, after) = stat.split_once("process").unwrap();
    let stat = [before.as_bytes(), name, after.as_bytes()].concat();
    fs::write(process.join("stat"), stat).unwrap();
    fs::write(process.join("comm"), [name, b"\n"].concat()).unwrap();
    let scan = || surviving_process(&source, u32::MAX, directory.path(), &[]);
    assert_eq!(scan(), Ok(None));

    fs::write(
        process.join("environ"),
        format!("CAGENTS_TERMINAL_ID={}\0", source.id),
    )
    .unwrap();
    let survivor = scan().unwrap().unwrap();
    assert_eq!((survivor.pid, survivor.link), (pid, SurvivorLink::Lineage));
    assert_eq!(survivor.name.as_deref(), Some("обработ\u{fffd}"));

    // A record without what follows the name still proves nothing.
    fs::write(process.join("stat"), [before.as_bytes(), name].concat()).unwrap();
    assert!(matches!(scan(), Err(ScanError::Incomplete(_))));
}

/// A zombie shows no arguments for as long as its parent leaves it, and it
/// has stopped running, so it mustn't block every Close and Retry.
#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn a_zombie_does_not_fail_a_process_scan_but_a_lasting_blank_process_does() {
    let directory = tempfile::tempdir().unwrap();
    let source = checkpoint(directory.path()).terminals.remove(0).source;
    let process = directory.path().join("42");
    fs::create_dir(&process).unwrap();
    fs::write(process.join("cmdline"), b"").unwrap();

    fs::write(process.join("stat"), "42 (sleep) Z 1 41 41 0").unwrap();
    assert_eq!(
        ensure_no_surviving_process(&source, u32::MAX, directory.path()),
        Ok(())
    );

    fs::write(process.join("stat"), "42 (sleep) R 1 41 41 0").unwrap();
    let error = ensure_no_surviving_process(&source, u32::MAX, directory.path()).unwrap_err();
    assert!(
        error.contains("cannot inspect process invocation (42)"),
        "{error}"
    );
}

#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn a_process_scan_gets_past_a_moment_of_exec_but_not_a_lasting_unknown() {
    let mut scans = 0;
    let finished = settle(|| {
        scans += 1;
        if scans < 3 {
            Err("cannot inspect process invocation (42)".to_owned())
        } else {
            Ok(None::<u32>)
        }
    });
    assert_eq!(finished, Ok(None));
    assert_eq!(scans, 3);

    let mut scans = 0;
    let unknown = settle::<(), _>(|| {
        scans += 1;
        Err("cannot inspect process invocation (42)".to_owned())
    });
    assert!(unknown.is_err(), "unknown is not absent");
    assert_eq!(scans, 4);

    let mut scans = 0;
    let found = settle(|| {
        scans += 1;
        Ok::<_, String>(Some(42))
    });
    assert_eq!(found, Ok(Some(42)));
    assert_eq!(scans, 1, "a finished scan isn't repeated");
}

#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn systemd_unit_finds_each_spelling_of_the_named_unit() {
    let launch = |arguments: &[&str]| {
        let mut launch = LaunchRecipe::shell("/tmp".into()).unwrap();
        launch.program = "/usr/bin/systemd-run".into();
        launch.arguments = arguments
            .iter()
            .map(|argument| (*argument).into())
            .collect();
        launch
    };
    for arguments in [
        &["--user", "--scope", "--unit=named", "claude"][..],
        &["--user", "--scope", "--unit", "named", "claude"],
        &["--user", "--scope", "-u", "named", "claude"],
        &["--user", "--scope", "-unamed", "claude"],
    ] {
        assert_eq!(
            systemd_unit(&launch(arguments)),
            Some("named"),
            "{arguments:?}"
        );
    }
    // `--user` is not `-u`, and nothing after `--` is an option.
    assert_eq!(
        systemd_unit(&launch(&["--user", "--scope", "claude"])),
        None
    );
    assert_eq!(
        systemd_unit(&launch(&["--user", "--", "-u", "named"])),
        None
    );
    let mut other = launch(&["--unit=named"]);
    other.program = "env".into();
    assert_eq!(systemd_unit(&other), None);
}

#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn in_systemd_unit_matches_a_whole_unit_at_any_depth() {
    let base = "0::/user.slice/user-1000.slice/user@1000.service/app.slice";
    for (cgroup, unit, expected) in [
        (format!("{base}/named.scope\n"), "named", true),
        (format!("{base}/named.scope\n"), "named.scope", true),
        (format!("{base}/named.service\n"), "named.service", true),
        (format!("{base}/named.scope/inner\n"), "named", true),
        (format!("{base}/named-2.scope\n"), "named", false),
        (format!("{base}/other.scope\n"), "named", false),
        // A slice is not the unit the launch named.
        (format!("{base}\n"), "app", false),
        // Only the unified hierarchy is read.
        ("1:name=systemd:/named.scope\n".to_owned(), "named", false),
    ] {
        assert_eq!(in_systemd_unit(&cgroup, unit), expected, "{cgroup} {unit}");
    }
}

#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn recovery_distinguishes_exec_evidence_from_published_empty_environments() {
    let directory = tempfile::tempdir().unwrap();
    let source = checkpoint(directory.path()).terminals.remove(0).source;
    let process = directory.path().join("42");
    fs::create_dir(&process).unwrap();
    fs::write(process.join("stat"), b"42 (exec) D 1").unwrap();
    fs::write(process.join("cmdline"), b"").unwrap();
    fs::write(process.join("environ"), b"TERM_PROGRAM=cagents\0").unwrap();
    assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());

    fs::write(process.join("cmdline"), b"/bin/sleep\0").unwrap();
    fs::write(process.join("environ"), b"").unwrap();
    assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());

    let mut fields = ["0"; 49];
    fields[0] = "S";
    fields[1] = "1";
    fields[47] = "4096"; // stat fields 50/51: env_start and env_end.
    fields[48] = "4096";
    fs::write(
        process.join("stat"),
        format!("42 (empty environment) {}", fields.join(" ")),
    )
    .unwrap();
    assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_ok());

    fields[48] = "8192";
    fs::write(
        process.join("stat"),
        format!("42 (unread environment) {}", fields.join(" ")),
    )
    .unwrap();
    assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());

    fields[47] = "0";
    fields[48] = "0";
    fs::write(
        process.join("stat"),
        format!("42 (unpublished environment) {}", fields.join(" ")),
    )
    .unwrap();
    assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());

    fs::write(process.join("environ"), b"PATH=/bin\0").unwrap();
    assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_ok());
}

#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn exiting_namespace_init_does_not_hide_a_surviving_descendant() {
    let directory = tempfile::tempdir().unwrap();
    let source = checkpoint(directory.path()).terminals.remove(0).source;
    let parent = directory.path().join("42");
    fs::create_dir(&parent).unwrap();
    let mut fields = ["0"; 20];
    fields[0] = "S";
    fields[1] = "1";
    fields[6] = "4";
    fields[17] = "1";
    fields[19] = "123";
    let stat = |fields: &[&str]| format!("42 (namespace init) {}", fields.join(" "));
    fs::write(parent.join("stat"), stat(&fields)).unwrap();
    fs::write(parent.join("cmdline"), b"").unwrap();
    assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_ok());

    let child = directory.path().join("43");
    fs::create_dir(&child).unwrap();
    fs::write(child.join("stat"), "43 (writer) S 42").unwrap();
    fs::write(child.join("cmdline"), b"/bin/fish\0").unwrap();
    fs::write(
        child.join("environ"),
        format!("CAGENTS_TERMINAL_ID={}\0", source.id),
    )
    .unwrap();
    assert!(
        ensure_no_surviving_process(&source, u32::MAX, directory.path())
            .unwrap_err()
            .contains("live process (43)")
    );
    fs::remove_dir_all(child).unwrap();
    fields[17] = "2";
    fs::write(parent.join("stat"), stat(&fields)).unwrap();
    assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());
    fields[17] = "1";
    fields[6] = "0";
    fs::write(parent.join("stat"), stat(&fields)).unwrap();
    assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());
}

#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn recovery_ignores_unrelated_terminals_even_after_their_daemon_disappears() {
    use std::os::unix::fs::symlink;
    let directory = tempfile::tempdir().unwrap();
    let source = checkpoint(directory.path()).terminals.remove(0).source;
    let shell = directory.path().join("42");
    let daemon = directory.path().join("43");
    fs::create_dir(&shell).unwrap();
    fs::create_dir_all(daemon.join("fd")).unwrap();
    fs::write(shell.join("stat"), "42 (fish) S 43").unwrap();
    fs::write(shell.join("cmdline"), b"fish\0").unwrap();
    fs::write(
        shell.join("environ"),
        b"TERM_PROGRAM=cagents\0CAGENTS_TERMINAL_ID=other-terminal\0",
    )
    .unwrap();
    fs::write(daemon.join("stat"), "43 (cagentsd) S 1").unwrap();
    fs::write(daemon.join("cmdline"), b"cagentsd\0").unwrap();
    fs::write(daemon.join("environ"), b"PATH=/bin\0").unwrap();
    symlink(
        directory.path().join("other-instance/cagentsd.lock"),
        daemon.join("fd/7"),
    )
    .unwrap();
    for name in ["cagentsd", "cagentsd (deleted)"] {
        symlink(Path::new("/build/bin").join(name), daemon.join("exe")).unwrap();
        assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_ok());
        fs::remove_file(daemon.join("exe")).unwrap();
    }
    symlink("/build/bin/cagentsd-helper (deleted)", daemon.join("exe")).unwrap();
    assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_ok());
    fs::write(shell.join("environ"), b"TERM_PROGRAM=cagents\0").unwrap();
    assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_ok());
    // Exact terminal evidence still blocks duplication.
    fs::remove_file(daemon.join("exe")).unwrap();
    symlink("/build/bin/cagentsd (deleted)", daemon.join("exe")).unwrap();
    fs::write(
        shell.join("environ"),
        format!("CAGENTS_TERMINAL_ID={}\0", source.id),
    )
    .unwrap();
    assert!(ensure_no_surviving_process(&source, u32::MAX, directory.path()).is_err());
}

#[test]
#[cfg(feature = "host")]
fn antigravity_upgrade_keeps_the_issued_account_and_refuses_a_different_home() {
    use crate::account::Account;
    use crate::agent::Provider;

    let directory = tempfile::tempdir().unwrap();
    let provider = Provider::Antigravity;
    let home = directory.path().join("selected account");
    let account = Account::managed(provider, uuid::Uuid::new_v4(), home.clone());
    let mut source = crate::chat::fresh_session(
        provider,
        TerminalId::new(),
        directory.path().to_path_buf(),
        &account,
    )
    .unwrap();
    source.proof = Some(checkpoint(directory.path()).proof);
    source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    let mut effective = source.launch.clone();
    effective.recipe = effective.terminal_recipe().unwrap();
    assert_eq!(handoff::restored_chat(&source, &effective).unwrap(), source);
    assert_eq!(
        crate::agent::antigravity::selected_home(&effective.recipe.arguments),
        Ok(Some(home.as_path())),
    );
    Account::system(provider)
        .bind_home(&mut effective.recipe)
        .unwrap();
    assert!(handoff::restored_chat(&source, &effective).is_err());
}

#[test]
#[cfg(feature = "host")]
fn legacy_codex_migration_separates_issued_and_effective_recipes_and_refuses_mutation() {
    let directory = tempfile::tempdir().unwrap();
    let checkpoint = checkpoint(directory.path());
    let mut source = crate::chat::Session {
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Codex,
            recipe: LaunchRecipe {
                program: "codex".into(),
                arguments: vec![
                    "--remote".into(),
                    "unix://".into(),
                    "--model".into(),
                    "fixture-luna".into(),
                ],
                working_directory: directory.path().into(),
                environment: [("CODEX_HOME".into(), "/fixture/managed-account".into())].into(),
                unset_environment: ["OPENAI_API_KEY".into()].into(),
            },
            session_id: None,
            draft_model: None,
        },
        proof: Some(checkpoint.proof.clone()),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    assert!(source.claim_owned_codex_listener(directory.path(), &checkpoint.proof));
    source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    let mut effective = source.launch.clone();
    effective.recipe = effective.terminal_recipe().unwrap();
    assert_ne!(effective.recipe, source.launch.recipe);
    let restored = handoff::restored_chat(&source, &effective).unwrap();
    assert_eq!(restored, source);
    let store = Store::open(directory.path()).unwrap();
    let mut replacement = restored.clone();
    replacement.proof.as_mut().unwrap().host_incarnation = "second-daemon".into();
    store
        .record_recovered(&[handoff::RecoveredChat {
            evidence: handoff::Chat {
                source: source.clone(),
                launch: effective.clone(),
                previous_sources: Vec::new(),
            },
            replacement: replacement.clone(),
            aliases: Vec::new(),
        }])
        .unwrap();
    let mut third = replacement.clone();
    third.proof.as_mut().unwrap().host_incarnation = "third-daemon".into();
    assert!(store.recovered_sources(&source, &third).unwrap().is_some());
    assert!(
        store
            .recovered_sources(&replacement, &third)
            .unwrap()
            .is_some()
    );
    let mut unrelated = third.clone();
    unrelated
        .launch
        .recipe
        .environment
        .insert("CODEX_HOME".into(), "/another-account".into());
    assert!(
        store
            .recovered_sources(&source, &unrelated)
            .unwrap()
            .is_none()
    );
    assert!(
        store.load().unwrap().is_none(),
        "completed evidence cannot be replayed as an execution checkpoint"
    );
    assert_eq!(
        fs::metadata(directory.path().join("daemon-upgrade.recovered.json"))
            .unwrap()
            .mode()
            & 0o777,
        0o600
    );
    store.retire_recovered(source.id).unwrap();
    assert!(store.recovered_sources(&source, &third).unwrap().is_none());
    for mutation in 0..6 {
        let mut changed = effective.clone();
        match mutation {
            0 => changed.recipe.program = "another-codex".into(),
            1 => changed.recipe.working_directory = "/another-project".into(),
            2 => {
                changed
                    .recipe
                    .environment
                    .insert("CODEX_HOME".into(), "/another-account".into());
            }
            3 => {
                changed.recipe.unset_environment.clear();
            }
            4 => changed.recipe.arguments.push("--different-option".into()),
            _ => changed.provider = crate::agent::Provider::Claude,
        }
        assert!(
            handoff::restored_chat(&source, &changed).is_err(),
            "mutation {mutation}"
        );
    }
    let mut changed = source.clone();
    changed.owned_codex_listener.as_mut().unwrap().socket = "/another-listener".into();
    assert!(handoff::restored_chat(&changed, &effective).is_err());
}

#[test]
fn native_upgrade_capacity_round_trips_supported_inventory_without_evidence_loss() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path()).unwrap();
    let mut checkpoint = checkpoint(directory.path());
    checkpoint.terminals.clear();
    let maximum = crate::native_chat_capacity::MAX_LIMIT as usize;
    for _ in 0..maximum {
        let thread = uuid::Uuid::new_v4().to_string();
        let source = crate::chat::Session {
            id: TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe: LaunchRecipe {
                    program: "claude".into(),
                    arguments: vec!["--resume".into(), thread.clone()],
                    working_directory: directory.path().into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some(thread),
                draft_model: None,
            },
            proof: Some(checkpoint.proof.clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        checkpoint.chats.push(handoff::Chat {
            launch: source.launch.clone(),
            source,
            previous_sources: Vec::new(),
        });
    }
    for count in [129, maximum] {
        let mut inventory = checkpoint.clone();
        inventory.chats.truncate(count);
        store.save(&inventory).unwrap();
        let loaded = store.load().unwrap().unwrap();
        assert_eq!(loaded.chats.len(), count);
        assert_eq!(loaded.chats[0].source, inventory.chats[0].source);
        assert_eq!(
            loaded.chats[count - 1].source,
            inventory.chats[count - 1].source
        );
        let recovered = inventory
            .chats
            .iter()
            .map(|chat| handoff::RecoveredChat {
                evidence: chat.clone(),
                replacement: chat.source.clone(),
                aliases: Vec::new(),
            })
            .collect::<Vec<_>>();
        store.record_recovered(&recovered).unwrap();
        let unattached = inventory
            .chats
            .iter()
            .map(|chat| handoff::UnattachedChat::new(chat.clone(), "holder unavailable".into()))
            .collect::<Vec<_>>();
        store.record_unattached(&unattached, &[]).unwrap();
        assert_eq!(store.unattached().unwrap().len(), count);
        assert_eq!(
            store.unattached().unwrap()[0].id,
            inventory.chats[0].source.id
        );
    }
    let before = fs::read(&store.path).unwrap();
    let mut overflow = checkpoint.clone();
    overflow.chats.push(checkpoint.chats[0].clone());
    assert!(
        store
            .save(&overflow)
            .unwrap_err()
            .contains("session limits")
    );
    assert_eq!(fs::read(&store.path).unwrap(), before);
    // Byte overflow must refuse even a count-supported checkpoint atomically.
    checkpoint.chats[0]
        .source
        .launch
        .recipe
        .environment
        .insert("PAYLOAD".into(), "x".repeat(8 * 1024 * 1024));
    checkpoint.chats[0].launch = checkpoint.chats[0].source.launch.clone();
    assert!(store.save(&checkpoint).unwrap_err().contains("8 MiB"));
    assert_eq!(fs::read(&store.path).unwrap(), before);
    let recovered_file = directory.path().join("daemon-upgrade.recovered.json");
    let previous = fs::read(&recovered_file).unwrap();
    let oversized = handoff::RecoveredChat {
        evidence: checkpoint.chats[0].clone(),
        replacement: checkpoint.chats[0].source.clone(),
        aliases: Vec::new(),
    };
    assert!(
        store
            .record_recovered(&[oversized])
            .unwrap_err()
            .contains("8 MiB")
    );
    assert_eq!(fs::read(&recovered_file).unwrap(), previous);
}

#[test]
fn retained_native_checkpoint_requires_a_holder_aware_reader() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path()).unwrap();
    let mut checkpoint = checkpoint(directory.path());
    checkpoint.terminals.clear();
    let mut source = crate::chat::Session {
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Codex,
            recipe: LaunchRecipe {
                program: "codex".into(),
                arguments: vec!["--remote".into(), "unix://".into()],
                working_directory: directory.path().into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        },
        proof: Some(checkpoint.proof.clone()),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    assert!(source.claim_owned_codex_listener(directory.path(), &checkpoint.proof));
    source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    source.native_continuity = crate::chat::NativeContinuity::Durable {
        provider_version: "0.157.1".into(),
    };
    checkpoint.chats.push(handoff::Chat {
        launch: source.launch.clone(),
        source,
        previous_sources: Vec::new(),
    });
    store.save(&checkpoint).unwrap();
    let mut saved: serde_json::Value =
        serde_json::from_slice(&fs::read(&store.path).unwrap()).unwrap();
    assert_eq!(saved["version"], 3);
    store.load().unwrap().unwrap().validate().unwrap();
    saved["version"] = serde_json::json!(2);
    fs::write(&store.path, serde_json::to_vec(&saved).unwrap()).unwrap();
    assert!(
        store.load().is_err(),
        "durable ownership cannot masquerade as recipe-only recovery"
    );
}

#[test]
fn durable_handoff_preserves_source_and_requires_confirmed_shutdown() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path()).unwrap();
    let mut checkpoint = checkpoint(directory.path());
    store.save(&checkpoint).unwrap();
    let prepared = store.load().unwrap().unwrap();
    assert!(prepared.require_ready().is_err());
    assert_eq!(prepared.terminals[0].source, checkpoint.terminals[0].source);
    assert_eq!(fs::metadata(&store.path).unwrap().mode() & 0o777, 0o600);
    checkpoint.phase = Phase::Ready;
    store.save(&checkpoint).unwrap();
    store.load().unwrap().unwrap().require_ready().unwrap();
    checkpoint.phase = Phase::Restoring;
    store.save(&checkpoint).unwrap();
    assert!(store.load().unwrap().unwrap().require_ready().is_err());
    // A second load cannot convert an uncertain partial restore into replay.
    assert!(store.load().unwrap().unwrap().require_ready().is_err());
}

#[test]
fn ready_restore_uses_only_the_acknowledged_checkpoint_bytes() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path()).unwrap();
    let mut checkpoint = checkpoint(directory.path());
    checkpoint.phase = Phase::Ready;
    store.save(&checkpoint).unwrap();
    let captured = store.checkpoint_status().unwrap().unwrap();
    let restored = store
        .load_for_restore(Some(&captured.digest))
        .unwrap()
        .unwrap();
    assert_eq!(restored.proof, checkpoint.proof);
    assert_eq!(restored.phase, Phase::Ready);

    // A different valid Ready checkpoint from the same daemon still has
    // no authority under the acknowledged capture.
    checkpoint.terminals.clear();
    store.save(&checkpoint).unwrap();
    let changed = fs::read(&store.path).unwrap();
    assert_eq!(
        store.load_for_restore(Some(&captured.digest)).unwrap_err(),
        "The acknowledged Ready checkpoint changed before restoration"
    );
    assert_eq!(fs::read(&store.path).unwrap(), changed);
    assert!(store.load().unwrap().unwrap().terminals.is_empty());

    fs::remove_file(&store.path).unwrap();
    assert_eq!(
        store.load_for_restore(Some(&captured.digest)).unwrap_err(),
        "The acknowledged Ready checkpoint disappeared before restoration"
    );
    assert!(store.load().unwrap().is_none());
}

#[test]
fn checkpoint_rejects_forged_sources_and_duplicate_exact_writers() {
    let directory = tempfile::tempdir().unwrap();
    let mut checkpoint = checkpoint(directory.path());
    let mut forged = checkpoint.terminals[0].clone();
    forged.source.id = TerminalId::new();
    forged.source.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: forged.recipe.clone(),
        last_exit: None,
    };
    checkpoint.terminals.push(forged);
    assert!(checkpoint.validate().is_err());
    checkpoint.terminals.pop();
    let terminal = &mut checkpoint.terminals[0];
    terminal.source.launch.program = "claude".into();
    terminal.source.launch.arguments = vec![
        "--resume".into(),
        "12345678-1234-4234-8234-123456789abc".into(),
    ];
    terminal.recipe = recovery_recipe(&terminal.source).unwrap();
    let mut duplicate = terminal.clone();
    duplicate.source.id = TerminalId::new();
    checkpoint.terminals.push(duplicate);
    assert!(checkpoint.validate().is_err());
}

fn carry(terminal: Terminal) -> Carried {
    Carried {
        source: terminal.source,
        previous_sources: terminal.previous_sources,
        relaunches: terminal.relaunches,
        options: terminal.options,
    }
}

#[test]
fn only_a_checkpoint_that_carries_terminals_needs_the_newer_format() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path()).unwrap();
    let written = || -> serde_json::Value {
        serde_json::from_slice(&fs::read(&store.path).unwrap()).unwrap()
    };
    // A daemon from before carrying can still replay what does not carry.
    let mut checkpoint = checkpoint(directory.path());
    store.save(&checkpoint).unwrap();
    assert_eq!(written()["version"], 1);
    assert!(written().get("carried").is_none());
    store.load().unwrap().unwrap().validate().unwrap();

    let terminal = checkpoint.terminals.pop().unwrap();
    checkpoint.carried.push(carry(terminal));
    store.save(&checkpoint).unwrap();
    assert_eq!(written()["version"], 2);
    let loaded = store.load().unwrap().unwrap();
    loaded.validate().unwrap();
    assert_eq!(loaded.carried[0].source, checkpoint.carried[0].source);
    // Carried terminals never pass as an older format that ignores them.
    let mut mislabelled = written();
    mislabelled["version"] = 1.into();
    fs::write(&store.path, serde_json::to_vec(&mislabelled).unwrap()).unwrap();
    assert!(store.load().is_err());
}

#[test]
fn retained_chat_accepts_only_its_exact_carried_console() {
    let directory = tempfile::tempdir().unwrap();
    let mut saved = retained_claude_checkpoint(directory.path());
    let mut console = carry(checkpoint(directory.path()).terminals.remove(0));
    console.source.id = saved.chats[0].source.id;
    let mut issued = console.source.clone();
    issued.continuity = TerminalContinuity::Live {
        host_session_id: saved.proof.host_session_id.clone(),
        boot_id: saved.proof.boot_id.clone(),
        host_incarnation: saved.proof.host_incarnation.clone(),
    };
    saved.chats[0].source.terminal = Some(Box::new(issued));
    saved.carried.push(console);
    saved
        .validate()
        .expect("one retained execution may carry its exact console");
    for mutation in 0..9 {
        let mut forged = saved.clone();
        match mutation {
            0 => forged.carried[0]
                .source
                .launch
                .arguments
                .push("--other".into()),
            1 => forged.carried[0].source.transcript_path = None,
            2 => forged.carried[0].source.recovery_origin = Some(TerminalId::new()),
            3 => forged.carried[0].source.resume_hint = Some("unissued".into()),
            4 => forged.chats[0].source.terminal.as_mut().unwrap().id = TerminalId::new(),
            5 => {
                forged.chats[0].source.terminal.as_mut().unwrap().continuity =
                    TerminalContinuity::RelaunchAvailable {
                        recipe: forged.carried[0].source.launch.clone(),
                        last_exit: None,
                    }
            }
            6 => {
                forged.chats[0].source.native_continuity =
                    crate::chat::NativeContinuity::ReconnectOnly
            }
            7 => forged.chats[0].source.terminal = None,
            8 => forged.carried.push(forged.carried[0].clone()),
            _ => unreachable!(),
        }
        assert!(
            forged.validate().is_err(),
            "accepted forged console mutation {mutation}"
        );
    }
    for provider in [
        crate::agent::Provider::Claude,
        crate::agent::Provider::Codex,
    ] {
        let mut known = saved.clone();
        let source = &mut known.chats[0].source;
        if provider == crate::agent::Provider::Codex {
            source.launch.provider = provider;
            source.launch.recipe.program = "codex".into();
            source.launch.recipe.arguments = vec!["--remote".into(), "unix://".into()];
            assert!(source.claim_owned_codex_listener(directory.path(), &known.proof));
            source.native_continuity = crate::chat::NativeContinuity::Durable {
                provider_version: "0.157.1".into(),
            };
        }
        source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        known.chats[0].launch = known.chats[0].source.launch.clone();
        known
            .validate()
            .expect("a retained confirmed thread may carry its exact console");
        let recipe = known.chats[0].launch.terminal_recipe().unwrap();
        // A paired console does not excuse a second execution elsewhere
        // that writes this same thread, even when the console has no hint.
        let mut duplicate = known.clone();
        let mut writer = checkpoint(directory.path()).terminals.remove(0);
        writer.source.launch = recipe.clone();
        writer.recipe = recipe.clone();
        duplicate.terminals.push(writer);
        assert!(duplicate.validate().is_err());
        // The console's own exact observed thread is the same execution,
        // not a second provider writer.
        let hint = crate::model::agent_recovery::hint_from_launch(&recipe);
        known.carried[0].source.resume_hint = hint.clone();
        known.chats[0].source.terminal.as_mut().unwrap().resume_hint = hint;
        known
            .validate()
            .expect("the paired execution may share its observed thread");
    }
}

#[test]
fn carried_terminals_keep_one_identity_one_writer_and_a_consistent_lineage() {
    let directory = tempfile::tempdir().unwrap();
    let mut checkpoint = checkpoint(directory.path());
    let relaunched = checkpoint.terminals[0].clone();

    // One terminal cannot be both relaunched and carried.
    checkpoint.carried.push(carry(relaunched.clone()));
    assert!(checkpoint.validate().is_err());

    // A terminal carried once before launched exactly as its source did;
    // one relaunched before launched the source's safe recipe.
    let mut carried = carry(relaunched.clone());
    carried.source.id = TerminalId::new();
    let mut earlier = carried.source.clone();
    earlier.continuity = TerminalContinuity::DetachedSameBoot {
        host_session_id: HostSessionId::new("earlier-daemon"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("earlier"),
    };
    carried.previous_sources.push(earlier);
    checkpoint.carried[0] = carried.clone();
    checkpoint.validate().unwrap();
    let mut forged = checkpoint.clone();
    forged.carried[0].previous_sources[0].launch.arguments = vec!["-c".into(), "rm".into()];
    assert!(forged.validate().is_err());
    let mut foreign = checkpoint.clone();
    foreign.carried[0].source.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: carried.source.launch.clone(),
        last_exit: None,
    };
    assert!(foreign.validate().is_err());

    // A carried agent still writes its conversation, so nothing restarts
    // another writer of it.
    let exact = LaunchRecipe {
        program: "claude".into(),
        arguments: vec![
            "--resume".into(),
            "12345678-1234-4234-8234-123456789abc".into(),
        ],
        ..relaunched.recipe.clone()
    };
    let mut writers = checkpoint.clone();
    writers.carried[0].previous_sources.clear();
    writers.carried[0].source.launch = exact.clone();
    writers.validate().unwrap();
    let mut observed = checkpoint.clone();
    observed.carried[0].previous_sources.clear();
    observed.carried[0].source.resume_hint = crate::model::agent_recovery::hint_from_launch(&exact);
    observed.validate().unwrap();
    observed.terminals[0].source.launch = exact.clone();
    observed.terminals[0].recipe = recovery_recipe(&observed.terminals[0].source).unwrap();
    assert!(observed.validate().is_err());
    writers.terminals[0].source.launch = exact.clone();
    writers.terminals[0].recipe = recovery_recipe(&writers.terminals[0].source).unwrap();
    assert!(writers.validate().is_err());
}

/// An agent that moved on with `/clear` or `/resume` keeps its first
/// conversation in its arguments. Opening that one elsewhere must not stop an
/// update that keeps both running.
#[test]
fn a_carried_agent_lets_others_keep_the_conversation_it_left() {
    let directory = tempfile::tempdir().unwrap();
    let mut saved = checkpoint(directory.path());
    let terminal = saved.terminals.remove(0);
    let resuming = |id: &str| LaunchRecipe {
        program: "claude".into(),
        arguments: vec!["--resume".into(), id.into()],
        ..terminal.recipe.clone()
    };
    let left = "12345678-1234-4234-8234-123456789abc";
    let current = "22345678-1234-4234-8234-123456789abc";
    let mut moved = carry(terminal.clone());
    moved.source.launch = resuming(left);
    moved.source.resume_hint = crate::model::agent_recovery::hint_from_launch(&resuming(current));
    saved.carried.push(moved);
    let carried_in = |id: &str| {
        let mut other = carry(terminal.clone());
        other.source.id = TerminalId::new();
        other.source.launch = resuming(id);
        let mut saved = saved.clone();
        saved.carried.push(other);
        saved
    };
    let refused = |saved: &Checkpoint| {
        let error = saved.validate().unwrap_err();
        assert!(error.contains("duplicate conversation writers"), "{error}");
    };
    carried_in(left).validate().unwrap();
    refused(&carried_in(current));

    let mut chat = retained_claude_checkpoint(directory.path()).chats.remove(0);
    chat.source.launch.session_id = Some(left.into());
    chat.launch = chat.source.launch.clone();
    let mut retained = saved.clone();
    retained.chats.push(chat);
    retained.validate().unwrap();

    // Starting another writer of it would meet the first agent's arguments.
    let mut restarted = saved.clone();
    let mut writer = terminal.clone();
    writer.source.id = TerminalId::new();
    writer.source.launch = resuming(left);
    writer.recipe = recovery_recipe(&writer.source).unwrap();
    restarted.terminals.push(writer);
    refused(&restarted);
    let chat = &mut retained.chats[0];
    chat.source.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
    refused(&retained);
}

#[test]
fn unattached_conversations_are_recorded_exactly_bounded_and_retired() {
    use handoff::{Chat, UnattachedChat};
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path()).unwrap();
    assert!(store.unattached().unwrap().is_empty());
    store.retire_unattached(TerminalId::new()).unwrap();
    let unattached = |reason: &str| {
        let source = crate::chat::Session {
            id: TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Codex,
                recipe: LaunchRecipe {
                    program: "codex".into(),
                    arguments: vec!["resume".into()],
                    working_directory: directory.path().into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some(uuid::Uuid::new_v4().to_string()),
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: crate::chat::NativeContinuity::Durable {
                provider_version: "0.157.1".into(),
            },
        };
        UnattachedChat::new(
            Chat {
                launch: source.launch.clone(),
                source,
                previous_sources: Vec::new(),
            },
            reason.into(),
        )
    };
    let first = unattached("no rollout found for thread id");
    let second = unattached(&"é".repeat(4096));
    assert_eq!(second.summary.reason.len(), 4096, "reasons are bounded");
    store
        .record_unattached(&[first.clone(), second.clone()], &[])
        .unwrap();
    assert_eq!(
        fs::metadata(store.unattached_path()).unwrap().mode() & 0o777,
        0o600
    );
    assert_eq!(
        store.unattached().unwrap(),
        vec![first.summary.clone(), second.summary.clone()]
    );
    assert_eq!(
        first.summary.conversation, first.evidence.launch.session_id,
        "the confirmed conversation is named"
    );
    // A later restore of the same conversation replaces its entry.
    let mut again = first.clone();
    again.summary.reason = "The durable native holder is unavailable".into();
    store
        .record_unattached(std::slice::from_ref(&again), &[])
        .unwrap();
    assert_eq!(
        store.unattached().unwrap(),
        vec![second.summary.clone(), again.summary.clone()]
    );
    // Readers need only the summary, whatever evidence a newer daemon keeps.
    let exact = fs::read(store.unattached_path()).unwrap();
    let mut report: serde_json::Value = serde_json::from_slice(&exact).unwrap();
    report["conversations"][0]["evidence"] = serde_json::json!({ "future": [1, 2] });
    fs::write(
        store.unattached_path(),
        serde_json::to_vec(&report).unwrap(),
    )
    .unwrap();
    assert_eq!(store.unattached().unwrap()[0], second.summary);
    // The daemon never rewrites evidence it cannot read exactly.
    assert!(store.retire_unattached(second.summary.id).is_err());
    fs::write(store.unattached_path(), exact).unwrap();
    store.retire_unattached(second.summary.id).unwrap();
    assert_eq!(store.unattached().unwrap(), vec![again.summary.clone()]);
    // The record stays bounded, giving way oldest first.
    let many = (0..crate::native_chat_capacity::MAX_LIMIT + 2)
        .map(|_| unattached("unavailable"))
        .collect::<Vec<_>>();
    store.record_unattached(&many, &[]).unwrap();
    let listed = store.unattached().unwrap();
    assert_eq!(
        listed.len(),
        crate::native_chat_capacity::MAX_LIMIT as usize
    );
    assert_eq!(listed[0], many[2].summary);
    // Resolution and new refusals land in one replacement.
    let resolved = many[2..]
        .iter()
        .map(|entry| entry.summary.id)
        .collect::<Vec<_>>();
    store
        .record_unattached(std::slice::from_ref(&second), &resolved)
        .unwrap();
    assert_eq!(store.unattached().unwrap(), vec![second.summary.clone()]);
    store.record_unattached(&[], &[second.summary.id]).unwrap();
    assert!(
        !store.unattached_path().exists(),
        "nothing left needs attention"
    );
    // Byte overflow preserves all prior evidence and refuses the replacement.
    let bulky = |reason: &str| {
        let mut entry = unattached(reason);
        entry.evidence.launch.recipe.environment =
            [("PAYLOAD".into(), "x".repeat(3 * 1024 * 1024))].into();
        entry
    };
    let (old, newer, newest) = (bulky("old"), bulky("newer"), bulky("newest"));
    store
        .record_unattached(&[old.clone(), newer.clone()], &[])
        .unwrap();
    let before = fs::read(store.unattached_path()).unwrap();
    let error = store
        .record_unattached(std::slice::from_ref(&newest), &[])
        .unwrap_err();
    assert!(error.contains("8 MiB"), "{error}");
    assert_eq!(fs::read(store.unattached_path()).unwrap(), before);
    store
        .record_unattached(&[], &[newer.summary.id, old.summary.id])
        .unwrap();
    assert!(!store.unattached_path().exists());
    // Unreadable evidence is an error, never an empty report.
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(store.unattached_path())
        .unwrap()
        .write_all(br#"{"version":2,"conversations":[]}"#)
        .unwrap();
    let error = store.unattached().unwrap_err();
    assert!(error.contains("Unsupported"), "{error}");
    // Recording never waits on, or overwrites, evidence it cannot read.
    store.record_unattached(&[], &[first.summary.id]).unwrap();
    assert!(
        store.unattached().is_err(),
        "resolving alone never sets evidence aside"
    );
    store
        .record_unattached(std::slice::from_ref(&first), &[])
        .unwrap();
    assert_eq!(store.unattached().unwrap(), vec![first.summary.clone()]);
    let aside = fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.to_string_lossy().ends_with(".unreadable.json"))
        .collect::<Vec<_>>();
    assert_eq!(aside.len(), 1);
    assert_eq!(
        fs::read(&aside[0]).unwrap(),
        br#"{"version":2,"conversations":[]}"#
    );
}

#[test]
fn abandoning_again_keeps_both_checkpoints() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path()).unwrap();
    let first = checkpoint(directory.path());
    store.save(&first).unwrap();
    let archive = store.archive().unwrap();
    let evidence = fs::read(&archive).unwrap();
    assert!(store.load().unwrap().is_none());
    let second = checkpoint(directory.path());
    store.save(&second).unwrap();
    let later = store.archive().unwrap();
    assert_ne!(later, archive);
    assert_eq!(fs::read(&archive).unwrap(), evidence);
    assert!(store.load().unwrap().is_none());
    assert_eq!(
        store
            .abandoned_checkpoints()
            .unwrap()
            .map(|archive| read_archive(archive).terminals[0].source.id)
            .collect::<Vec<_>>(),
        [first.terminals[0].source.id, second.terminals[0].source.id],
        "the next daemon reads conversation IDs from both"
    );
}

/// What a start in the boot `later` does on the computer that saved the
/// checkpoint, whose update hadn't finished.
fn restart_here(store: &Store, later: &BootId) -> Result<EndedByReboot, String> {
    store.archive_ended_by_reboot(later, |_| BootComputer::This, || false)
}

/// Nothing an update left running outlives a reboot, so no phase of its
/// checkpoint may hold back the next start. Within its boot, each still does,
/// another computer's refuses the start, and one of an unknown computer is
/// left for restore to decide.
#[test]
fn a_checkpoint_from_an_earlier_boot_is_set_aside_whatever_its_phase() {
    use std::os::unix::fs::PermissionsExt;
    let later = BootId::new("later");
    for phase in [Phase::Prepared, Phase::Ready, Phase::Restoring] {
        for preserve_carried in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let store = Store::open(directory.path()).unwrap();
            assert_eq!(restart_here(&store, &later), Ok(EndedByReboot::No));
            let mut saved = checkpoint(directory.path());
            saved.phase = phase;
            saved.preserve_carried = preserve_carried;
            store.save(&saved).unwrap();
            let evidence = fs::read(&store.path).unwrap();

            assert_eq!(
                restart_here(&store, &saved.proof.boot_id),
                Ok(EndedByReboot::No)
            );
            for (ran_on, settled, left) in [
                (BootComputer::Unknown, false, EndedByReboot::LeftForRestore),
                (BootComputer::Unknown, true, EndedByReboot::LeftForRestore),
                (
                    BootComputer::Another,
                    false,
                    EndedByReboot::AnotherComputers,
                ),
                (
                    BootComputer::Another,
                    true,
                    // Only a Prepared checkpoint is ever settled.
                    if phase == Phase::Prepared {
                        EndedByReboot::LeftForRestore
                    } else {
                        EndedByReboot::AnotherComputers
                    },
                ),
            ] {
                assert_eq!(
                    store.archive_ended_by_reboot(&later, |_| ran_on, || settled),
                    Ok(left)
                );
                assert_eq!(fs::read(&store.path).unwrap(), evidence);
                assert!(store.set_aside().sources.is_empty());
                assert_eq!(store.abandoned_checkpoints().unwrap().count(), 0);
            }

            let ended = store.archive_ended_by_reboot(
                &later,
                |boot| {
                    assert_eq!(*boot, saved.proof.boot_id);
                    BootComputer::This
                },
                || false,
            );
            let (source, archive) = match ended {
                Ok(EndedByReboot::SetAside { source, archive }) => (source, archive),
                other => panic!("a checkpoint this computer saved is set aside: {other:?}"),
            };
            assert_eq!(source, saved.proof);
            assert_eq!(fs::read(archive).unwrap(), evidence);
            assert!(!store.path.exists());
            assert_eq!(store.abandoned_checkpoints().unwrap().count(), 1);
            assert_eq!(store.set_aside().sources, [saved.proof]);
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path()).unwrap();
    let write = |value: &serde_json::Value| {
        fs::write(&store.path, serde_json::to_vec(value).unwrap()).unwrap();
        fs::set_permissions(&store.path, fs::Permissions::from_mode(0o600)).unwrap();
    };
    store.save(&checkpoint(directory.path())).unwrap();
    let mut damaged: serde_json::Value =
        serde_json::from_slice(&fs::read(&store.path).unwrap()).unwrap();
    damaged["terminals"] = "damaged".into();
    write(&damaged);
    assert!(store.load().is_err());
    assert!(
        matches!(
            restart_here(&store, &later),
            Ok(EndedByReboot::SetAside { .. })
        ),
        "a reboot ended the writers of a checkpoint whose sessions can't be read"
    );

    damaged["proof"] = serde_json::Value::Null;
    write(&damaged);
    assert_eq!(
        restart_here(&store, &later),
        Ok(EndedByReboot::No),
        "a checkpoint of an unknown boot is left for restore to refuse"
    );
    assert!(store.path.exists());
}

fn read_archive(archive: Result<AbandonedArchive, String>) -> Checkpoint {
    match archive {
        Ok(AbandonedArchive::Read(checkpoint)) => *checkpoint,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_settled_checkpoint_from_an_earlier_boot_is_archived_without_a_note() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path()).unwrap();
    let saved = checkpoint(directory.path());
    assert_eq!(saved.phase, Phase::Prepared);
    store.save(&saved).unwrap();
    let evidence = fs::read(&store.path).unwrap();
    let ended = store.archive_ended_by_reboot(
        &BootId::new("later"),
        |_| BootComputer::This,
        || {
            assert!(store.path.exists(), "asked before the file moves");
            true
        },
    );
    let archive = match ended {
        Ok(EndedByReboot::Finished { archive }) => archive,
        other => panic!("{other:?}"),
    };
    assert_eq!(fs::read(archive).unwrap(), evidence);
    assert!(!store.path.exists());
    assert!(store.set_aside().sources.is_empty());
}

fn ended_update(directory: &Path, session: &str) -> handoff::Checkpoint {
    let mut saved = checkpoint(directory);
    saved.proof.host_session_id = HostSessionId::new(session);
    saved.terminals.clear();
    saved.carried.clear();
    saved.chats.clear();
    saved
}

#[test]
fn an_update_a_reboot_ended_stays_noted_until_it_is_saved() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path()).unwrap();
    let marker = directory.path().join("daemon-upgrade.set-aside.json");
    let later = BootId::new("later");
    let first = ended_update(directory.path(), "first");
    store.save(&first).unwrap();

    // The archive fails: nothing is lost, and the next start tries again.
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o500)).unwrap();
    let refused = restart_here(&store, &later);
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
    // Root writes anywhere.
    if crate::daemon::current_uid() != 0 {
        assert!(refused.is_err(), "{refused:?}");
        assert!(store.path.exists());
        assert!(!marker.exists());
        assert!(matches!(
            restart_here(&store, &later),
            Ok(EndedByReboot::SetAside { .. })
        ));
    }

    // This start ends before it saves anything, and another update follows.
    let second = ended_update(directory.path(), "second");
    store.save(&second).unwrap();
    restart_here(&store, &later).unwrap();
    let reopened = Store::open(directory.path()).unwrap();
    assert_eq!(
        reopened.set_aside().sources,
        [first.proof.clone(), second.proof.clone()],
        "latest last"
    );
    assert_eq!(
        fs::metadata(&marker).unwrap().permissions().mode() & 0o777,
        0o600
    );
    reopened
        .forget_set_aside(std::slice::from_ref(&first.proof))
        .unwrap();
    assert_eq!(reopened.set_aside().sources, [second.proof.clone()]);
    reopened.forget_set_aside(&[second.proof]).unwrap();
    assert!(!marker.exists());
    reopened.forget_set_aside(&[first.proof]).unwrap();
}

#[test]
fn an_abandoned_update_is_told_from_one_a_reboot_ended() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path()).unwrap();
    // Nothing is left to abandon.
    store.note_abandonment().unwrap();
    assert!(store.set_aside().sources.is_empty());

    let rebooted = ended_update(directory.path(), "rebooted");
    store.save(&rebooted).unwrap();
    restart_here(&store, &BootId::new("later")).unwrap();
    let abandoned = ended_update(directory.path(), "abandoned");
    store.save(&abandoned).unwrap();
    // The first attempt ends before it archives anything.
    store.note_abandonment().unwrap();
    store.note_abandonment().unwrap();
    let noted = store.set_aside();
    assert_eq!(
        noted.sources,
        [rebooted.proof.clone(), abandoned.proof.clone()]
    );
    assert_eq!(noted.abandoned, [abandoned.proof.clone()]);
    store
        .forget_set_aside(std::slice::from_ref(&abandoned.proof))
        .unwrap();
    let noted = store.set_aside();
    assert_eq!(noted.sources, [rebooted.proof]);
    assert!(noted.abandoned.is_empty());

    // The reboot came before the second attempt.
    store.note_abandonment().unwrap();
    restart_here(&store, &BootId::new("later")).unwrap();
    let noted = store.set_aside();
    assert_eq!(noted.sources.last(), Some(&abandoned.proof));
    assert!(noted.abandoned.is_empty());
}

/// What another version left: one from before a person's abandonment was told
/// apart, and one with a field this version doesn't know.
#[test]
fn a_note_of_ended_updates_from_another_version_is_read() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path()).unwrap();
    let marker = directory.path().join("daemon-upgrade.set-aside.json");
    let ended = ended_update(directory.path(), "ended").proof;
    let source = r#"{"host_session_id":"ended","boot_id":"BOOT","host_incarnation":"HOST"}"#
        .replace("BOOT", ended.boot_id.as_str())
        .replace("HOST", ended.host_incarnation.as_str());
    for (note, abandoned) in [
        (format!(r#"{{"version":1,"sources":[{source}]}}"#), vec![]),
        (
            format!(
                r#"{{"version":1,"sources":[{source}],"abandoned":[{source}],"later":{{"field":1}}}}"#
            ),
            vec![ended.clone()],
        ),
    ] {
        fs::write(&marker, &note).unwrap();
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o600)).unwrap();
        let read = store.set_aside();
        assert_eq!(read.sources, std::slice::from_ref(&ended), "{note}");
        assert_eq!(read.abandoned, abandoned, "{note}");
        assert!(marker.exists(), "read, not kept aside as unreadable");
    }
}

#[test]
fn an_unreadable_note_of_ended_updates_is_kept_beside_and_never_stops_a_start() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path()).unwrap();
    let marker = directory.path().join("daemon-upgrade.set-aside.json");
    let oversized = vec![b' '; 64 * 1024 + 1];
    let unreadable: [&[u8]; 4] = [b"", b"{", br#"{"version":2,"sources":[]}"#, &oversized];
    for (index, bytes) in unreadable.into_iter().enumerate() {
        fs::write(&marker, bytes).unwrap();
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o600)).unwrap();
        let ended = ended_update(directory.path(), &format!("ended-{index}"));
        store.save(&ended).unwrap();
        assert!(matches!(
            restart_here(&store, &BootId::new("later")),
            Ok(EndedByReboot::SetAside { .. })
        ));
        assert_eq!(store.set_aside().sources, [ended.proof]);
    }
    let mut kept: Vec<_> = fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_string_lossy();
            name.starts_with("daemon-upgrade.set-aside.") && name.ends_with(".unreadable.json")
        })
        .map(|path| fs::read(path).unwrap())
        .collect();
    let mut unreadable: Vec<_> = unreadable.iter().map(|bytes| bytes.to_vec()).collect();
    kept.sort();
    unreadable.sort();
    assert!(kept == unreadable, "each is kept as it was");
    assert_eq!(
        store.abandoned_checkpoints().unwrap().count(),
        unreadable.len(),
        "none of these names is taken for an archive"
    );
}

#[test]
fn a_checkpoint_is_dated_later_than_every_archive() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path()).unwrap();
    let now = crate::chat::now_ms().unwrap();
    let undated = ended_update(directory.path(), "undated");
    store.save(&undated).unwrap();
    store.archive().unwrap();
    assert!(store.next_saved_at_ms() >= now);
    // The clock was set back since, and then an archive claims the last value.
    for (saved, next) in [(now * 2, now * 2 + 1), (u64::MAX, u64::MAX)] {
        let mut dated = ended_update(directory.path(), "dated");
        dated.saved_at_ms = Some(saved);
        store.save(&dated).unwrap();
        store.archive().unwrap();
        assert_eq!(store.next_saved_at_ms(), next);
    }
}

/// Version 0.2.19 finishes, or after a downgrade reads, an update that this
/// version began.
#[test]
fn version_0_2_19_reads_a_dated_checkpoint_and_a_phase_change_keeps_the_date() {
    #[derive(serde::Deserialize)]
    #[allow(dead_code)]
    struct Checkpoint0219 {
        version: u16,
        proof: HostSessionProof,
        phase: Phase,
        terminals: Vec<Terminal>,
        #[serde(default)]
        carried: Vec<Carried>,
        #[serde(default)]
        preserve_carried: bool,
        chats: Vec<handoff::Chat>,
        #[serde(default)]
        terminal_history: std::collections::BTreeMap<crate::model::TerminalId, serde_json::Value>,
    }
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path()).unwrap();
    let mut saved = checkpoint(directory.path());
    saved.saved_at_ms = Some(1_700_000_000_000);
    store.save(&saved).unwrap();
    let old: Checkpoint0219 = serde_json::from_slice(&fs::read(&store.path).unwrap()).unwrap();
    assert_eq!(old.proof, saved.proof);
    assert_eq!(old.terminals.len(), saved.terminals.len());
    assert_eq!(
        store.load().unwrap().unwrap().saved_at_ms,
        saved.saved_at_ms
    );
    let bytes = fs::read(&store.path).unwrap();
    store
        .transition_restore_phase(&crate::digest::sha256_hex(&bytes), Phase::Ready)
        .unwrap();
    let changed = fs::read(&store.path).unwrap();
    assert_ne!(changed, bytes);
    assert_eq!(
        store.load().unwrap().unwrap().saved_at_ms,
        saved.saved_at_ms
    );
}

/// Runs the rest of the test named `name` in a process with data and runtime
/// directories of its own, as after a reboot that cleared the latter. Returns
/// whether this is that process.
fn after_a_reboot(name: &str) -> bool {
    const CHILD: &str = "CAGENTS_TEST_UPDATE_AFTER_REBOOT";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let root = crate::test_fixture::tempdir().unwrap();
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", &format!("upgrade::tests::{name}"), "--nocapture"]);
    for (variable, directory) in [
        ("HOME", "home"),
        ("XDG_RUNTIME_DIR", "runtime"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_DATA_HOME", "data"),
    ] {
        let directory = root.path().join(directory);
        crate::secure_file::prepare_private_directory(&directory).unwrap();
        command.env(variable, directory);
    }
    crate::test_fixture::isolate_update(&mut command, root.path()).unwrap();
    let output = command.env(CHILD, "1").output().unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

/// The checkpoint of an update in `phase` that `boot` saved.
fn save_update(store: &Store, boot: &BootId, phase: Phase) -> (HostSessionProof, Vec<u8>) {
    let mut saved = ended_update(store.path.parent().unwrap(), &TerminalId::new().to_string());
    saved.proof.boot_id = boot.clone();
    saved.phase = phase;
    store.save(&saved).unwrap();
    (saved.proof, fs::read(&store.path).unwrap())
}

#[test]
fn the_command_sets_an_update_aside_before_any_start_after_a_reboot() {
    if !after_a_reboot("the_command_sets_an_update_aside_before_any_start_after_a_reboot") {
        return;
    }
    let store = Store::discover().unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    assert!(!paths.directory.exists());
    let (ended, evidence) = save_update(&store, &BootId::new("earlier"), Phase::Ready);
    let abandoned = abandon_after(|| Ok(())).unwrap();
    assert_eq!(fs::read(abandoned.archive).unwrap(), evidence);
    assert!(!store.path.exists());
    assert_eq!(
        store.set_aside().sources,
        [ended],
        "each start tries again until what it recorded is saved"
    );
}

#[test]
fn the_command_says_when_there_is_no_update_to_set_aside() {
    if !after_a_reboot("the_command_says_when_there_is_no_update_to_set_aside") {
        return;
    }
    let nothing = || {
        assert_eq!(
            abandon_after(|| panic!("there is nothing to look for")).unwrap_err(),
            "There is no interrupted update to set aside, so nothing was changed."
        );
    };
    nothing();
    // Nor once it was set aside, which stays noted for the next start.
    let store = Store::discover().unwrap();
    let (ended, evidence) = save_update(&store, &BootId::new("earlier"), Phase::Restoring);
    let abandoned = abandon_after(|| Ok(())).unwrap();
    nothing();
    assert_eq!(fs::read(abandoned.archive).unwrap(), evidence);
    assert_eq!(store.abandoned_checkpoints().unwrap().count(), 1);
    assert_eq!(store.set_aside().sources, [ended]);
}

/// A chat's agent program, at work in this test's process list until its
/// directory there is removed.
#[cfg(target_os = "linux")]
fn start_agent() -> (u32, std::path::PathBuf) {
    use left_running::tests::{chat_environment, start};
    let processes = std::env::var_os(crate::test_fixture::PROCESS_LIST).unwrap();
    let pid = u32::MAX - 4;
    start(
        Path::new(&processes),
        pid,
        "/opt/claude",
        "claude\0",
        &chat_environment(),
    );
    (pid, Path::new(&processes).join(pid.to_string()))
}

#[cfg(target_os = "linux")]
#[test]
fn the_command_leaves_an_update_whose_agent_still_runs() {
    use std::os::unix::fs::PermissionsExt;
    if !after_a_reboot("the_command_leaves_an_update_whose_agent_still_runs") {
        return;
    }
    let store = Store::discover().unwrap();
    let here = crate::daemon::read_boot_id().unwrap();
    let (_, evidence) = save_update(&store, &here, Phase::Prepared);
    let (pid, agent) = start_agent();

    let refused = abandon(RunningAgents::Refuse).unwrap_err();
    assert!(
        refused.contains(&format!("claude (PID {pid})")) && refused.contains(IGNORE_RUNNING_AGENTS),
        "{refused}"
    );
    assert_eq!(fs::read(&store.path).unwrap(), evidence);
    assert_eq!(store.abandoned_checkpoints().unwrap().count(), 0);
    assert!(store.set_aside().sources.is_empty());

    // The person said to go on: the agent isn't looked for.
    let abandoned = abandon(RunningAgents::Ignore).unwrap();
    assert_eq!(fs::read(abandoned.archive).unwrap(), evidence);
    assert!(!store.path.exists());

    // Once it has ended, --yes is enough, also for a checkpoint nobody can read.
    fs::remove_dir_all(agent).unwrap();
    let (_, evidence) = save_update(&store, &here, Phase::Prepared);
    let abandoned = abandon(RunningAgents::Refuse).unwrap();
    assert_eq!(fs::read(abandoned.archive).unwrap(), evidence);
    fs::write(&store.path, b"not a checkpoint").unwrap();
    fs::set_permissions(&store.path, fs::Permissions::from_mode(0o600)).unwrap();
    let abandoned = abandon(RunningAgents::Refuse).unwrap();
    assert!(abandoned.checkpoint_only.is_none());
    assert!(!store.path.exists());
}

#[cfg(all(target_os = "linux", any(feature = "host", feature = "ui")))]
#[test]
fn a_press_leaves_an_update_whose_agent_still_runs() {
    if !after_a_reboot("a_press_leaves_an_update_whose_agent_still_runs") {
        return;
    }
    let store = Store::discover().unwrap();
    let here = crate::daemon::read_boot_id().unwrap();
    let another = BootId::new("earlier");
    for (boot, observe) in [
        (&here, RefusedUpdate::interrupted as fn() -> _),
        (&another, RefusedUpdate::from_another_boot),
    ] {
        let (_, evidence) = save_update(&store, boot, Phase::Prepared);
        let refused: RefusedUpdate = observe().unwrap().unwrap();
        let (pid, agent) = start_agent();
        let error = refused.abandon().unwrap_err();
        assert!(
            error.contains(&format!("claude (PID {pid})"))
                && error.contains("press Open cagents again"),
            "{error}"
        );
        assert_eq!(fs::read(&store.path).unwrap(), evidence);

        fs::remove_dir_all(agent).unwrap();
        refused.abandon().unwrap();
        assert!(!store.path.exists());
    }
}

/// The updater of another runtime directory holds neither the data nor this
/// one's launch fence between two of its daemons, but its installation's lease.
#[test]
fn an_update_is_left_alone_while_its_installation_is_updating() {
    use std::os::unix::fs::OpenOptionsExt;
    if !after_a_reboot("an_update_is_left_alone_while_its_installation_is_updating") {
        return;
    }
    let store = Store::discover().unwrap();
    let (_, evidence) = save_update(&store, &BootId::new("earlier"), Phase::Prepared);
    let prefix = store.path.with_file_name("installation");
    crate::secure_file::prepare_private_directory(&prefix).unwrap();
    fs::write(
        prefix.join(".cagents-install-root"),
        "cagents install root\n",
    )
    .unwrap();
    let bin = prefix.join("versions/1.2.3/bin");
    fs::create_dir_all(&bin).unwrap();
    for program in ["cagents", "cagentsd", "cagents-ui"] {
        fs::write(bin.join(program), "fixture").unwrap();
    }
    let executable = bin.join("cagents");
    let updates = prefix.join(".update");
    crate::secure_file::prepare_private_directory(&updates).unwrap();
    let lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(updates.join("lock"))
        .unwrap();
    let worker = crate::instance::owned_file_lock(lock, libc::LOCK_EX | libc::LOCK_NB).unwrap();

    let refusal = abandon_from(Some(&executable), || panic!("an update is running")).unwrap_err();
    assert!(refusal.contains("cagents is updating"), "{refusal}");
    assert_eq!(fs::read(&store.path).unwrap(), evidence);
    assert!(store.set_aside().sources.is_empty());

    // The file stays behind when the worker is gone.
    drop(worker);
    abandon_from(Some(&executable), || Ok(())).unwrap();
    assert!(!store.path.exists());
}

/// A complete installation that serves `served`, and its command.
fn installation(root: &Path, served: &str) -> std::path::PathBuf {
    crate::secure_file::prepare_private_directory(root).unwrap();
    fs::write(root.join(".cagents-install-root"), "cagents install root\n").unwrap();
    let bin = root.join("versions").join(served).join("bin");
    fs::create_dir_all(&bin).unwrap();
    for program in ["cagents", "cagentsd", "cagents-ui"] {
        fs::write(bin.join(program), "fixture").unwrap();
    }
    std::os::unix::fs::symlink(root.join("versions").join(served), root.join("current")).unwrap();
    bin.join("cagents")
}

/// Each refusal of an installer over an interrupted update names the way past
/// it, and only for the checkpoint it is about and while nothing uses it.
#[test]
fn a_refusal_names_the_steps_past_an_update_that_nothing_uses() {
    use crate::update::{Locks, explain_interrupted_update};
    use std::os::unix::fs::OpenOptionsExt;
    if !after_a_reboot("a_refusal_names_the_steps_past_an_update_that_nothing_uses") {
        return;
    }
    let store = Store::discover().unwrap();
    let prefix = store.path.with_file_name("installation");
    let program = installation(&prefix, "0.2.20");
    let explain = |phase, locks| explain_interrupted_update("the cause", phase, &program, locks);
    assert_eq!(explain(Phase::Ready, Locks::Unknown), "the cause");

    let (_, evidence) = save_update(&store, &BootId::new("earlier"), Phase::Restoring);
    // It is about another checkpoint than the one there.
    assert_eq!(explain(Phase::Prepared, Locks::Unknown), "the cause");
    let steps = explain(Phase::Restoring, Locks::Unknown);
    assert!(steps.contains("Your chats are kept"), "{steps}");
    assert!(
        steps.contains(SET_ASIDE_INTERRUPTED_UPDATE) && !steps.contains("abandon-upgrade"),
        "{steps}"
    );
    assert!(steps.ends_with("(the cause)"), "{steps}");
    assert!(!steps.contains("daemon start"), "{steps}");

    let at_work = |locks| {
        let refusal = explain(Phase::Restoring, locks);
        assert!(refusal.contains("Wait until it has finished"), "{refusal}");
        assert!(!refusal.contains(SET_ASIDE_INTERRUPTED_UPDATE), "{refusal}");
    };
    // A background service holds this, whoever holds the updater's locks.
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let lease = crate::daemon::HostLease::acquire_for_maintenance(&paths).unwrap();
    at_work(Locks::Unknown);
    at_work(Locks::Held);
    drop(lease);

    let fence = crate::instance::UiUpdateGuard::acquire().unwrap();
    at_work(Locks::Unknown);
    let own = explain(Phase::Restoring, Locks::Held);
    assert!(own.contains(SET_ASIDE_INTERRUPTED_UPDATE), "{own}");
    drop(fence);

    let updates = prefix.join(".update");
    crate::secure_file::prepare_private_directory(&updates).unwrap();
    let lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(updates.join("lock"))
        .unwrap();
    let job = crate::instance::owned_file_lock(lock, libc::LOCK_EX | libc::LOCK_NB).unwrap();
    at_work(Locks::Unknown);
    drop(job);
    assert!(explain(Phase::Restoring, Locks::Unknown).contains(SET_ASIDE_INTERRUPTED_UPDATE));
    assert_eq!(fs::read(&store.path).unwrap(), evidence);
}

/// Only a command that can set it aside is named, and only while nobody else
/// could be using it.
#[cfg(not(target_os = "macos"))]
#[test]
fn an_unreadable_update_names_the_selected_command_that_can_set_it_aside() {
    use crate::update::{Locks, explain_interrupted_update};
    use std::os::unix::fs::PermissionsExt;
    if !after_a_reboot("an_unreadable_update_names_the_selected_command_that_can_set_it_aside") {
        return;
    }
    let store = Store::discover().unwrap();
    let older = installation(&store.path.with_file_name("older"), "0.2.19");
    let prefix = store.path.with_file_name("installation");
    let program = installation(&prefix, "0.2.20");
    fs::write(&store.path, b"not a checkpoint").unwrap();
    let mode = |mode| {
        fs::set_permissions(&store.path, fs::Permissions::from_mode(mode)).unwrap();
    };
    mode(0o600);
    let explain = |program: &Path| {
        explain_interrupted_update("the cause", Phase::Restoring, program, Locks::Unknown)
    };
    let command = prefix.join("current/bin/cagents");
    let text = explain(&program);
    assert!(
        text.contains(&format!(
            "{} daemon abandon-upgrade --yes` in a terminal",
            crate::process::shell_quote(&command.to_string_lossy())
        )),
        "{text}"
    );
    assert!(text.ends_with("and try again. (the cause)"), "{text}");

    // Its command needs the runtime files that a restart removed.
    assert_eq!(explain(&older), "the cause");
    // The command refuses a file that others could have written.
    mode(0o644);
    assert_eq!(explain(&program), "the cause");
    mode(0o600);
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let lease = crate::daemon::HostLease::acquire_for_maintenance(&paths).unwrap();
    assert_eq!(explain(&program), "the cause");
    drop(lease);

    abandon_from(Some(&command), || Ok(())).unwrap();
    assert!(!store.path.exists());
}

#[test]
fn a_reservation_that_is_not_released_names_a_way_on_that_is_always_true() {
    use crate::update::UpdateError;
    assert_eq!(
        reservation_refusal(UpdateError::Busy),
        "Another update of Cagents hasn't finished, so nothing was changed. Wait until it has finished. If it doesn't finish, restart this computer, then try again."
    );
    assert_eq!(
        reservation_refusal(UpdateError::UnsupportedInstallation),
        UpdateError::UnsupportedInstallation.to_string()
    );
}

/// A checkpoint that was there before an installation began, while nothing
/// ran, is stuck. One that came later can be a newer update's.
#[test]
fn an_installer_names_the_steps_only_past_an_update_older_than_itself() {
    use crate::update::recovery::Census;
    if !after_a_reboot("an_installer_names_the_steps_only_past_an_update_older_than_itself") {
        return;
    }
    let store = Store::discover().unwrap();
    let program = installation(&store.path.with_file_name("installation"), "0.2.20");
    let (mut other, evidence) = save_update(&store, &BootId::new("earlier"), Phase::Ready);
    other.host_session_id = HostSessionId::new("other");
    let census = |source: Option<&HostSessionProof>, before: Option<&str>| -> Census {
        serde_json::from_value(serde_json::json!({
            "version": 1,
            "transaction": uuid::Uuid::new_v4(),
            "source": source,
            "terminals": [],
            "chats": [],
            "checkpoint_before": before,
        }))
        .unwrap()
    };
    let refusal = |census: &Census, installer| {
        let refusal = census.inspect_restart(installer).unwrap_err().to_string();
        assert!(refusal.contains("Your chats are kept"), "{refusal}");
        assert!(
            refusal.contains("a different source owns the checkpoint"),
            "a window recognizes it: {refusal}"
        );
        refusal
    };
    let digest = crate::digest::sha256_hex(&evidence);
    let stuck = census(None, Some(&digest));
    assert!(refusal(&stuck, Some(&program)).contains(SET_ASIDE_INTERRUPTED_UPDATE));
    // An update worker is still at work.
    assert!(!refusal(&stuck, None).contains(SET_ASIDE_INTERRUPTED_UPDATE));
    for newer in [census(None, None), census(Some(&other), Some(&digest))] {
        assert!(!refusal(&newer, Some(&program)).contains(SET_ASIDE_INTERRUPTED_UPDATE));
    }

    // Its own checkpoint, left while its background service reopened chats.
    let (own, _) = save_update(&store, &BootId::new("earlier"), Phase::Restoring);
    let own = census(Some(&own), None);
    let refusal = own.inspect_restart(Some(&program)).unwrap_err().to_string();
    assert!(refusal.contains(SET_ASIDE_INTERRUPTED_UPDATE), "{refusal}");
    let refusal = own.inspect_restart(None).unwrap_err().to_string();
    assert!(!refusal.contains(SET_ASIDE_INTERRUPTED_UPDATE), "{refusal}");
}

/// An installer's own program isn't in the installation it replaces, and right
/// after a restart nothing has created the runtime files yet.
#[test]
fn an_installer_sets_an_update_aside_only_after_a_yes() {
    use crate::update::settle_for_installer_with as settle;
    if !after_a_reboot("an_installer_sets_an_update_aside_only_after_a_yes") {
        return;
    }
    let store = Store::discover().unwrap();
    let prefix = store.path.with_file_name("installation");
    installation(&prefix, "0.2.19");
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").unwrap();
    let unasked = |_: &str| -> std::io::Result<Option<String>> { panic!("there is no question") };
    assert_eq!(settle(&prefix, false, false, unasked), Ok(false));

    let here = crate::daemon::read_boot_id().unwrap();
    let earlier = BootId::new("earlier");
    // The new version goes on with these itself.
    for boot in [&here, &earlier] {
        let (_, evidence) = save_update(&store, boot, Phase::Ready);
        assert_eq!(settle(&prefix, false, false, unasked), Ok(false));
        assert_eq!(fs::read(&store.path).unwrap(), evidence);
    }

    let mut archives = 0;
    for (boot, phase) in [
        (&here, Phase::Prepared),
        (&here, Phase::Restoring),
        (&earlier, Phase::Prepared),
        (&earlier, Phase::Restoring),
    ] {
        let (_, evidence) = save_update(&store, boot, phase);
        for (answer, said) in [
            (Some("\n"), "Nothing was changed"),
            (Some(""), "Nothing was changed"),
            (Some("no\n"), "Nothing was changed"),
            (Some("yes please\n"), "Nothing was changed"),
            (None, "add --set-aside-interrupted-update"),
        ] {
            let refusal = settle(&prefix, false, false, |question| {
                assert!(question.contains("Your chats are kept"), "{question}");
                Ok(answer.map(str::to_owned))
            })
            .unwrap_err();
            assert!(refusal.contains(said), "{refusal}");
            assert_eq!(fs::read(&store.path).unwrap(), evidence);
        }
        if archives == 0 {
            assert_eq!(
                fs::read_dir(&runtime).unwrap().count(),
                0,
                "looking and asking create nothing"
            );
        }

        assert_eq!(
            settle(&prefix, false, false, |_| Ok(Some("Yes\n".into()))),
            Ok(true)
        );
        assert!(!store.path.exists());
        archives += 1;
        // Each is kept beside the ones from before.
        assert_eq!(store.abandoned_checkpoints().unwrap().count(), archives);
    }

    // The option that a refusal names answers the question.
    save_update(&store, &here, Phase::Restoring);
    assert_eq!(settle(&prefix, true, false, unasked), Ok(true));
}

/// A Ready checkpoint of `boot` that promised terminals.
fn save_ready_with_terminals(store: &Store, boot: &BootId) -> Vec<u8> {
    let (_, evidence) = save_update(store, boot, Phase::Ready);
    let mut saved: serde_json::Value = serde_json::from_slice(&evidence).unwrap();
    saved["preserve_carried"] = true.into();
    saved["carried"] = serde_json::json!([{}]);
    fs::write(&store.path, serde_json::to_vec(&saved).unwrap()).unwrap();
    fs::read(&store.path).unwrap()
}

/// The new version may have failed to finish one. Its refusal then leads to
/// the option, as running the installer the same way would end the same way.
#[test]
fn a_ready_update_is_set_aside_unasked_only_with_the_option() {
    use crate::update::{Locks, explain_interrupted_update, settle_for_installer_with as settle};
    if !after_a_reboot("a_ready_update_is_set_aside_unasked_only_with_the_option") {
        return;
    }
    let store = Store::discover().unwrap();
    let prefix = store.path.with_file_name("installation");
    let program = installation(&prefix, "0.2.20");
    let here = crate::daemon::read_boot_id().unwrap();
    let earlier = BootId::new("earlier");
    for (boot, terminals, asks) in [
        (&here, false, false),
        (&earlier, false, false),
        (&here, true, false),
        (&earlier, true, true),
    ] {
        let evidence = if terminals {
            save_ready_with_terminals(&store, boot)
        } else {
            save_update(&store, boot, Phase::Ready).1
        };
        let steps = explain_interrupted_update("the cause", Phase::Ready, &program, Locks::Unknown);
        assert_eq!(steps.contains("answer y"), asks, "{steps}");
        assert_eq!(
            steps.contains("sh -s -- --set-aside-interrupted-update"),
            !asks,
            "{steps}"
        );

        let mut questions = 0;
        let settled = settle(&prefix, false, false, |_| {
            questions += 1;
            Ok(Some("no\n".into()))
        });
        assert_eq!((settled.is_err(), questions), (asks, usize::from(asks)));
        assert_eq!(fs::read(&store.path).unwrap(), evidence);

        let settled = settle(&prefix, true, false, |_| unreachable!());
        assert_eq!(settled, Ok(true));
        assert!(!store.path.exists());
    }
    assert_eq!(store.abandoned_checkpoints().unwrap().count(), 4);
}

#[cfg(target_os = "linux")]
#[test]
fn the_option_leaves_a_ready_update_whose_agent_still_runs() {
    use crate::update::settle_for_installer_with as settle;
    if !after_a_reboot("the_option_leaves_a_ready_update_whose_agent_still_runs") {
        return;
    }
    let store = Store::discover().unwrap();
    let prefix = store.path.with_file_name("installation");
    let (pid, agent) = start_agent();
    let here = crate::daemon::read_boot_id().unwrap();
    for (boot, way_on) in [
        (
            &here,
            "Restart this computer, then run the installer again.",
        ),
        (
            &BootId::new("earlier"),
            " to end it, then run the installer again.",
        ),
    ] {
        let (_, evidence) = save_update(&store, boot, Phase::Ready);
        for ignoring_agents in [false, true] {
            let refusal = settle(&prefix, true, ignoring_agents, |_| unreachable!()).unwrap_err();
            assert!(
                refusal.contains(&format!("claude (PID {pid})")),
                "{refusal}"
            );
            assert!(
                refusal.ends_with(&format!(
                    "{way_on} Add --set-aside-interrupted-update again when you do, as the installer may not ask."
                )),
                "{refusal}"
            );
            assert_eq!(fs::read(&store.path).unwrap(), evidence);
        }
    }
    fs::remove_dir_all(agent).unwrap();
    assert_eq!(settle(&prefix, true, false, |_| unreachable!()), Ok(true));
}

/// Terminals that an update promised to keep are gone after a restart, and a
/// daemon refuses to start without them.
#[test]
fn an_installer_asks_about_a_ready_update_whose_terminals_a_restart_ended() {
    use crate::update::settle_for_installer_with as settle;
    if !after_a_reboot("an_installer_asks_about_a_ready_update_whose_terminals_a_restart_ended") {
        return;
    }
    let store = Store::discover().unwrap();
    let prefix = store.path.with_file_name("installation");
    let here = crate::daemon::read_boot_id().unwrap();
    for (boot, asked) in [(&BootId::new("earlier"), true), (&here, false)] {
        save_ready_with_terminals(&store, boot);
        let mut questions = 0;
        let settled = settle(&prefix, false, false, |_| {
            questions += 1;
            Ok(Some("y\n".into()))
        });
        assert_eq!((settled, questions), (Ok(asked), usize::from(asked)));
    }
}

#[test]
fn an_installer_leaves_an_update_that_something_can_still_use() {
    use crate::update::settle_for_installer_with as settle;
    use std::os::unix::fs::OpenOptionsExt;
    if !after_a_reboot("an_installer_leaves_an_update_that_something_can_still_use") {
        return;
    }
    let store = Store::discover().unwrap();
    let prefix = store.path.with_file_name("installation");
    installation(&prefix, "0.2.19");
    let (_, evidence) = save_update(&store, &BootId::new("earlier"), Phase::Restoring);
    // Saying yes beforehand answers for none of these.
    let refused = |said: &str| {
        let refusal = settle(&prefix, true, false, |_| unreachable!()).unwrap_err();
        assert!(refusal.contains(said), "{refusal}");
        assert_eq!(fs::read(&store.path).unwrap(), evidence);
    };

    let fence = crate::instance::UiUpdateGuard::acquire().unwrap();
    refused("Wait until it has finished");
    drop(fence);

    let updates = prefix.join(".update");
    crate::secure_file::prepare_private_directory(&updates).unwrap();
    let lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(updates.join("lock"))
        .unwrap();
    let job = crate::instance::owned_file_lock(lock, libc::LOCK_EX | libc::LOCK_NB).unwrap();
    refused("Wait until it has finished");
    drop(job);

    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let lease = crate::daemon::HostLease::acquire_for_maintenance(&paths).unwrap();
    refused("Wait until it has finished");
    drop(lease);

    // A lock that can't be read rules nothing out.
    fs::remove_file(&paths.lock).unwrap();
    fs::create_dir(&paths.lock).unwrap();
    // It is still so after the restart that this update is from before.
    refused("Once that is resolved, run the installer again");
    fs::remove_dir(&paths.lock).unwrap();

    // A daemon starts, or the update moves on, while the person reads.
    let refusal = settle(&prefix, false, false, |_| {
        std::mem::forget(crate::daemon::HostLease::acquire_for_maintenance(&paths).unwrap());
        Ok(Some("yes\n".into()))
    });
    assert!(refusal.is_err(), "{refusal:?}");
    assert_eq!(fs::read(&store.path).unwrap(), evidence);
}

/// An update that a restart ended, and the recovery-only service of the version
/// it stopped at, as this test's child processes.
#[cfg(target_os = "linux")]
struct OldUpdate {
    store: Store,
    prefix: std::path::PathBuf,
    evidence: Vec<u8>,
    chat: TerminalId,
    service: std::process::Child,
}

#[cfg(target_os = "linux")]
impl OldUpdate {
    /// `name` tells it from others of the same test. The service ignores
    /// SIGTERM if it is `deaf`.
    fn start(name: &str, phase: Phase, deaf: bool) -> Self {
        use crate::{
            daemon::{HostLease, RuntimePaths},
            update::recovery::{RecoveryOnly, fake},
        };
        use std::os::{fd::AsRawFd, unix::process::CommandExt};

        let store = Store::discover().unwrap();
        let prefix = store.path.with_file_name(name);
        let cagentsd = installation(&prefix, "0.2.19").with_file_name("cagentsd");
        fs::copy("/bin/sleep", &cagentsd).unwrap();

        save_update(&store, &BootId::new("earlier"), phase);
        let chat = TerminalId::new();
        let mut saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&store.path).unwrap()).unwrap();
        saved["chats"] = serde_json::json!([{ "source": { "id": chat } }]);
        let evidence = serde_json::to_vec(&saved).unwrap();
        fs::write(&store.path, &evidence).unwrap();

        // The lock file as a daemon creates it, held by the service alone once
        // this copy of its descriptor is closed.
        let paths = RuntimePaths::discover().unwrap();
        drop(HostLease::acquire_for_maintenance(&paths).unwrap());
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&paths.lock)
            .unwrap();
        let fd = lock.as_raw_fd();
        // SAFETY: flock receives a live descriptor and no pointers.
        assert_eq!(unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) }, 0);
        let mut command = std::process::Command::new(&cagentsd);
        command.arg0("sleep").arg("600");
        // SAFETY: both calls are async-signal-safe.
        unsafe {
            command.pre_exec(move || {
                if deaf {
                    libc::signal(libc::SIGTERM, libc::SIG_IGN);
                }
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let service = command.spawn().unwrap();
        let old = Self {
            store,
            prefix,
            evidence,
            chat,
            service,
        };
        old.hold_lock(old.service.id(), "recovering");
        old.lists(1, old.service.id(), "/versions/bin/cagentsd", "cagentsd\0");
        fake::answer(
            crate::terminal_ipc::StartupState::Retained {
                detail: "a terminal couldn't be authenticated".into(),
            },
            RecoveryOnly {
                codex: vec![chat],
                open_terminals: 0,
            },
        );
        old
    }

    /// Names `pid` in the lock as the daemon `session`.
    fn hold_lock(&self, pid: u32, session: &str) {
        let owner = serde_json::json!({
            "pid": pid,
            "proof": HostSessionProof {
                host_session_id: HostSessionId::new(session),
                boot_id: crate::daemon::read_boot_id().unwrap(),
                host_incarnation: HostIncarnation::new("incarnation"),
            },
        });
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        fs::write(paths.lock, serde_json::to_vec(&owner).unwrap()).unwrap();
    }

    /// Adds a child of `parent` to the process list. It runs no chat by its
    /// environment, as the list keeps it after it ended.
    fn lists(&self, parent: u32, pid: u32, executable: &str, command: &str) {
        let processes = std::env::var_os(crate::test_fixture::PROCESS_LIST).unwrap();
        left_running::tests::start_under(
            parent,
            Path::new(&processes),
            pid,
            executable,
            command,
            "PATH=/bin\0",
        );
    }

    /// A Codex server for `chat` that `parent` started: its holder, its
    /// program, and the holder's record.
    fn serve(
        &self,
        parent: u32,
        chat: TerminalId,
    ) -> ([std::process::Child; 2], std::path::PathBuf) {
        use crate::daemon::holder_registry::{self, Kind, Process, Record};
        let children = [(); 2].map(|()| {
            std::process::Command::new("/bin/sleep")
                .arg("600")
                .spawn()
                .unwrap()
        });
        let [holder, codex] = children.each_ref().map(std::process::Child::id);
        self.lists(parent, holder, "/versions/bin/cagentsd", "cagents-native\0");
        self.lists(holder, codex, "/opt/codex", "codex\0app-server\0");
        let directory = holder_registry::directory(Kind::Native).unwrap();
        crate::secure_file::prepare_private_directory(&directory).unwrap();
        Record {
            version: 4,
            build: None,
            kind: Kind::Native,
            application: crate::instance::APPLICATION_ID.into(),
            boot: crate::daemon::read_boot_id().unwrap(),
            terminal: chat,
            holder: Process::read(holder as i32).unwrap(),
            root: Process::read(codex as i32).unwrap(),
        }
        .create(&directory)
        .unwrap();
        (children, directory.join(format!("{chat}.json")))
    }

    /// Takes the server away again, so that the next case has none.
    fn retire(&self, (children, record): ([std::process::Child; 2], std::path::PathBuf)) {
        let processes = std::env::var_os(crate::test_fixture::PROCESS_LIST).unwrap();
        for mut child in children {
            assert_eq!(child.try_wait().unwrap(), None, "it was signalled");
            fs::remove_dir_all(Path::new(&processes).join(child.id().to_string())).unwrap();
            child.kill().unwrap();
            child.wait().unwrap();
        }
        fs::remove_file(record).unwrap();
    }

    fn settle(
        &self,
        sure: bool,
        ask: impl FnOnce(&str) -> std::io::Result<Option<String>>,
    ) -> Result<bool, String> {
        // The option answers for no service, so it asks all the same.
        crate::update::settle_for_installer_with(&self.prefix, true, sure, ask)
    }

    /// Refuses with `said` without a question, and signals and changes nothing.
    fn refuses(&mut self, said: &str) {
        for sure in [false, true] {
            let refusal = self
                .settle(sure, |_| panic!("there is no question"))
                .unwrap_err();
            assert!(refusal.contains(said), "{refusal}");
            self.is_untouched();
        }
    }

    /// The same when `change` happens while the person reads the question.
    fn refuses_after(&mut self, change: impl Fn(&Self), said: &str, restore: impl Fn(&Self)) {
        for sure in [false, true] {
            let old = &*self;
            let refusal = old
                .settle(sure, |_| {
                    change(old);
                    Ok(Some("y\n".into()))
                })
                .unwrap_err();
            assert!(refusal.contains(said), "{refusal}");
            assert!(!refusal.contains("was ended"), "{refusal}");
            restore(old);
            self.is_untouched();
        }
    }

    fn is_untouched(&mut self) {
        assert_eq!(self.service.try_wait().unwrap(), None, "it was signalled");
        assert_eq!(fs::read(&self.store.path).unwrap(), self.evidence);
    }
}

#[cfg(target_os = "linux")]
impl Drop for OldUpdate {
    fn drop(&mut self) {
        let _ = self.service.kill();
        let _ = self.service.wait();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn an_installer_ends_an_old_service_only_after_a_yes() {
    use std::os::unix::process::ExitStatusExt;
    if !after_a_reboot("an_installer_ends_an_old_service_only_after_a_yes") {
        return;
    }
    // A new version can't finish even a ready update while it is held.
    for (name, phase) in [("one", Phase::Restoring), ("two", Phase::Ready)] {
        let mut old = OldUpdate::start(name, phase, true);
        for (answer, said) in [
            (Some("\n"), "Nothing was changed"),
            (Some("no\n"), "Nothing was changed"),
            (None, "in a terminal, and answer y"),
        ] {
            for agreed in [false, true] {
                let refusal = crate::update::settle_for_installer_with(
                    &old.prefix,
                    agreed,
                    false,
                    |question| {
                        assert!(question.contains("End that service"), "{question}");
                        assert!(
                            !question.contains("Codex may still be working"),
                            "{question}"
                        );
                        Ok(answer.map(str::to_owned))
                    },
                )
                .unwrap_err();
                assert!(refusal.contains(said), "{refusal}");
                assert!(!refusal.contains("--set-aside"), "{refusal}");
                old.is_untouched();
            }
        }
        assert_eq!(old.settle(false, |_| Ok(Some("y\n".into()))), Ok(true));
        assert_eq!(
            old.service.wait().unwrap().signal(),
            Some(libc::SIGKILL),
            "it ignores SIGTERM"
        );
        assert!(!old.store.path.exists());
    }
    assert_eq!(
        Store::discover()
            .unwrap()
            .abandoned_checkpoints()
            .unwrap()
            .count(),
        2
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_refusal_after_the_old_service_ended_says_so() {
    if !after_a_reboot("a_refusal_after_the_old_service_ended_says_so") {
        return;
    }
    let mut old = OldUpdate::start("installation", Phase::Restoring, false);
    let mut newer = Vec::new();
    let refusal = old
        .settle(false, |_| {
            newer = save_update(&old.store, &BootId::new("earlier"), Phase::Restoring).1;
            Ok(Some("y\n".into()))
        })
        .unwrap_err();
    assert!(refusal.contains("was ended"), "{refusal}");
    assert!(!refusal.contains("nothing was changed"), "{refusal}");
    assert!(old.service.wait().unwrap().code().is_none());
    assert_eq!(fs::read(&old.store.path).unwrap(), newer);
}

#[cfg(target_os = "linux")]
#[test]
fn an_installer_ends_no_service_that_it_may_not() {
    use crate::{
        terminal_ipc::StartupState,
        update::recovery::{RecoveryOnly, fake},
    };
    if !after_a_reboot("an_installer_ends_no_service_that_it_may_not") {
        return;
    }
    // It would end at the first signal.
    let mut old = OldUpdate::start("installation", Phase::Restoring, false);
    let retained = |open_terminals| {
        fake::answer(
            StartupState::Retained {
                detail: String::new(),
            },
            RecoveryOnly {
                codex: Vec::new(),
                open_terminals,
            },
        );
    };

    // The same version in another prefix is another installation.
    let own = old.prefix.clone();
    old.prefix = own.with_file_name("other");
    installation(&old.prefix, "0.2.19");
    old.refuses("isn't the one of the installation to replace");
    old.prefix = own;

    retained(1);
    old.refuses("A terminal is still open");
    retained(0);

    let (pid, agent) = start_agent();
    old.refuses(&format!("PID {pid}"));
    fs::remove_dir_all(&agent).unwrap();

    let holders =
        crate::daemon::holder_registry::directory(crate::daemon::holder_registry::Kind::Native)
            .unwrap();
    crate::secure_file::prepare_private_directory(&holders).unwrap();
    let unreadable = holders.join("unreadable.json");
    fs::write(&unreadable, "{").unwrap();
    old.refuses("couldn't check");
    fs::remove_file(&unreadable).unwrap();

    // An update begins while the person reads.
    let update = std::cell::RefCell::new(None);
    old.refuses_after(
        |_| {
            *update.borrow_mut() = Some(crate::instance::UiUpdateGuard::acquire().unwrap());
        },
        "while cagents is starting or updating",
        |_| {
            *update.borrow_mut() = None;
        },
    );
    let updates = old.prefix.join(".update");
    crate::secure_file::prepare_private_directory(&updates).unwrap();
    let job = std::cell::RefCell::new(None);
    old.refuses_after(
        |_| {
            use std::os::unix::fs::OpenOptionsExt;
            let lock = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(updates.join("lock"))
                .unwrap();
            let held = crate::instance::owned_file_lock(lock, libc::LOCK_EX | libc::LOCK_NB);
            *job.borrow_mut() = Some(held.unwrap());
        },
        "while cagents is updating",
        |_| {
            *job.borrow_mut() = None;
        },
    );

    let service = old.service.id();
    let restore = |old: &OldUpdate| old.hold_lock(service, "recovering");
    old.refuses_after(
        |old| old.hold_lock(std::process::id(), "recovering"),
        "daemon ownership changed",
        restore,
    );
    old.refuses_after(
        |old| old.hold_lock(service, "another"),
        "wasn't ended",
        restore,
    );
    old.refuses_after(
        |_| {
            fake::answer(
                StartupState::Ready,
                RecoveryOnly {
                    codex: Vec::new(),
                    open_terminals: 0,
                },
            );
        },
        "any more",
        |_| retained(0),
    );
    old.refuses_after(
        |_| {
            start_agent();
        },
        &format!("PID {pid}"),
        |_| fs::remove_dir_all(&agent).unwrap(),
    );
}

#[cfg(target_os = "linux")]
#[test]
fn an_old_service_ends_with_the_codex_servers_it_started() {
    use std::os::unix::process::ExitStatusExt;
    if !after_a_reboot("an_old_service_ends_with_the_codex_servers_it_started") {
        return;
    }
    // Which of the holder and its program end by themselves, as they do once
    // the service has.
    for (name, by_themselves) in [("both", 2), ("holder", 1), ("neither", 0)] {
        let old = OldUpdate::start(name, Phase::Restoring, true);
        let (mut server, record) = old.serve(old.service.id(), old.chat);
        let service = crate::daemon::PinnedProcess::open(old.service.id()).unwrap();
        let ending: Vec<_> = server[..by_themselves]
            .iter()
            .map(|child| crate::daemon::PinnedProcess::open(child.id()).unwrap())
            .collect();
        let service_ends = std::thread::spawn(move || {
            assert!(
                service
                    .wait_for_exit(std::time::Duration::from_secs(60))
                    .unwrap()
            );
            for process in ending {
                process.signal(libc::SIGINT).unwrap();
            }
        });
        let settled = old.settle(false, |question| {
            assert!(
                question.contains("Codex may still be working in 1 chat:"),
                "{question}"
            );
            Ok(Some("y\n".into()))
        });
        assert_eq!(settled, Ok(true), "{name}");
        service_ends.join().unwrap();
        for (index, process) in server.iter_mut().enumerate() {
            let expected = if index < by_themselves {
                libc::SIGINT
            } else {
                libc::SIGTERM
            };
            assert_eq!(
                process.wait().unwrap().signal(),
                Some(expected),
                "{name} {index}"
            );
        }
        fs::remove_file(record).unwrap();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn an_old_service_stays_while_another_codex_runs() {
    if !after_a_reboot("an_old_service_stays_while_another_codex_runs") {
        return;
    }
    let mut old = OldUpdate::start("installation", Phase::Restoring, false);
    let service = old.service.id();

    // A service before this one started it.
    let foreign = old.serve(1, old.chat);
    old.refuses(&format!("PID {}", foreign.0[0].id()));
    old.retire(foreign);

    // The person opened this chat since.
    let since = old.serve(service, TerminalId::new());
    old.refuses(&format!("PID {}", since.0[0].id()));
    old.retire(since);

    // Beside its own, one runs that it didn't start.
    let own = old.serve(service, old.chat);
    let (pid, agent) = start_agent();
    old.refuses(&format!("PID {pid}"));
    fs::remove_dir_all(agent).unwrap();
    old.retire(own);
}

#[test]
fn an_installer_leaves_an_update_that_changed_while_the_person_read() {
    use crate::update::settle_for_installer_with as settle;
    if !after_a_reboot("an_installer_leaves_an_update_that_changed_while_the_person_read") {
        return;
    }
    let store = Store::discover().unwrap();
    let prefix = store.path.with_file_name("installation");
    let earlier = BootId::new("earlier");
    save_update(&store, &earlier, Phase::Restoring);
    let mut newer = Vec::new();
    let refusal = settle(&prefix, false, false, |_| {
        newer = save_update(&store, &earlier, Phase::Restoring).1;
        Ok(Some("yes\n".into()))
    })
    .unwrap_err();
    assert!(refusal.contains("nothing was set aside"), "{refusal}");
    assert_eq!(fs::read(&store.path).unwrap(), newer);
}

#[cfg(target_os = "linux")]
#[test]
fn an_installer_asks_for_a_restart_while_an_agent_runs() {
    use crate::update::settle_for_installer_with as settle;
    if !after_a_reboot("an_installer_asks_for_a_restart_while_an_agent_runs") {
        return;
    }
    let store = Store::discover().unwrap();
    let prefix = store.path.with_file_name("installation");
    let (_, evidence) = save_update(
        &store,
        &crate::daemon::read_boot_id().unwrap(),
        Phase::Restoring,
    );
    let refused = |settled: Result<bool, String>| {
        let refusal = settled.unwrap_err();
        assert!(
            refusal.ends_with("Restart this computer, then run the installer again."),
            "{refusal}"
        );
        assert_eq!(fs::read(&store.path).unwrap(), evidence);
    };
    // It starts while the person reads.
    let mut agent = None;
    refused(settle(&prefix, false, false, |_| {
        agent = Some(start_agent().1);
        Ok(Some("yes\n".into()))
    }));
    // It is there before the question.
    refused(settle(&prefix, false, false, |_| {
        panic!("it can't be set aside")
    }));
    // Being sure is for after a restart.
    refused(settle(&prefix, true, true, |_| unreachable!()));

    // After a restart, only closing it helps, however sure the person is.
    let (_, evidence) = save_update(&store, &BootId::new("earlier"), Phase::Restoring);
    for ignoring_agents in [false, true] {
        let refusal = settle(&prefix, true, ignoring_agents, |_| unreachable!()).unwrap_err();
        assert!(refusal.contains("claude (PID "), "{refusal}");
        assert!(
            refusal.contains("Close it, or run `kill ")
                && refusal.ends_with(" to end it, then run the installer again."),
            "{refusal}"
        );
        assert_eq!(fs::read(&store.path).unwrap(), evidence);
    }
    fs::remove_dir_all(agent.unwrap()).unwrap();
    assert_eq!(settle(&prefix, true, false, |_| unreachable!()), Ok(true));
}

/// Whoever uses the data can still finish the update or start a chat from it.
/// A crash or a reboot leaves the same claim with nobody behind it.
#[test]
fn an_update_is_set_aside_only_while_nobody_uses_the_data() {
    use crate::instance::state_claim::{Claimant, claim_daemon_state_in, claims_directory};
    use std::os::unix::fs::PermissionsExt;
    if !after_a_reboot("an_update_is_set_aside_only_while_nobody_uses_the_data") {
        return;
    }
    let store = Store::discover().unwrap();
    let saved = || save_update(&store, &BootId::new("earlier"), Phase::Prepared).1;
    let mut evidence = saved();
    let left_alone = |evidence: &[u8]| {
        let command = abandon_after(|| panic!("somebody uses the data")).unwrap_err();
        #[cfg(any(feature = "host", feature = "ui"))]
        {
            let refused = RefusedUpdate::from_another_boot().unwrap().unwrap();
            let window = refused.abandon_unless(nobody_looks).unwrap_err();
            assert_eq!(window, command, "the window says what the command says");
        }
        assert_eq!(fs::read(&store.path).unwrap(), evidence);
        assert!(store.set_aside().sources.is_empty());
        command
    };

    // An updater holds this while its background services change.
    let update = crate::instance::UiUpdateGuard::acquire().unwrap();
    let refusal = left_alone(&evidence);
    assert!(refusal.contains("starting or updating"), "{refusal}");
    drop(update);

    // Another login session serves the same data.
    let directory = store.path.with_file_name("other-runtime");
    let other = crate::daemon::RuntimePaths {
        socket: directory.join("daemon.sock"),
        lock: directory.join("cagentsd.lock"),
        directory,
    };
    let claims = claims_directory().unwrap();
    let lease = crate::daemon::HostLease::acquire_for_maintenance(&other).unwrap();
    let claim =
        claim_daemon_state_in(&claims, &other.lock, Some("other"), Claimant::Daemon).unwrap();
    let refusal = left_alone(&evidence);
    assert!(refusal.contains("is using this cagents data"), "{refusal}");
    // Its updater keeps the lease once the background service has exited.
    drop(claim);
    left_alone(&evidence);

    // Nobody is behind the same record now.
    drop(lease);
    let record = claims.join("daemon.lock");
    let recorded = fs::read(&record).unwrap();
    abandon(RunningAgents::Ignore).unwrap();
    assert!(!store.path.exists());
    assert_eq!(
        fs::read(&record).unwrap(),
        recorded,
        "it still tells whose update a later checkpoint is"
    );

    // Whether anybody is can't be told.
    evidence = saved();
    store.forget_set_aside(&store.set_aside().sources).unwrap();
    let unreadable: [(&[u8], u32); 2] = [(b"{", 0o600), (&recorded, 0o644)];
    for (bytes, mode) in unreadable {
        fs::write(&record, bytes).unwrap();
        fs::set_permissions(&record, fs::Permissions::from_mode(mode)).unwrap();
        let refusal = left_alone(&evidence);
        assert!(
            refusal.contains(&format!("is unreadable: {}.", record.display())),
            "{refusal}"
        );
        assert_eq!(fs::read(&record).unwrap(), bytes);
    }
    // The person did what it says.
    fs::rename(&record, claims.join("moved-aside")).unwrap();
    abandon(RunningAgents::Ignore).unwrap();
    assert!(!store.path.exists());
}

/// The note only helps the next start name what it couldn't save.
#[test]
fn an_unusable_note_never_keeps_an_update_from_being_set_aside() {
    use std::os::unix::fs::PermissionsExt;
    if !after_a_reboot("an_unusable_note_never_keeps_an_update_from_being_set_aside") {
        return;
    }
    let store = Store::discover().unwrap();
    let note = store.path.with_file_name("daemon-upgrade.set-aside.json");
    let unusable: [(&[u8], u32); 4] = [
        (b"", 0o600),
        (b"{", 0o600),
        (br#"{"version":2,"sources":[]}"#, 0o600),
        (br#"{"version":1,"sources":[]}"#, 0o644),
    ];
    for (bytes, mode) in unusable {
        fs::write(&note, bytes).unwrap();
        fs::set_permissions(&note, fs::Permissions::from_mode(mode)).unwrap();
        let (ended, evidence) = save_update(&store, &BootId::new("earlier"), Phase::Prepared);
        let abandoned = abandon(RunningAgents::Ignore).unwrap();
        assert_eq!(fs::read(abandoned.archive).unwrap(), evidence);
        assert_eq!(store.set_aside().abandoned, [ended]);
    }
    let mut kept: Vec<_> = fs::read_dir(note.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_string_lossy();
            name.starts_with("daemon-upgrade.set-aside.") && name.ends_with(".unreadable.json")
        })
        .map(|path| fs::read(path).unwrap())
        .collect();
    let mut unusable = unusable.map(|(bytes, _)| bytes.to_vec());
    kept.sort();
    unusable.sort();
    assert_eq!(kept, unusable, "each is kept as it was");
}

#[cfg(any(feature = "host", feature = "ui"))]
fn nobody_looks() -> Result<(), String> {
    panic!("nothing is set aside, so there is nothing to look for")
}

#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn a_press_sets_aside_the_refused_update_of_another_boot_in_any_phase() {
    if !after_a_reboot("a_press_sets_aside_the_refused_update_of_another_boot_in_any_phase") {
        return;
    }
    assert_eq!(RefusedUpdate::from_another_boot(), Ok(None));
    let store = Store::discover().unwrap();
    let mut noted = Vec::new();
    for phase in [Phase::Ready, Phase::Prepared, Phase::Restoring] {
        let (ended, evidence) = save_update(&store, &BootId::new("earlier"), phase);
        assert_eq!(RefusedUpdate::interrupted(), Ok(None), "{phase:?}");
        let refused = RefusedUpdate::from_another_boot().unwrap().unwrap();

        let running = Err("An agent from before is still running".to_owned());
        assert_eq!(refused.abandon_unless(|| running.clone()), running);
        assert_eq!(fs::read(&store.path).unwrap(), evidence);
        assert_eq!(store.set_aside().sources, noted);

        refused.abandon_unless(|| Ok(())).unwrap();
        assert!(!store.path.exists(), "{phase:?}");
        noted.push(ended);
        assert_eq!(store.set_aside().sources, noted, "{phase:?}");
        assert_eq!(store.abandoned_checkpoints().unwrap().count(), noted.len());

        // A second window's press finds it done.
        refused.abandon_unless(nobody_looks).unwrap();
        assert_eq!(store.abandoned_checkpoints().unwrap().count(), noted.len());
    }
}

/// Another computer that shares the data can go on with its update while a
/// person reads the window here.
#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn a_press_leaves_an_update_that_moved_on_alone() {
    if !after_a_reboot("a_press_leaves_an_update_that_moved_on_alone") {
        return;
    }
    let elsewhere = BootId::new("elsewhere");
    let store = Store::discover().unwrap();
    let left_alone = |expected: &[u8]| {
        assert_eq!(fs::read(&store.path).unwrap(), expected);
        assert!(store.set_aside().sources.is_empty());
        assert_eq!(store.abandoned_checkpoints().unwrap().count(), 0);
    };

    let (_, evidence) = save_update(&store, &elsewhere, Phase::Prepared);
    let refused = RefusedUpdate::from_another_boot().unwrap().unwrap();
    store
        .transition_restore_phase(&crate::digest::sha256_hex(&evidence), Phase::Ready)
        .unwrap();
    let ready = fs::read(&store.path).unwrap();
    refused.abandon_unless(nobody_looks).unwrap();
    left_alone(&ready);

    // It moves on while this computer looks for programs.
    let refused = RefusedUpdate::from_another_boot().unwrap().unwrap();
    let mut next = Vec::new();
    refused
        .abandon_unless(|| {
            next = save_update(&store, &elsewhere, Phase::Prepared).1;
            Ok(())
        })
        .unwrap();
    left_alone(&next);

    // It finished.
    let refused = RefusedUpdate::from_another_boot().unwrap().unwrap();
    fs::remove_file(&store.path).unwrap();
    refused.abandon_unless(nobody_looks).unwrap();
    assert!(store.set_aside().sources.is_empty());
}

#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn a_press_sets_aside_the_update_interrupted_in_this_boot_that_it_showed() {
    if !after_a_reboot("a_press_sets_aside_the_update_interrupted_in_this_boot_that_it_showed") {
        return;
    }
    let here = crate::daemon::read_boot_id().unwrap();
    let store = Store::discover().unwrap();
    let mut noted = Vec::new();
    for phase in [Phase::Prepared, Phase::Restoring] {
        let (interrupted, evidence) = save_update(&store, &here, phase);
        assert_eq!(RefusedUpdate::from_another_boot(), Ok(None), "{phase:?}");
        let refused = RefusedUpdate::interrupted().unwrap().unwrap();
        let running = Err("An agent from before is still running".to_owned());
        assert_eq!(refused.abandon_unless(|| running.clone()), running);
        assert_eq!(fs::read(&store.path).unwrap(), evidence);
        refused.abandon_unless(|| Ok(())).unwrap();
        assert!(!store.path.exists(), "{phase:?}");
        noted.push(interrupted);
        assert_eq!(store.abandoned_checkpoints().unwrap().count(), noted.len());
        assert_eq!(store.set_aside().abandoned, noted);

        // Another update stopped since this window told the person about one.
        let (_, newer) = save_update(&store, &here, phase);
        refused.abandon_unless(nobody_looks).unwrap();
        assert_eq!(fs::read(&store.path).unwrap(), newer);
    }
    // The daemon replays a Ready one of its own boot.
    save_update(&store, &here, Phase::Ready);
    assert_eq!(RefusedUpdate::interrupted(), Ok(None));
}

/// The version that was updated from can still be the one a terminal finds.
#[test]
fn a_command_to_type_is_this_versions_own() {
    let root = tempfile::tempdir().unwrap();
    let [old, new, linked] = ["old", "it's new", "linked"].map(|name| {
        let directory = root.path().join(name);
        std::fs::create_dir(&directory).unwrap();
        directory
    });
    for directory in [&old, &new] {
        std::fs::write(directory.join("cagents"), "").unwrap();
    }
    let cli = new.join("cagents");
    std::os::unix::fs::symlink(&cli, linked.join("cagents")).unwrap();
    let named = |search: &[&std::path::PathBuf]| {
        super::command_for(&cli, Some(&std::env::join_paths(search).unwrap()))
    };
    let path = format!("'{}/it'\\''s new/cagents'", root.path().display());
    assert_eq!(named(&[&linked, &old]), "cagents");
    assert_eq!(named(&[&old, &linked]), path);
    assert_eq!(super::command_for(&cli, None), path);
    // Such as a development build of the window alone.
    assert_eq!(
        super::command_for(&root.path().join("cagents"), None),
        "cagents"
    );
}

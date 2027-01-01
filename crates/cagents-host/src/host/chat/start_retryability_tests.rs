//! Startup recovery through the real HOST dispatch and framed native client.
//! HostClientWire runs the actual client server, registration and delivery.
//! Provider fixtures are offline, receive no prompts, and run in a private home.
use super::*;
use crate::{
    chat::client::ClientHandle, host::fixture_test, model::LaunchRecipe, process::CommandSpec,
};
use std::{
    fs,
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command},
};

const THREAD: &str = "92bec561-2706-4e26-a34d-468f5a67148c";

fn isolated(name: &str) -> Option<PathBuf> {
    const MODE: &str = "CAGENTS_START_RETRYABILITY_TEST";
    if std::env::var(MODE).as_deref() == Ok(name) {
        return Some(
            std::env::var_os("CAGENTS_START_RETRYABILITY_ROOT")
                .unwrap()
                .into(),
        );
    }
    #[cfg(target_os = "linux")]
    let parent = std::env::temp_dir();
    #[cfg(target_os = "macos")]
    let parent = PathBuf::from("/var/tmp");
    let directory = fixture_test::root(".tmp", &parent);
    let root = directory.path();
    fs::write(root.join(".cagents-fixture-root"), "").unwrap();
    fs::create_dir(root.join("scripts")).unwrap();
    fs::write(
        root.join("scripts/fixture_home.py"),
        include_str!("../../../../../scripts/fixture_home.py"),
    )
    .unwrap();
    for path in ["home/.codex", "home/.claude", "bin", "project"] {
        fs::create_dir_all(root.join(path)).unwrap();
    }
    let selector = format!("host::chat::start_retryability_tests::{name}");
    let command = fixture_test::exact(
        CommandSpec::new(std::env::current_exe().unwrap()),
        &selector,
    );
    let command = fixture_test::retain_env(
        command,
        &[
            crate::agent_execution::AUTHORITY_ENV,
            crate::retained_fixture::OWNER_ENV,
        ],
    );
    let command = fixture_test::private_paths(command, root, &root.join("r"))
        .env(MODE, name)
        .env("CAGENTS_START_RETRYABILITY_ROOT", root)
        .env("CODEX_HOME", root.join("home/.codex"))
        .env("TMPDIR", root)
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", root.join("bin").display()),
        )
        .timeout(Duration::from_secs(90));
    fixture_test::run_logged(&command, root, "stdout", "stderr").assert_passed(&command);
    None
}

fn setup(root: &Path, name: &str) -> (SharedHost, HostSessionProof) {
    let proof = HostSessionProof {
        host_session_id: name.into(),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: "startup-retry".into(),
    };
    let mut state = HostState::new(proof.clone());
    state.enable_holder_recovery();
    state.install_model(super::super::model::Registry::at(&root.join("registry.sqlite3")).unwrap());
    (Arc::new(HostLock::new(state)), proof)
}

fn session(root: &Path, provider: Provider, arguments: Vec<String>) -> Session {
    Session {
        id: TerminalId::new(),
        proof: None,
        terminal: None,
        native_continuity: Default::default(),
        owned_codex_listener: None,
        launch: chat::Launch {
            provider,
            session_id: Some(THREAD.into()),
            recipe: LaunchRecipe {
                program: root
                    .join("bin")
                    .join(provider.executable())
                    .to_str()
                    .unwrap()
                    .into(),
                arguments,
                working_directory: root.join("project"),
                environment: BTreeMap::from([
                    ("HOME".into(), root.join("home").to_str().unwrap().into()),
                    (
                        "CODEX_HOME".into(),
                        root.join("home/.codex").to_str().unwrap().into(),
                    ),
                    ("PATH".into(), "/usr/bin:/bin".into()),
                ]),
                unset_environment: Default::default(),
            },
            draft_model: None,
        },
    }
}

fn connect(session: &Session, intent: chat::Intent) -> Result<ClientHandle, chat::StartFailure> {
    ClientHandle::connect(
        crate::device::registry().primary(),
        session.clone(),
        intent,
        None,
        false,
        |_| {},
    )
}

fn refused(session: &Session) -> chat::StartFailure {
    match connect(session, chat::Intent::Start) {
        Ok(handle) => {
            let _ = handle.close();
            panic!("the real daemon unexpectedly accepted the invalid start")
        }
        Err(failure) => failure,
    }
}

fn wait_for_ready(host: &SharedHost, source: &Session, client: &ClientHandle) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let handle = host.lock().unwrap().chats[&source.id].handle();
        let snapshot = handle.attachment_snapshot();
        assert!(!snapshot.exited, "provider exited: {:?}", snapshot.error);
        if snapshot.ready {
            assert_eq!(snapshot.session_id, source.launch.session_id);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "provider did not become ready: {:?}",
            snapshot.error
        );
        thread::sleep(Duration::from_millis(10));
    }
    // Full HOST delivery sends the visibility edge that makes the client
    // request an authoritative unconditional snapshot on reveal.
    client.set_visible(false).unwrap();
    client.set_visible(true).unwrap();
    loop {
        if client
            .resident_snapshot_with_clock()
            .is_some_and(|(snapshot, _)| snapshot.ready)
        {
            assert_eq!(client.snapshot().session_id, source.launch.session_id);
            assert_eq!(client.session().id, source.id);
            assert_eq!(client.session().launch, source.launch);
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the native client did not hydrate its exact ready conversation"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn write_omp_fixture(path: &Path, interpreter: &str) {
    let program = r#"import json, os, pathlib, sys
root = pathlib.Path(os.environ["HOME"]).parent
args = sys.argv[1:]
session = args[args.index('--resume') + 1]
with (root / 'launches').open('a') as log:
    log.write(session + '\n')
print(json.dumps({'type': 'ready'}), flush=True)
for line in sys.stdin:
    request = json.loads(line)
    kind = request['type']
    assert kind not in ('prompt', 'steer', 'follow_up'), 'the fixture never submits input'
    data = {}
    if kind == 'get_state':
        data = {'sessionId': session, 'isStreaming': False, 'isCompacting': False}
    elif kind == 'get_messages_page':
        data = {'messages': [], 'nextCursor': None}
    print(json.dumps({'type': 'response', 'id': request['id'], 'command': kind,
                     'success': True, 'data': data}), flush=True)
"#;
    fs::write(path, format!("#!{interpreter}\n{program}")).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn start_finds_a_provider_and_its_interpreter_installed_after_accounts_discovers_path() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated(
        "start_finds_a_provider_and_its_interpreter_installed_after_accounts_discovers_path",
    ) else {
        return;
    };
    let project = root.join("project");
    let shell = LaunchRecipe::shell(project).unwrap().program;
    let home = root.join("home");
    match Path::new(&shell).file_name().and_then(|name| name.to_str()) {
        Some("fish") => {
            fs::create_dir(root.join("config/fish")).unwrap();
            fs::write(
                root.join("config/fish/config.fish"),
                "if test -d $HOME/.local/bin
    set -gx PATH $HOME/.local/bin $HOME/runtime/bin $PATH
end
",
            )
            .unwrap();
        }
        Some("bash" | "zsh" | "sh" | "dash" | "ksh") => {
            // A separate login file deliberately does not source interactive startup.
            let profile = match Path::new(&shell).file_name().unwrap().to_str().unwrap() {
                "bash" => ".bash_profile",
                "zsh" => ".zprofile",
                _ => ".profile",
            };
            fs::write(
                home.join(profile),
                r#"[ ! -d "$HOME/.local/bin" ] || export PATH="$HOME/.local/bin:$HOME/runtime/bin:$PATH"
"#,
            )
            .unwrap();
        }
        _ => {
            eprintln!("private startup fixture does not provide a profile for {shell}");
            return;
        }
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut source = session(&root, Provider::Omp, vec![]);
    let program = "cagents-path-fixture-omp";
    source.launch.recipe.program = program.into();
    source.launch.recipe.environment.remove("PATH");
    let (host, proof) = setup(&root, "provider-path-refresh");
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let _wire = super::retained_admission_tests::HostClientWire::start_native(&host, &proof);
    let before = runtime.block_on(crate::account::probe::search_path());
    assert!(crate::account::probe::find_executable(program, before.as_deref()).is_none());

    fs::create_dir_all(home.join(".local/bin")).unwrap();
    fs::create_dir_all(home.join("runtime/bin")).unwrap();
    let provider = home.join(".local/bin").join(program);
    std::os::unix::fs::symlink(
        "/usr/bin/python3",
        home.join("runtime/bin/cagents-path-fixture-python"),
    )
    .unwrap();
    write_omp_fixture(&provider, "/usr/bin/env cagents-path-fixture-python");
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();

    let client = connect(&source, chat::Intent::Start).unwrap();
    wait_for_ready(&host, &source, &client);
    assert_eq!(
        crate::account::probe::find_executable(
            program,
            crate::account::probe::current_search_path().as_deref()
        ),
        Some(provider),
    );
    assert_eq!(
        fs::read_to_string(root.join("launches")).unwrap(),
        format!("{THREAD}\n")
    );
    client.close().unwrap();
}

#[test]
fn executable_permission_repair_retries_the_same_saved_conversation() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated("executable_permission_repair_retries_the_same_saved_conversation")
    else {
        return;
    };
    let provider = root.join("bin/omp");
    write_omp_fixture(&provider, "/usr/bin/python3");
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o600)).unwrap();
    let source = session(&root, Provider::Omp, vec![]);
    let (host, proof) = setup(&root, "permission-retry");
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let _wire = super::retained_admission_tests::HostClientWire::start_native(&host, &proof);
    let failure = refused(&source);
    assert_eq!(
        failure.recovery,
        chat::Recovery::Retry,
        "{}",
        failure.message
    );
    assert_eq!(
        failure.message,
        chat::failure::provider_not_installed(&source.launch.recipe.program)
    );
    assert!(!root.join("launches").exists());
    assert!(host.lock().unwrap().chat_spawning.is_empty());
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
    let client = connect(&source, chat::Intent::RetryStart).unwrap();
    wait_for_ready(&host, &source, &client);
    assert_eq!(
        fs::read_to_string(root.join("launches")).unwrap(),
        format!("{THREAD}\n")
    );
    client.close().unwrap();
    assert!(host.lock().unwrap().chats.is_empty());
}

/// Reconnect or Send, pressed while the conversation's saved page still opens,
/// starts it: neither admission nor publication takes the reader for a start.
#[test]
fn a_saved_conversation_starts_while_its_page_is_still_opening() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated("a_saved_conversation_starts_while_its_page_is_still_opening") else {
        return;
    };
    write_omp_fixture(&root.join("bin/omp"), "/usr/bin/python3");
    fs::set_permissions(root.join("bin/omp"), fs::Permissions::from_mode(0o700)).unwrap();
    let source = session(&root, Provider::Omp, vec![]);
    let (host, proof) = setup(&root, "start-beside-reader");
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let _wire = super::retained_admission_tests::HostClientWire::start_native(&host, &proof);
    let mut reader = source.clone();
    reader.id = TerminalId::new();
    let opening = capacity::Reservation::for_history(&host, &reader)
        .unwrap()
        .unwrap();
    let client = connect(&source, chat::Intent::Start).unwrap();
    wait_for_ready(&host, &source, &client);
    assert!(opening.holds(&host.lock().unwrap(), reader.id));
    assert_eq!(
        fs::read_to_string(root.join("launches")).unwrap(),
        format!("{THREAD}\n")
    );
    client.close().unwrap();
    drop(opening);
    assert!(host.lock().unwrap().chat_spawning.is_empty());
}

#[test]
fn codex_recipe_thread_conflict_is_blocked_without_launching_a_provider() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) =
        isolated("codex_recipe_thread_conflict_is_blocked_without_launching_a_provider")
    else {
        return;
    };
    let provider = root.join("bin/codex");
    fs::write(
        &provider,
        "#!/bin/sh\nprintf 'unexpected launch\\n' > \"$HOME/../launches\"\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
    let source = session(
        &root,
        Provider::Codex,
        vec!["resume".into(), uuid::Uuid::new_v4().to_string()],
    );
    let (host, proof) = setup(&root, "recipe-conflict");
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let _wire = super::retained_admission_tests::HostClientWire::start_native(&host, &proof);
    let failure = refused(&source);
    assert_eq!(
        failure.recovery,
        chat::Recovery::Blocked,
        "{}",
        failure.message
    );
    assert_eq!(
        failure.message,
        "Codex recipe resume ID does not match the selected thread"
    );
    assert!(!root.join("launches").exists());
    assert!(host.lock().unwrap().chats.is_empty());
    assert!(host.lock().unwrap().chat_spawning.is_empty());
}

struct FixtureServer(Child);
impl Drop for FixtureServer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_codex_peer(root: &Path, socket: &Path, home: &Path) -> FixtureServer {
    let provider = root.join("bin/codex");
    let address = format!("unix://{}", socket.display());
    let mut server = FixtureServer(
        Command::new("/usr/bin/python3")
            .arg(&provider)
            .args(["--listen", &address])
            .env_clear()
            .env("CAGENTS_ESCAPE_FIXTURE_ROOT", root)
            .env("CODEX_HOME", home)
            .env("XDG_RUNTIME_DIR", root.join("r"))
            .stdout(fs::File::create(root.join("peer.stdout")).unwrap())
            .stderr(fs::File::create(root.join("peer.stderr")).unwrap())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        assert!(
            server.0.try_wait().unwrap().is_none(),
            "fixture server exited: {}",
            fs::read_to_string(root.join("peer.stderr")).unwrap()
        );
        assert!(
            Instant::now() < deadline,
            "fixture server never bound its socket"
        );
        thread::sleep(Duration::from_millis(10));
    }
    server
}

/// A real installed census row, with private account capture and exact owned
/// kernel process identities. These tests exercise preparation, not helper RPC
/// or provider execution; the earlier helper has already been reaped.
fn ended_claude_census(
    host: &SharedHost,
    source: &Session,
    root_process: crate::daemon::holder_registry::Process,
) {
    use crate::daemon::holder_registry::{BuildIdentity, Kind, Process, Record};
    let mut helper = FixtureServer(
        Command::new("/bin/sleep")
            .arg("120")
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    let holder = Process::read(helper.0.id() as i32).unwrap();
    helper.0.kill().unwrap();
    helper.0.wait().unwrap();
    assert!(!holder.is_current());
    let owner = Record {
        version: 4,
        build: Some(BuildIdentity {
            version: "fixture".into(),
            commit: None,
            capabilities: vec![crate::daemon::holder_registry::RETAINED_CLAUDE_CAPABILITY.into()],
        }),
        kind: Kind::Native,
        application: crate::instance::APPLICATION_ID.into(),
        boot: source.proof.as_ref().unwrap().boot_id.clone(),
        terminal: source.id,
        holder,
        root: root_process,
    };
    let scope = crate::account::scope::LaunchAccountScope::resolve(
        Provider::Claude,
        &source.launch.recipe.working_directory,
        &source.launch.recipe.arguments,
        |name| source.launch.recipe.environment.get(name).map(Into::into),
    )
    .unwrap();
    super::super::agent_execution::registry(host)
        .unwrap()
        .lock()
        .unwrap()
        .register_native_actor_ownership(uuid::Uuid::new_v4(), &owner, source, Ok(&scope))
        .unwrap();
}

fn retained_claude_source(root: &Path, proof: &HostSessionProof) -> Session {
    let mut source = session(root, Provider::Claude, vec![]);
    source.proof = Some(proof.clone());
    source.native_continuity = chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    source.launch.recipe.environment.insert(
        "CLAUDE_CONFIG_DIR".into(),
        root.join("home/.claude").to_str().unwrap().into(),
    );
    source
}

fn resume_refused(source: &Session) -> chat::StartFailure {
    match connect(source, chat::Intent::Resume) {
        Ok(handle) => {
            let _ = handle.close();
            panic!("unsettled retained source unexpectedly resumed")
        }
        Err(failure) => failure,
    }
}

/// The initial refusal traverses the actual native client. The repair proves
/// the same source's public preparation boundary succeeds without granting or
/// exercising a provider launch, which belongs to the separate start tests.
fn assert_repaired_resume_prepares(host: &SharedHost, source: &Session) {
    let ServerResponse::ChatResumePrepared { session } = process_inner(
        host,
        0,
        ClientRequest::ChatPrepareResume {
            source: source.clone(),
        },
    )
    .unwrap() else {
        panic!("the repaired exact source did not prepare its saved conversation")
    };
    assert_ne!(session.id, source.id);
    assert_eq!(session.launch, source.launch);
    assert_eq!(session.proof, None);
    assert!(host.lock().unwrap().chats.is_empty());
    assert!(host.lock().unwrap().chat_spawning.is_empty());
    assert!(host.lock().unwrap().native_actor_startups.is_empty());
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn an_unretired_owner_from_another_boot_does_not_block_resume() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated("an_unretired_owner_from_another_boot_does_not_block_resume") else {
        return;
    };
    let (host, proof) = setup(&root, "resume-after-stale-owner");
    let source = retained_claude_source(&root, &proof);
    let mut earlier_boot = proof.clone();
    earlier_boot.boot_id = "earlier-boot".into();
    let earlier_pane = retained_claude_source(&root, &earlier_boot);
    assert_ne!(earlier_pane.id, source.id);
    assert_eq!(earlier_pane.launch, source.launch);

    let mut provider = FixtureServer(
        Command::new("/bin/sleep")
            .arg("120")
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    let process = crate::daemon::holder_registry::Process::read(provider.0.id() as i32).unwrap();
    provider.0.kill().unwrap();
    provider.0.wait().unwrap();
    ended_claude_census(&host, &source, process.clone());
    ended_claude_census(&host, &earlier_pane, process);

    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    assert_repaired_resume_prepares(&host, &source);

    // A sibling from an earlier daemon incarnation in this boot may still
    // write to the conversation.
    let mut earlier_incarnation = proof.clone();
    earlier_incarnation.host_incarnation = "earlier-daemon".into();
    let sibling = retained_claude_source(&root, &earlier_incarnation);
    assert_ne!(sibling.id, source.id);
    assert_eq!(sibling.launch, source.launch);
    let live_process =
        crate::daemon::holder_registry::Process::read(std::process::id() as i32).unwrap();
    ended_claude_census(&host, &sibling, live_process);
    let refusal = process_inner(&host, 0, ClientRequest::ChatPrepareResume { source })
        .expect_err("a live writer from an earlier daemon incarnation must block resume");
    assert_eq!(refusal.code, ProtocolErrorCode::TerminalUnavailable);
    assert_eq!(
        refusal.message,
        "Another registered owner has no completed retirement"
    );
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn surviving_claude_process_keeps_retry_until_its_owned_process_exits() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated("surviving_claude_process_keeps_retry_until_its_owned_process_exits")
    else {
        return;
    };
    let (host, proof) = setup(&root, "survivor-repair");
    let source = retained_claude_source(&root, &proof);
    let mut provider = FixtureServer(
        Command::new("/bin/sleep")
            .arg("120")
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    let process = crate::daemon::holder_registry::Process::read(provider.0.id() as i32).unwrap();
    ended_claude_census(&host, &source, process.clone());
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let _wire = super::retained_admission_tests::HostClientWire::start_native(&host, &proof);
    let failure = resume_refused(&source);
    assert_eq!(
        failure.recovery,
        chat::Recovery::Retry,
        "{}",
        failure.message
    );
    assert!(failure.message.contains("without verified retirement"));
    assert!(
        process.is_current(),
        "preparation must preserve the earlier process"
    );
    assert!(host.lock().unwrap().chats.is_empty());
    provider.0.kill().unwrap();
    provider.0.wait().unwrap();
    assert!(!process.is_current());
    assert_repaired_resume_prepares(&host, &source);
}

/// A pane whose ended actor ran a different launch cannot prove that actor
/// was its only writer this boot. The client reads that refusal as one a
/// restart lifts, and says the conversation is not reopened yet.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn an_unmatched_ended_actor_waits_for_a_restart_rather_than_a_retry() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated("an_unmatched_ended_actor_waits_for_a_restart_rather_than_a_retry")
    else {
        return;
    };
    let (host, proof) = setup(&root, "unmatched-restart");
    let source = retained_claude_source(&root, &proof);
    let mut issued = source.clone();
    issued
        .launch
        .recipe
        .arguments
        .push("--different-recipe".into());
    let mut provider = FixtureServer(
        Command::new("/bin/sleep")
            .arg("120")
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    let process = crate::daemon::holder_registry::Process::read(provider.0.id() as i32).unwrap();
    provider.0.kill().unwrap();
    provider.0.wait().unwrap();
    ended_claude_census(&host, &issued, process);
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let _wire = super::retained_admission_tests::HostClientWire::start_native(&host, &proof);
    let failure = resume_refused(&source);
    assert_eq!(
        failure.recovery,
        chat::Recovery::AfterRestart,
        "{}",
        failure.message
    );
    assert_eq!(
        failure.message,
        chat::unproven_owner_refusal(Provider::Claude, chat::Unproven::Untraceable)
    );
    assert!(host.lock().unwrap().chats.is_empty());
    assert!(host.lock().unwrap().chat_spawning.is_empty());
    assert!(host.lock().unwrap().native_actor_startups.is_empty());

    // The caption's promise: after a restart, the card's own restore asks
    // for the same source, and a daemon of the new boot prepares it.
    drop(_wire);
    drop(_lease);
    drop(host);
    let daemon = |proof: &HostSessionProof| -> SharedHost {
        let mut state = HostState::new(proof.clone());
        state.enable_holder_recovery();
        state.install_model(
            super::super::model::Registry::at(&root.join("registry.sqlite3")).unwrap(),
        );
        Arc::new(HostLock::new(state))
    };
    // Another daemon of the same boot still cannot prove the old owner gone.
    let same_boot = HostSessionProof {
        host_session_id: "unmatched-same-boot".into(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: "same-boot-restart".into(),
    };
    let host = daemon(&same_boot);
    let lease = crate::daemon::HostLease::acquire(&paths, &same_boot).unwrap();
    let refusal = process_inner(
        &host,
        0,
        ClientRequest::ChatPrepareResume {
            source: source.clone(),
        },
    )
    .expect_err("a daemon restart within the boot proves nothing");
    assert_eq!(refusal.code, ProtocolErrorCode::UntraceableChatOwner);
    assert_eq!(
        refusal.message,
        chat::unproven_owner_refusal(Provider::Claude, chat::Unproven::Untraceable)
    );
    drop(lease);
    drop(host);
    let restarted = HostSessionProof {
        host_session_id: "unmatched-after-restart".into(),
        boot_id: "a-later-boot".into(),
        host_incarnation: "after-restart".into(),
    };
    let host = daemon(&restarted);
    let _lease = crate::daemon::HostLease::acquire(&paths, &restarted).unwrap();
    let ServerResponse::ChatResumePrepared { session } = process_inner(
        &host,
        0,
        ClientRequest::ChatPrepareResume {
            source: source.clone(),
        },
    )
    .unwrap_or_else(|error| panic!("the restarted daemon refused: {}", error.message)) else {
        panic!("the restarted daemon did not prepare the saved conversation")
    };
    assert_ne!(session.id, source.id);
    assert_eq!(session.launch, source.launch);
    assert!(host.lock().unwrap().chats.is_empty());
}

/// Asks for the resume of `source`, as sending to its ended chat does.
fn prepare(
    host: &SharedHost,
    source: &Session,
) -> Result<Session, crate::terminal_ipc::ProtocolError> {
    match process_inner(
        host,
        0,
        ClientRequest::ChatPrepareResume {
            source: source.clone(),
        },
    )? {
        ServerResponse::ChatResumePrepared { session } => Ok(session),
        _ => panic!("a resume answers with what it prepared"),
    }
}

/// A chat whose agent left no record. Its conversation is its own, as every
/// process of this user counts, those of other tests included.
fn unrecorded_claude_source(root: &Path, proof: &HostSessionProof) -> Session {
    let mut source = retained_claude_source(root, proof);
    source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    source
}

/// A process that runs as Claude in the project, with `arguments`, and
/// `authority` as what it was given to act for its chat.
fn claude(root: &Path, arguments: &[&str], authority: Option<&str>) -> FixtureServer {
    let program = root.join("bin/claude");
    if !program.exists() {
        fs::copy("/bin/sh", &program).unwrap();
    }
    let mut command = Command::new(program);
    command
        .args(["-c", "read line", "claude", "--print"])
        .args(arguments)
        .current_dir(root.join("project"))
        .env_remove(crate::agent_execution::AUTHORITY_ENV)
        .stdin(std::process::Stdio::piped())
        .process_group(0);
    if let Some(authority) = authority {
        command.env(crate::agent_execution::AUTHORITY_ENV, authority);
    }
    FixtureServer(command.spawn().unwrap())
}

/// Nothing of a chat's last agent runs, which left no record of itself: the
/// chat goes on.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_chat_without_a_record_goes_on_once_nothing_of_its_agent_runs() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated("a_chat_without_a_record_goes_on_once_nothing_of_its_agent_runs")
    else {
        return;
    };
    let (host, proof) = setup(&root, "no-record");
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let source = unrecorded_claude_source(&root, &proof);
    let mut missing = source.clone();
    missing.launch.recipe.working_directory.push("gone");
    let refusal = prepare(&host, &missing).unwrap_err();
    assert_eq!(refusal.code, ProtocolErrorCode::UntraceableChatOwner);
    assert!(!refusal.retryable);
    assert_eq!(
        super::commands::owner_refusal(Provider::Claude, chat::Unproven::Unread).code,
        ProtocolErrorCode::UnprovenChatOwner
    );
    let session = prepare(&host, &source).unwrap();
    assert_ne!(session.id, source.id);
    assert_eq!(session.launch, source.launch);
    assert!(host.lock().unwrap().chats.is_empty());
}

/// A chat's last agent left no record and still runs. It is never joined by a
/// second one, and the refusal names it. Once it has ended the chat goes on.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_chat_without_a_record_is_refused_while_its_agent_may_run() {
    use crate::agent_execution::HostedSession;
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated("a_chat_without_a_record_is_refused_while_its_agent_may_run") else {
        return;
    };
    let (host, proof) = setup(&root, "no-record-live");
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let source = unrecorded_claude_source(&root, &proof);
    let given = |session: &Session| {
        super::super::agent_execution::registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .fresh_agent_authority(&HostedSession::Chat(session.clone()))
            .unwrap()
            .token()
            .unwrap()
            .to_owned()
    };
    let own = given(&source);
    let theirs = given(&unrecorded_claude_source(&root, &proof));
    let other = uuid::Uuid::new_v4().to_string();

    let conversation = source.launch.session_id.clone().unwrap();
    let may_be_it: [(&str, &[&str], Option<&str>); 3] = [
        (
            "it names the conversation",
            &["--resume", &conversation],
            None,
        ),
        ("it was given what the chat's agent was", &[], Some(&own)),
        (
            "nothing says whose it is",
            &["--resume", &other],
            Some("unknown"),
        ),
    ];
    for (why, arguments, authority) in may_be_it {
        let mut agent = claude(&root, arguments, authority);
        let refusal = prepare(&host, &source).expect_err(why);
        assert_eq!(refusal.code, ProtocolErrorCode::UnprovenChatOwner, "{why}");
        assert!(!refusal.retryable);
        let found = chat::Unproven::Process {
            pid: agent.0.id() as i32,
            name: "claude",
        };
        assert_eq!(
            refusal.message,
            chat::unproven_owner_refusal(Provider::Claude, found),
            "{why}"
        );
        assert!(host.lock().unwrap().chats.is_empty());
        agent.0.kill().unwrap();
        agent.0.wait().unwrap();
    }

    let _another = claude(&root, &["--resume", &other], Some(&theirs));
    let _persons = claude(&root, &[], None);
    prepare(&host, &source).expect("neither is this chat's agent");
}

/// A helper's discovery file outlived it, and its PID now names another
/// process, which isn't the helper.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_reused_pid_is_not_taken_for_a_chats_agent() {
    use crate::daemon::holder_registry::{self, Kind, Process};
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated("a_reused_pid_is_not_taken_for_a_chats_agent") else {
        return;
    };
    let (host, proof) = setup(&root, "no-record-reused");
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let source = unrecorded_claude_source(&root, &proof);
    let now = claude(&root, &[], None);
    let current = Process::read(now.0.id() as i32).unwrap();
    let earlier = Process {
        start: current.start - 1,
        ..current.clone()
    };
    let directory = holder_registry::directory(Kind::Native).unwrap();
    crate::secure_file::prepare_private_directory(&directory).unwrap();
    let record = |process: &Process| holder_registry::Record {
        version: 4,
        build: Some(holder_registry::BuildIdentity {
            version: "fixture".into(),
            commit: None,
            capabilities: vec![holder_registry::RETAINED_CLAUDE_CAPABILITY.into()],
        }),
        kind: Kind::Native,
        application: crate::instance::APPLICATION_ID.into(),
        boot: proof.boot_id.clone(),
        terminal: source.id,
        holder: process.clone(),
        root: process.clone(),
    };
    record(&earlier).create(&directory).unwrap();
    assert!(matches!(
        unrecorded::left_of(&host, &source),
        Ok(unrecorded::Left::Nothing)
    ));

    // The same PID as the helper it was recorded for is the helper.
    std::fs::remove_file(holder_registry::socket(&directory, source.id).with_extension("json"))
        .unwrap();
    record(&current).create(&directory).unwrap();
    assert!(matches!(
        unrecorded::left_of(&host, &source),
        Ok(unrecorded::Left::Process { pid, .. }) if pid == current.pid
    ));
}

/// Only the ended actor's own record names the terminal that was paired with
/// it. Reopen refuses that chat, so a window isn't told that it stopped.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_chat_whose_ended_actor_had_a_paired_terminal_is_not_said_to_have_stopped() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) =
        isolated("a_chat_whose_ended_actor_had_a_paired_terminal_is_not_said_to_have_stopped")
    else {
        return;
    };
    let (host, proof) = setup(&root, "paired-actor");
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut provider = FixtureServer(
        Command::new("/bin/sleep")
            .arg("120")
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    let process = crate::daemon::holder_registry::Process::read(provider.0.id() as i32).unwrap();
    provider.0.kill().unwrap();
    provider.0.wait().unwrap();
    let earlier = HostSessionProof {
        host_incarnation: "earlier-in-this-boot".into(),
        ..proof
    };
    for paired in [false, true] {
        let mut source = retained_claude_source(&root, &earlier);
        source.id = TerminalId::new();
        let mut issued = source.clone();
        if paired {
            let recipe = source.launch.recipe.clone();
            issued.terminal = Some(Box::new(crate::model::TerminalSession {
                id: TerminalId::new(),
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                launch: recipe.clone(),
                transcript_path: None,
                resume_hint: None,
                continuity: crate::model::TerminalContinuity::RelaunchAvailable {
                    recipe,
                    last_exit: None,
                },
            }));
        }
        ended_claude_census(&host, &issued, process.clone());
        assert!(super::retained_resume::provider_ended(&host, &source).unwrap());
        assert_eq!(
            super::retained_resume::ended_saved_chat(&host, &source),
            !paired
        );
    }
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn missing_captured_claude_home_keeps_retry_until_same_inode_is_restored() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) =
        isolated("missing_captured_claude_home_keeps_retry_until_same_inode_is_restored")
    else {
        return;
    };
    let (host, proof) = setup(&root, "home-repair");
    let source = retained_claude_source(&root, &proof);
    let mut provider = FixtureServer(
        Command::new("/bin/sleep")
            .arg("120")
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    let process = crate::daemon::holder_registry::Process::read(provider.0.id() as i32).unwrap();
    ended_claude_census(&host, &source, process);
    provider.0.kill().unwrap();
    provider.0.wait().unwrap();
    let home = root.join("home/.claude");
    let moved_home = root.join("captured-claude-home");
    fs::rename(&home, &moved_home).unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let _wire = super::retained_admission_tests::HostClientWire::start_native(&host, &proof);
    let failure = resume_refused(&source);
    assert_eq!(
        failure.recovery,
        chat::Recovery::Retry,
        "{}",
        failure.message
    );
    assert!(
        failure
            .message
            .contains("captured provider home is unavailable"),
        "the account check's refusal must reach the client: {}",
        failure.message,
    );
    assert!(host.lock().unwrap().chats.is_empty());
    fs::rename(&moved_home, &home).unwrap();
    assert_repaired_resume_prepares(&host, &source);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn managed_account_registry_io_is_retryable_but_malformed_data_is_blocked() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) =
        isolated("managed_account_registry_io_is_retryable_but_malformed_data_is_blocked")
    else {
        return;
    };
    let homes = crate::account::home::Homes::installation().unwrap();
    let store = crate::account::registry::Store::installation().unwrap();
    let (_, home) = store
        .create_pending(&homes, Provider::Codex, 1, || {
            homes.create(Provider::Codex, None)
        })
        .unwrap();
    let provider = root.join("bin/codex");
    fs::write(
        &provider,
        include_str!("../../../../../tests/fixtures/terminal-escape-codex.py"),
    )
    .unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
    let socket = root.join("r/peer.sock");
    let mut source = session(
        &root,
        Provider::Codex,
        vec!["--remote".into(), format!("unix://{}", socket.display())],
    );
    source
        .launch
        .recipe
        .environment
        .insert("CODEX_HOME".into(), home.to_str().unwrap().into());
    check_launch_account(&source.launch).unwrap();
    let (host, proof) = setup(&root, "registry-repair");
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let _wire = super::retained_admission_tests::HostClientWire::start_native(&host, &proof);
    let registry = crate::instance::project_dirs()
        .unwrap()
        .config_dir()
        .join("accounts.toml");
    let saved_registry = root.join("accounts-valid.toml");
    fs::rename(&registry, &saved_registry).unwrap();
    fs::create_dir(&registry).unwrap();
    let failure = refused(&source);
    assert_eq!(
        failure.recovery,
        chat::Recovery::Retry,
        "{}",
        failure.message
    );
    assert!(
        failure
            .message
            .contains("Cannot verify the selected account")
    );
    assert!(!root.join("provider.json").exists());
    assert!(host.lock().unwrap().chats.is_empty());
    assert!(host.lock().unwrap().chat_spawning.is_empty());

    fs::remove_dir(&registry).unwrap();
    fs::write(&registry, "not valid TOML = [").unwrap();
    fs::set_permissions(&registry, fs::Permissions::from_mode(0o600)).unwrap();
    let malformed = fs::read(&registry).unwrap();
    let failure = refused(&source);
    assert_eq!(
        failure.recovery,
        chat::Recovery::Blocked,
        "{}",
        failure.message
    );
    assert!(
        failure
            .message
            .contains("Cannot verify the selected account")
    );
    assert_eq!(fs::read(&registry).unwrap(), malformed);
    assert!(!root.join("provider.json").exists());
    assert!(host.lock().unwrap().chats.is_empty());
    assert!(host.lock().unwrap().chat_spawning.is_empty());

    // A known unsupported account format needs a newer executable, rather
    // than the resource Retry used for an unreadable registry above.
    let mut future: toml::Value =
        toml::from_str(&fs::read_to_string(&saved_registry).unwrap()).unwrap();
    future["version"] = toml::Value::Integer(i64::from(u32::MAX));
    fs::write(&registry, toml::to_string(&future).unwrap()).unwrap();
    let future_bytes = fs::read(&registry).unwrap();
    let failure = refused(&source);
    assert_eq!(
        failure.recovery,
        chat::Recovery::Blocked,
        "{}",
        failure.message
    );
    assert!(failure.message.contains("newer cagents"));
    assert_eq!(fs::read(&registry).unwrap(), future_bytes);
    assert!(!root.join("provider.json").exists());
    assert!(host.lock().unwrap().chats.is_empty());
    assert!(host.lock().unwrap().chat_spawning.is_empty());

    fs::remove_file(&registry).unwrap();
    fs::rename(&saved_registry, &registry).unwrap();
    let _server = start_codex_peer(&root, &socket, &home);
    let client = connect(&source, chat::Intent::RetryStart).unwrap();
    wait_for_ready(&host, &source, &client);
    assert_eq!(client.session().id, source.id);
    assert_eq!(client.session().launch, source.launch);
    let requests = fs::read_to_string(root.join("rpc-intake.jsonl")).unwrap();
    assert!(requests.lines().all(|line| {
        serde_json::from_str::<serde_json::Value>(line).unwrap()["method"] != "turn/start"
    }));
    client.close().unwrap();
    assert!(host.lock().unwrap().chats.is_empty());
}

#[test]
fn invalid_resume_continuity_stays_blocked_through_prepare_handshake() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated("invalid_resume_continuity_stays_blocked_through_prepare_handshake")
    else {
        return;
    };
    let (host, proof) = setup(&root, "resume-conflict");
    let mut source = session(&root, Provider::Claude, vec![]);
    source.proof = Some(proof.clone());
    source.native_continuity = chat::NativeContinuity::RetainedClaudeActor { protocol: 999 };
    assert!(!source.has_valid_native_continuity());
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let _wire = super::retained_admission_tests::HostClientWire::start_native(&host, &proof);
    let failure = match connect(&source, chat::Intent::Resume) {
        Ok(handle) => {
            let _ = handle.close();
            panic!("invalid retained continuity unexpectedly started")
        }
        Err(failure) => failure,
    };
    assert_eq!(
        failure.recovery,
        chat::Recovery::Blocked,
        "{}",
        failure.message
    );
    assert!(
        failure
            .message
            .contains("Saved conversation has invalid continuity evidence"),
        "the real preparation refusal must reach the client: {}",
        failure.message,
    );
    // Nothing later reopens it, so the client does not say "yet".
    assert!(
        failure
            .message
            .starts_with("The saved conversation could not be reopened, so"),
        "{}",
        failure.message
    );
    assert!(host.lock().unwrap().chats.is_empty());
    assert!(host.lock().unwrap().chat_spawning.is_empty());
    assert!(host.lock().unwrap().native_actor_startups.is_empty());
}

#[test]
fn missing_claude_history_repair_restores_the_same_read_only_card_without_launching() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated(
        "missing_claude_history_repair_restores_the_same_read_only_card_without_launching",
    ) else {
        return;
    };
    let provider = root.join("bin/claude");
    fs::write(
        &provider,
        "#!/bin/sh\nprintf 'unexpected launch\\n' > \"$HOME/../launches\"\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
    let (host, proof) = setup(&root, "history-repair");
    let mut source = session(&root, Provider::Claude, vec![]);
    source.proof = Some(proof.clone());
    assert!(source.is_saved_claude_history());
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let _wire = super::retained_admission_tests::HostClientWire::start_native(&host, &proof);
    let failure = match connect(&source, chat::Intent::Restore) {
        Ok(handle) => {
            let _ = handle.close();
            panic!("missing saved history unexpectedly attached")
        }
        Err(failure) => failure,
    };
    assert_eq!(
        failure.recovery,
        chat::Recovery::Retry,
        "{}",
        failure.message
    );
    assert!(!root.join("launches").exists());
    assert!(host.lock().unwrap().chats.is_empty());
    assert!(host.lock().unwrap().chat_spawning.is_empty());

    let project_key: String = source
        .launch
        .recipe
        .working_directory
        .to_str()
        .unwrap()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect();
    let transcript = root
        .join("home/.claude/projects")
        .join(project_key)
        .join(format!("{THREAD}.jsonl"));
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    let original = serde_json::json!({
        "type": "user",
        "uuid": "original-history-item",
        "parentUuid": null,
        "sessionId": THREAD,
        "message": {"role": "user", "content": "The exact saved conversation remains readable"},
    })
    .to_string()
        + "\n";
    fs::write(&transcript, &original).unwrap();
    // This remains the cold-card Restore flow. RetryStart would grant a
    // different provider-launch operation and would not prove this recovery.
    let client = connect(&source, chat::Intent::Restore).unwrap();
    client.set_visible(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = client.snapshot();
        if snapshot.exited && snapshot.read_only_reason.is_some()
            && snapshot.items.iter().any(|item| matches!(&item.content,
                chat::ItemContent::Text { text, .. } if text.contains("The exact saved conversation remains readable")))
        {
            assert_eq!(snapshot.session_id, source.launch.session_id);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the repaired cold card did not hydrate its exact saved history"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(client.session(), source);
    assert!(
        host.lock().unwrap().chats[&source.id]
            .handle()
            .is_read_only_history()
    );
    assert!(!root.join("launches").exists());
    assert_eq!(fs::read_to_string(&transcript).unwrap(), original);
    client.close().unwrap();
    assert!(host.lock().unwrap().chats.is_empty());
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn codex_endpoint_repair_retries_the_same_socket_and_thread() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated("codex_endpoint_repair_retries_the_same_socket_and_thread") else {
        return;
    };
    let provider = root.join("bin/codex");
    fs::write(
        &provider,
        include_str!("../../../../../tests/fixtures/terminal-escape-codex.py"),
    )
    .unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
    let socket = root.join("r/peer.sock");
    let address = format!("unix://{}", socket.display());
    let source = session(
        &root,
        Provider::Codex,
        vec!["--remote".into(), address.clone()],
    );
    let (host, proof) = setup(&root, "endpoint-retry");
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let _wire = super::retained_admission_tests::HostClientWire::start_native(&host, &proof);
    let failure = refused(&source);
    assert_eq!(
        failure.recovery,
        chat::Recovery::Retry,
        "{}",
        failure.message
    );
    assert!(
        failure
            .message
            .contains("Cannot join existing Codex daemon"),
        "{}",
        failure.message
    );
    assert!(
        !root.join("provider.json").exists(),
        "the failed join must not launch a server"
    );
    let _server = start_codex_peer(&root, &socket, &root.join("home/.codex"));
    let client = connect(&source, chat::Intent::RetryStart).unwrap();
    wait_for_ready(&host, &source, &client);
    let requests = fs::read_to_string(root.join("rpc-intake.jsonl")).unwrap();
    let requests: Vec<serde_json::Value> = requests
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        requests
            .iter()
            .any(|request| request["method"] == "thread/resume"
                && request["params"]["threadId"] == THREAD)
    );
    assert!(
        requests
            .iter()
            .all(|request| request["method"] != "turn/start")
    );
    client.close().unwrap();
    assert!(host.lock().unwrap().chats.is_empty());
}

#[test]
fn connect_shutdown_can_retry_but_an_exact_other_host_is_blocked() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated("connect_shutdown_can_retry_but_an_exact_other_host_is_blocked")
    else {
        return;
    };
    let (host, proof) = setup(&root, "connect-startup-policy");
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let _wire = super::retained_admission_tests::HostClientWire::start_native(&host, &proof);
    let source = session(&root, Provider::Omp, vec![]);
    let attempt = |expected| {
        ClientHandle::fixture_connect(
            std::os::unix::net::UnixStream::connect(
                crate::terminal::ipc::daemon_socket_path().unwrap(),
            )
            .unwrap(),
            source.clone(),
            chat::Intent::Start,
            expected,
        )
        .err()
        .expect("Connect must refuse before any Start")
    };
    host.lock().unwrap().set_shutting_down(true);
    let failure = attempt(None);
    assert_eq!(
        failure.recovery,
        chat::Recovery::Retry,
        "{}",
        failure.message
    );
    assert!(
        failure.message.contains("stopping or updating"),
        "{}",
        failure.message
    );
    host.lock().unwrap().set_shutting_down(false);
    let mut other = proof;
    other.host_incarnation = "different-exact-daemon".into();
    let failure = attempt(Some(other));
    assert_eq!(
        failure.recovery,
        chat::Recovery::Blocked,
        "{}",
        failure.message
    );
    assert!(
        failure
            .message
            .contains("different cagents daemon incarnation"),
        "{}",
        failure.message
    );
    assert!(host.lock().unwrap().chats.is_empty());
    assert!(host.lock().unwrap().chat_spawning.is_empty());
    assert!(host.lock().unwrap().native_actor_startups.is_empty());
}

/// The final check before a built native start is published. Each transient
/// change leaves Retry; only a lost or replaced reservation is permanent.
#[test]
fn publication_retries_transient_changes_and_blocks_a_lost_reservation() {
    use crate::model::{BootId, HostIncarnation, HostSessionId};
    let root = tempfile::tempdir().unwrap();
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("publication"),
        boot_id: BootId::new("publication"),
        host_incarnation: HostIncarnation::new("publication"),
    };
    let source = session(root.path(), Provider::Claude, vec![]);
    let mut state = HostState::new(proof.clone());
    state.register_client(1);
    state.chat_spawning.insert(source.id, source.clone());
    let refusal = |state: &HostState, proof: &HostSessionProof| {
        publication_refusal(state, &source, proof, source.id, &source, None)
    };
    let retryable = |refusal: Option<ProtocolError>, case: &str| {
        let refusal = refusal.unwrap_or_else(|| panic!("{case} must refuse publication"));
        assert_eq!(
            refusal.code,
            ProtocolErrorCode::TerminalUnavailable,
            "{case}"
        );
        refusal.retryable
    };
    assert!(
        refusal(&state, &proof).is_none(),
        "an unchanged start publishes"
    );

    state.set_shutting_down(true);
    assert!(retryable(refusal(&state, &proof), "shutdown"));
    state.set_shutting_down(false);

    let mut restarted = proof.clone();
    restarted.host_incarnation = HostIncarnation::new("publication-restarted");
    assert!(retryable(refusal(&state, &restarted), "a new daemon proof"));

    let (owner, _replacement) = chat::runtime::Handle::fixture_remote_attachment_pair();
    assert!(owner.owns_work(), "the fixture owner must hold live work");
    state.chats.insert(source.id, {
        let __exec_instance = uuid::Uuid::new_v4();
        let __session = source.clone();
        let __handle = owner;
        let __stream = crate::host::chat::presentation::ChatStream::shared(
            __handle.clone(),
            __exec_instance,
            &__session,
            Default::default(),
            Default::default(),
        );
        Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: false,
            stream: __stream,
        }
    });
    assert!(retryable(refusal(&state, &proof), "a new live owner"));
    drop(state.chats.remove(&source.id));

    let mut recipe = LaunchRecipe::shell(root.path().into()).unwrap();
    recipe.program = "/usr/bin/true".into();
    recipe.arguments.clear();
    let terminal = crate::model::TerminalSession {
        id: source.id,
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        continuity: crate::model::TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    let (worker, release) = crate::terminal::TerminalHandle::spawn_with_wedged_worker_for_test();
    state
        .finish_spawn(1, terminal, worker.clone(), true)
        .unwrap();
    state.terminal_retirements.insert(
        source.id,
        crate::host::state::Retirement::submitting(worker),
    );
    assert!(retryable(refusal(&state, &proof), "a reserved terminal"));
    state.terminal_retirements.remove(&source.id);
    assert!(
        refusal(&state, &proof).is_none(),
        "the released terminal no longer refuses"
    );

    let mut replaced = source.clone();
    replaced.launch.session_id = None;
    state.chat_spawning.insert(source.id, replaced);
    assert!(!retryable(
        refusal(&state, &proof),
        "a replaced reservation"
    ));
    state.chat_spawning.remove(&source.id);
    assert!(!retryable(refusal(&state, &proof), "a lost reservation"));
    let _ = release.send(());
}

/// An update floor the daemon cannot read is no reason to give up on a start:
/// the read can succeed later, and nothing was launched.
#[test]
fn an_unreadable_update_floor_keeps_retry_without_launching() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated("an_unreadable_update_floor_keeps_retry_without_launching") else {
        return;
    };
    let provider = root.join("bin/claude");
    fs::write(
        &provider,
        "#!/bin/sh\nprintf 'unexpected launch\\n' > \"$HOME/../launches\"\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
    // A file where the floor's directory belongs: every read fails.
    let floor = crate::instance::project_dirs()
        .unwrap()
        .data_local_dir()
        .join("daemon-upgrade/update-floor");
    fs::create_dir_all(floor.parent().unwrap()).unwrap();
    fs::write(&floor, b"not a directory").unwrap();
    assert!(crate::upgrade::floor::load().is_err());
    let source = session(&root, Provider::Claude, vec![]);
    let (host, proof) = setup(&root, "unreadable-floor");
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let _wire = super::retained_admission_tests::HostClientWire::start_native(&host, &proof);
    let failure = refused(&source);
    assert_eq!(
        failure.recovery,
        chat::Recovery::Retry,
        "{}",
        failure.message
    );
    assert!(!root.join("launches").exists());
    assert!(host.lock().unwrap().chats.is_empty());
    assert!(host.lock().unwrap().chat_spawning.is_empty());
}

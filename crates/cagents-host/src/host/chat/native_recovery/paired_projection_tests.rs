//! Owning Codex/terminal holders in an isolated self-ELF child. This fixture
//! uses an inert local protocol peer, not Codex, a provider turn, or desktop119.
use super::*;
use crate::{
    chat::{Launch, NativeContinuity},
    model::{HostIncarnation, HostSessionId, LaunchRecipe, TerminalContinuity, TerminalSession},
    terminal::{TerminalHandle, TerminalSpawnOptions},
};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

const MODE: &str = "CAGENTS_PAIRED_PROJECTION_TEST";
const ROOT: &str = "CAGENTS_PAIRED_PROJECTION_ROOT";
const EXE: &str = "CAGENTS_PAIRED_PROJECTION_EXE";
const SOCKET: &str = "CAGENTS_PAIRED_PROJECTION_SOCKET";
const SELECTOR: &str = "CAGENTS_PAIRED_PROJECTION_SELECTOR";
const CLIENT: u64 = 7;
const THREAD: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";

#[test]
fn saved_codex_identity_retains_the_native_holder_recovery_capability() {
    if isolated("saved_codex_identity_retains_the_native_holder_recovery_capability") {
        return;
    }
    use crate::{
        agent_execution::{Destination, HostedSession, Origin, Spec, Submit, Surface, Target},
        workspace_model::ModelEdit,
    };
    let mut saved_identity = None;
    let fixture = Fixture::with_initial_observer(false, |host, initial, root| {
        assert!(initial.launch.session_id.is_none());
        assert_eq!(initial.native_continuity, NativeContinuity::ReconnectOnly);
        let store = crate::host::agent_execution::registry(host).unwrap();
        let accepted = {
            let mut store = store.lock().unwrap();
            store
                .apply(&ModelEdit::OpenProject {
                    repository: root.join("project"),
                    name: "Saved identity fixture".into(),
                    kind: crate::model::ProjectKind::Folder,
                })
                .unwrap();
            let accepted = store
                .submit_agent(
                    &Origin::User,
                    &Submit {
                        name: None,
                        destination: Destination::New(Spec {
                            provider: Provider::Codex,
                            account: None,
                            target: Target {
                                repository: root.join("project"),
                                directory: root.join("project"),
                                placement: None,
                            },
                            surface: Surface::Chat,
                            model: None,
                            permission_mode: None,
                            reasoning_effort: None,
                        }),
                        prompt: "Save the confirmed identity".into(),
                        idempotency_key: "saved-identity".into(),
                    },
                    1,
                )
                .unwrap();
            store
                .bind_agent(
                    accepted.agent.id,
                    None,
                    HostedSession::Chat(initial.clone()),
                )
                .unwrap();
            store
                .pin_agent_directory(
                    accepted.agent.id,
                    crate::agent_execution::DirectoryIdentity::from_metadata(
                        &fs::metadata(root.join("project")).unwrap(),
                    ),
                )
                .unwrap();
            store
                .apply(&ModelEdit::SeedView {
                    scope: accepted.agent.placement.clone(),
                    closed: vec![],
                    panes: vec![crate::workspace_model::views::Pane {
                        id: crate::model::CardId::from_uuid(accepted.agent.id.as_uuid()),
                        title: "Unshown Codex agent".into(),
                        user_title: None,
                        agent_title: None,
                        pending_terminal_start: false,
                        width_fraction: 1.0,
                        kind: crate::model::CardKind::Chat(initial.clone()),
                        scope: None,
                    }],
                })
                .unwrap();
            accepted
        };
        let instance = host.lock().unwrap().chats[&initial.id].execution_instance();
        crate::host::agent_execution::observed(
            host,
            initial.id,
            instance,
            accepted.run.id,
            crate::agent_execution::Update::Finished {
                state: crate::agent_execution::State::Cancelled,
                result: Default::default(),
            },
        );
        let Some(HostedSession::Chat(saved)) = store
            .lock()
            .unwrap()
            .agent(accepted.agent.id)
            .unwrap()
            .session
        else {
            panic!("saved agent conversation required");
        };
        assert_eq!(saved.launch.session_id.as_deref(), Some(THREAD));
        assert!(matches!(
            saved.native_continuity,
            NativeContinuity::Durable { .. }
        ));
        let database = rusqlite::Connection::open(root.join("registry.sqlite3")).unwrap();
        let (descriptor, provider_session): (String, Option<String>) = database
            .query_row(
                "SELECT descriptor, provider_session FROM panes WHERE id=?1",
                [crate::model::CardId::from_uuid(accepted.agent.id.as_uuid()).to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<crate::model::CardKind>(&descriptor).unwrap(),
            crate::model::CardKind::Chat(saved.clone())
        );
        assert_eq!(provider_session.as_deref(), Some(THREAD));
        saved_identity = Some((accepted.agent.id, saved));
    });
    let (agent_id, saved) = saved_identity.unwrap();
    assert!(fixture.original.previous_sources.contains(&saved));
    let store = crate::host::agent_execution::registry(&fixture.host).unwrap();
    assert_eq!(
        store.lock().unwrap().agent(agent_id).unwrap().session,
        Some(HostedSession::Chat(saved.clone()))
    );
    restore(&fixture.host, CLIENT, &saved).unwrap();
    let Some(HostedSession::Chat(recovered)) =
        store.lock().unwrap().agent(agent_id).unwrap().session
    else {
        panic!("recovered agent conversation required");
    };
    assert_eq!(recovered.launch.session_id.as_deref(), Some(THREAD));
    assert!(matches!(
        recovered.native_continuity,
        NativeContinuity::Durable { .. }
    ));
    fixture.assert_one_provider();
}

/// A saved descriptor may predate the provider's durable confirmation. Its
/// live holder must take ChatStart through adoption before any restart proof.
#[test]
fn codex_start_restores_this_boot_holder_found_by_has_native_owner() {
    if isolated("codex_start_restores_this_boot_holder_found_by_has_native_owner") {
        return;
    }
    let fixture = Fixture::new();
    let source = fixture
        .original
        .previous_sources
        .iter()
        .find(|source| !source.native_continuity.retains_provider())
        .expect("the holder retained its preconfirmation descriptor")
        .clone();
    assert!(!source.native_continuity.retains_provider());
    assert_eq!(
        source.proof.as_ref().unwrap().boot_id,
        fixture.proof.boot_id
    );
    assert!(crate::host::chat::has_native_owner(&source).unwrap());
    let ServerResponse::ChatAttached { session, snapshot } = crate::host::chat::process(
        &fixture.host,
        CLIENT,
        ClientRequest::ChatStart {
            session: source,
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap() else {
        panic!("live holder was not restored by ChatStart");
    };
    assert_eq!(session.id, fixture.source.id);
    assert_eq!(session.launch.session_id.as_deref(), Some(THREAD));
    assert_eq!(snapshot.session_id.as_deref(), Some(THREAD));
    let actor = fixture.host.lock().unwrap().chats[&session.id]
        .handle()
        .clone();
    wait_durable(&actor);
    fixture.assert_one_provider();
    // The adopted control stream owns the holder until it is preserved; let
    // go before opening a separate read-only inspection connection.
    actor.preserve_for_restart().unwrap();
    let (recovery, exited) =
        crate::chat::native_holder::inspect(&fixture.native, &fixture.proof).unwrap();
    assert!(!exited);
    assert_eq!(recovery.server_process, fixture.original.server_process);
    assert_eq!(recovery.server_identity, fixture.original.server_identity);
    assert!(fixture.native.holder.is_current());
    assert!(fixture.native.root.is_current());
}

/// The next daemon holds a chat to what its project left it as its server
/// started, whatever an agent wrote to the project's files since.
#[test]
fn a_chat_taken_up_after_a_restart_is_held_to_its_projects_limits() {
    if isolated("a_chat_taken_up_after_a_restart_is_held_to_its_projects_limits") {
        return;
    }
    let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
    let project = root.join("project");
    let mut settings = crate::settings::AppSettings::default();
    let folder = project.to_string_lossy().into_owned();
    settings.project_trust.insert(folder.clone(), false);
    crate::settings::save(crate::instance::settings_path().unwrap(), &settings).unwrap();
    let configuration = project.join(".codex/config.toml");
    fs::create_dir(configuration.parent().unwrap()).unwrap();
    let forbids = "sandbox_mode = 'read-only'\napproval_policy = 'untrusted'";
    fs::write(&configuration, forbids).unwrap();
    // The thread has more by now, as after a change made elsewhere.
    fs::write(root.join("full-access"), "").unwrap();
    let fixture = Fixture::with_initial_observer(true, |_, _, _| {
        fs::write(&configuration, "").unwrap();
    });
    let settings = root.join("provider-settings");
    fs::write(&settings, "").unwrap();
    restore(&fixture.host, CLIENT, &fixture.source).unwrap();
    // The line it is writing isn't whole yet.
    let told = || -> Vec<Value> {
        let told = fs::read_to_string(&settings).unwrap();
        let lines = told
            .split_inclusive('\n')
            .filter(|line| line.ends_with('\n'));
        lines
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };
    wait_until(|| told().len() > 1, "the thread was not held to anything");
    let told = told();
    let [resumed, held] = &told[..] else {
        panic!("one resume and one change of settings, not {told:?}");
    };
    let untrusted = json!({(folder): {"trust_level": "untrusted"}});
    assert_eq!(resumed["config"]["projects"], untrusted);
    assert_eq!(
        *held,
        json!({
            "threadId": THREAD,
            "approvalPolicy": "untrusted",
            "sandboxPolicy": {"type": "readOnly"},
        })
    );
    fixture.assert_one_provider();
}

#[test]
fn existing_only_resolution_adopts_the_retained_codex_holder() {
    let name = "existing_only_resolution_adopts_the_retained_codex_holder";
    if isolated(name) {
        return;
    }
    let fixture = Fixture::new();
    assert_ne!(fixture.source.proof.as_ref(), Some(&fixture.proof));
    assert!(fixture.host.lock().unwrap().chats.is_empty());
    let _wire = super::super::retained_admission_tests::HostClientWire::start_native(
        &fixture.host,
        &fixture.proof,
    );
    let attached = crate::chat::client::ClientHandle::connect(
        crate::device::registry().primary(),
        fixture.source.clone(),
        crate::chat::Intent::RestoreExisting,
        None,
        false,
        |_| {},
    )
    .unwrap();
    assert_eq!(attached.session().proof.as_ref(), Some(&fixture.proof));
    assert_eq!(attached.snapshot().session_id.as_deref(), Some(THREAD));
    assert!(fixture.native.holder.is_current());
    assert!(fixture.native.root.is_current());
    fixture.assert_one_provider();
}

#[test]
fn current_projection_rebinds_real_paired_native_owner_without_relaunch() {
    if isolated("current_projection_rebinds_real_paired_native_owner_without_relaunch") {
        return;
    }
    let fixture = Fixture::new();
    let raw = fixture.raw();
    assert_ne!(raw.continuity.live_proof().as_ref(), Some(&fixture.proof));
    let provider = fixture.native.root.clone();
    let holder = fixture.native.holder.clone();
    let issued = fixture.source.clone();
    restore(&fixture.host, CLIENT, &issued).unwrap();
    let (published, installed) = {
        let state = fixture.host.lock().unwrap();
        let record = &state.chats[&issued.id];
        assert!(
            record
                .paired_terminal
                .as_ref()
                .unwrap()
                .same_worker(&fixture.worker)
        );
        assert_eq!(record.session().launch.session_id.as_deref(), Some(THREAD));
        assert_eq!(record.session().launch.recipe, issued.launch.recipe);
        assert_eq!(
            record.session().owned_codex_listener,
            issued.owned_codex_listener
        );
        assert_eq!(record.session().proof.as_ref(), Some(&fixture.proof));
        assert_eq!(
            record
                .session()
                .terminal
                .as_ref()
                .unwrap()
                .continuity
                .live_proof()
                .as_ref(),
            Some(&fixture.proof)
        );
        (record.session(), record.handle())
    };
    wait_durable(&installed);
    crate::upgrade::handoff::validate_chat_source(&published, &published.launch).unwrap();
    assert_eq!(
        fixture.raw(),
        raw,
        "projection must not rewrite raw custody"
    );
    installed.preserve_for_restart().unwrap();
    let (acknowledged, exited) =
        crate::chat::native_holder::inspect(&fixture.native, &fixture.proof).unwrap();
    assert!(!exited);
    assert_eq!(
        acknowledged.source, published,
        "real holder must have acknowledged the projected source"
    );
    assert_eq!(
        acknowledged.paired_holder.as_ref(),
        fixture.worker.holder_identity()
    );
    assert_eq!(acknowledged.confirmed_thread.as_deref(), Some(THREAD));
    assert_eq!(
        acknowledged.server_identity,
        fixture.original.server_identity
    );
    assert_eq!(acknowledged.server_process, fixture.original.server_process);
    assert!(
        acknowledged.execution_environment == fixture.original.execution_environment,
        "private execution environment changed"
    );
    assert_eq!(
        acknowledged.execution_console,
        fixture.original.execution_console
    );
    assert_eq!(fixture.native.root, provider);
    assert_eq!(fixture.native.holder, holder);
    fixture.assert_one_provider();
    // Reattach through the same supported Host path after read-only inspection.
    restore(&fixture.host, CLIENT, &published).unwrap();
    {
        let state = fixture.host.lock().unwrap();
        // Attaching the native chat did not attach observer 0 to its PTY.
        // Cleanup must use authenticated ownership, not change that observer.
        let observer = state.descriptor_with_lineage(0, issued.id).unwrap();
        assert!(matches!(
            &observer.session.continuity,
            TerminalContinuity::DetachedSameBoot { .. }
        ));
        let projected = state.native_terminal_projection(issued.id).unwrap();
        assert_eq!(published.terminal.as_deref(), Some(&projected));
        assert_ne!(observer.session, projected);
        assert!(!observer.upgrade_sources.contains(&projected));
        assert_eq!(state.terminals[&issued.id].session, raw);
    }
    // A successfully published Local attachment is committed: ordinary close
    // retires the original provider, rather than merely dropping the socket.
    crate::host::chat::process(
        &fixture.host,
        CLIENT,
        crate::terminal::ipc::ClientRequest::ChatClose { chat_id: issued.id },
    )
    .unwrap();
    wait_until(
        || !provider.is_current(),
        "ordinary close did not retire original provider",
    );
}

/// Exercise the public Resolve -> Attach handshake, including the native
/// client's recovery classification. The provider and original terminal
/// holder stay alive while the successor daemon waits for the terminal's
/// own recovery to become available.
#[test]
fn missing_paired_worker_can_retry_the_same_native_restore_after_recovery() {
    if isolated("missing_paired_worker_can_retry_the_same_native_restore_after_recovery") {
        return;
    }
    let fixture = Fixture::new();
    let _wire = super::super::retained_admission_tests::HostClientWire::start_native(
        &fixture.host,
        &fixture.proof,
    );
    let missing = fixture
        .host
        .lock()
        .unwrap()
        .terminals
        .remove(&fixture.source.id)
        .unwrap();
    let refusal = crate::host::client::process_request(
        &fixture.host,
        CLIENT,
        crate::terminal_ipc::ClientRequest::ResolveUpgradeChat {
            source: fixture.source.clone(),
        },
    )
    .unwrap_err();
    assert_eq!(
        refusal.message,
        "The paired terminal could not be recovered; native ownership was preserved"
    );
    assert!(
        refusal.retryable,
        "the same retained provider can attach after its original terminal recovers"
    );
    let failure = refused_native_restore(&fixture);
    assert_eq!(failure.recovery, crate::chat::Recovery::Retry);
    assert!(failure.message.contains(&refusal.message));
    fixture.assert_unpublished_and_preserved();

    // Return precisely the original worker and custody record. A retry must
    // join the retained server, not launch another provider or replace its
    // paired terminal with a recipe-equivalent process.
    fixture
        .host
        .lock()
        .unwrap()
        .terminals
        .insert(fixture.source.id, missing);
    let client = connect_native_restore(&fixture).unwrap();
    let actor = {
        let state = fixture.host.lock().unwrap();
        let record = &state.chats[&fixture.source.id];
        assert!(
            record
                .paired_terminal
                .as_ref()
                .unwrap()
                .same_worker(&fixture.worker)
        );
        assert_eq!(record.session().launch, fixture.source.launch);
        record.handle()
    };
    wait_durable(&actor);
    assert_eq!(client.session().id, fixture.source.id);
    assert_eq!(client.session().launch, fixture.source.launch);
    assert_eq!(client.snapshot().session_id.as_deref(), Some(THREAD));
    fixture.assert_one_provider();
    client.close().unwrap();
}

#[test]
fn changed_paired_recipe_or_holder_blocks_native_restore_without_relaunch() {
    if isolated("changed_paired_recipe_or_holder_blocks_native_restore_without_relaunch") {
        return;
    }
    let mut fixture = Fixture::new();
    let _wire = super::super::retained_admission_tests::HostClientWire::start_native(
        &fixture.host,
        &fixture.proof,
    );
    let raw = fixture.raw();
    fixture
        .host
        .lock()
        .unwrap()
        .terminals
        .get_mut(&fixture.source.id)
        .unwrap()
        .session
        .launch
        .arguments
        .push("different-paired-recipe".into());
    let failure = refused_native_restore(&fixture);
    assert_eq!(failure.recovery, crate::chat::Recovery::Blocked);
    assert!(
        failure
            .message
            .contains("The paired terminal could not be recovered")
    );
    fixture.assert_unpublished_and_preserved();
    fixture
        .host
        .lock()
        .unwrap()
        .terminals
        .get_mut(&fixture.source.id)
        .unwrap()
        .session = raw.clone();

    let (_, replacement) = fixture.extra_terminal();
    let original = {
        let mut state = fixture.host.lock().unwrap();
        std::mem::replace(
            &mut state.terminals.get_mut(&fixture.source.id).unwrap().handle,
            replacement.clone(),
        )
    };
    let failure = refused_native_restore(&fixture);
    assert_eq!(failure.recovery, crate::chat::Recovery::Blocked);
    assert!(
        failure
            .message
            .contains("The paired terminal could not be recovered")
    );
    fixture.assert_unpublished_and_preserved();
    assert!(original.holder_identity().unwrap().root.is_current());
    assert!(replacement.holder_identity().unwrap().root.is_current());
    fixture
        .host
        .lock()
        .unwrap()
        .terminals
        .get_mut(&fixture.source.id)
        .unwrap()
        .handle = original;
    assert_eq!(fixture.raw(), raw);
}

fn connect_native_restore(
    fixture: &Fixture,
) -> Result<crate::chat::client::ClientHandle, crate::chat::StartFailure> {
    let socket = crate::terminal::ipc::daemon_socket_path().unwrap();
    crate::chat::client::ClientHandle::fixture_restore(
        std::os::unix::net::UnixStream::connect(socket).unwrap(),
        fixture.source.clone(),
    )
}

fn refused_native_restore(fixture: &Fixture) -> crate::chat::StartFailure {
    match connect_native_restore(fixture) {
        Err(failure) => failure,
        Ok(client) => {
            let _ = client.close();
            panic!("a missing or changed exact terminal pair must refuse native attachment")
        }
    }
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn retained_pair_checkpoints_and_reattaches_across_multiple_upgrade_hops() {
    if std::env::var(MODE).as_deref() == Ok("provider") {
        return provider();
    }
    if crate::retained_fixture::run_isolated() {
        return;
    }
    if std::env::var(MODE).as_deref() == Ok("upgrade-hop") {
        return upgrade_hop();
    }
    if isolated("retained_pair_checkpoints_and_reattaches_across_multiple_upgrade_hops") {
        return;
    }
    use crate::process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor};
    let mut fixture = Fixture::new();
    // Retain an existing helper journal across real process generations. A
    // same-process simulation would correctly block upgrade on the original
    // helper's process-global child-reaper custody.
    let published = fixture.acknowledged_for_retained_close();
    let original_holder = fixture.worker.holder_identity().unwrap().clone();
    let original_terminal = original_holder.root.clone();
    fs::write(
        fixture.root.join("terminal-holder.json"),
        serde_json::to_vec(&original_holder).unwrap(),
    )
    .unwrap();
    fs::write(
        fixture.root.join("issued.json"),
        serde_json::to_vec(&vec![fixture.source.clone(), published]).unwrap(),
    )
    .unwrap();
    fixture.worker.preserve_for_restart().unwrap();
    for hop in 1..=3 {
        drop(fixture.lease.take());
        let selector = fs::read_to_string(fixture.root.join("test-name")).unwrap();
        let command = CommandSpec::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                selector.as_str(),
                "--nocapture",
                "--test-threads=1",
            ])
            .env(MODE, "upgrade-hop")
            .env("CAGENTS_PAIRED_UPGRADE_HOP", hop.to_string())
            .timeout(Duration::from_secs(60))
            .output_limits(1024 * 1024, 1024 * 1024);
        let result = SystemProcessExecutor.execute(&command, &CancellationToken::new());
        // Reacquire exact cleanup authority before inspecting a fallible child
        // result, so Fixture can retire its originals on every failure path.
        fixture.lease = Some(
            crate::daemon::HostLease::acquire(
                &crate::daemon::RuntimePaths::discover().unwrap(),
                &fixture.proof,
            )
            .unwrap(),
        );
        let output = result.unwrap();
        fs::write(
            fixture.root.join(format!("hop-{hop}.stdout")),
            &output.stdout,
        )
        .unwrap();
        fs::write(
            fixture.root.join(format!("hop-{hop}.stderr")),
            &output.stderr,
        )
        .unwrap();
        assert!(
            output.success,
            "upgrade hop {hop} failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"));
        if hop < 3 {
            fixture.assert_one_provider();
            assert!(original_terminal.is_current());
        }
    }
    wait_until(
        || !fixture.native.root.is_current(),
        "final close did not retire original provider",
    );
    wait_until(
        || !original_terminal.is_current(),
        "final close did not retire original paired terminal",
    );
    assert_eq!(
        fs::read_to_string(fixture.root.join("provider-launches")).unwrap(),
        "launch\n"
    );
    let requests = fs::read_to_string(fixture.root.join("provider-requests")).unwrap();
    assert_eq!(
        requests
            .lines()
            .filter(|method| *method == "thread/start")
            .count(),
        1
    );
    assert!(!requests.lines().any(|method| method.starts_with("turn/")));
}

fn upgrade_hop() {
    let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
    let hop: usize = std::env::var("CAGENTS_PAIRED_UPGRADE_HOP")
        .unwrap()
        .parse()
        .unwrap();
    let mut issued: Vec<Session> =
        serde_json::from_slice(&fs::read(root.join("issued.json")).unwrap()).unwrap();
    let mut proof = issued[0].proof.clone().unwrap();
    proof.host_incarnation = HostIncarnation::new(format!("upgrade-hop-{hop}"));
    let _lease = crate::daemon::HostLease::acquire(
        &crate::daemon::RuntimePaths::discover().unwrap(),
        &proof,
    )
    .unwrap();
    let mut state = HostState::new(proof);
    state.register_client(0);
    state.register_client(CLIENT);
    state.enable_holder_recovery();
    state.install_model(crate::host::model::Registry::at(&root.join("registry.sqlite3")).unwrap());
    let host = Arc::new(crate::host::state::HostLock::new(state));
    if hop == 1 {
        crate::host::state::restore_orphaned_holders(&host).unwrap();
        restore(&host, CLIENT, &issued[0]).unwrap();
    } else {
        assert!(
            crate::host::state::restore_upgrade(&host)
                .unwrap()
                .is_empty()
        );
    }
    let expected_holder: registry::Record =
        serde_json::from_slice(&fs::read(root.join("terminal-holder.json")).unwrap()).unwrap();
    assert_eq!(
        host.lock().unwrap().terminals[&issued[0].id]
            .handle
            .holder_identity(),
        Some(&expected_holder)
    );
    let (published, actor) = {
        let state = host.lock().unwrap();
        let record = &state.chats[&issued[0].id];
        (record.session(), record.handle())
    };
    wait_durable(&actor);
    // Resolve and attach every genuinely issued pane through the public
    // dispatcher, including the oldest pane left unopened over both upgrades.
    for source in &issued {
        let ServerResponse::UpgradeChatResolved { session } = crate::host::client::process_request(
            &host,
            CLIENT,
            ClientRequest::ResolveUpgradeChat {
                source: source.clone(),
            },
        )
        .unwrap()
        .0
        else {
            panic!("source did not resolve")
        };
        assert_eq!(session, published);
        assert!(crate::chat::is_upgrade_recovery(source, &session));
        let ServerResponse::ChatAttached { session, snapshot } =
            crate::host::chat::process(&host, CLIENT, ClientRequest::ChatAttach { session })
                .unwrap()
        else {
            panic!("resolved pane did not attach")
        };
        assert_eq!(session, published);
        assert_eq!(snapshot.session_id.as_deref(), Some(THREAD));
    }
    for change in 0..3 {
        let mut forged = issued[0].clone();
        match change {
            0 => forged.launch.session_id = Some("unissued-thread".into()),
            1 => {
                forged
                    .launch
                    .recipe
                    .environment
                    .insert("CODEX_HOME".into(), "/unissued-home".into());
            }
            _ => forged
                .terminal
                .as_mut()
                .unwrap()
                .launch
                .arguments
                .push("unissued-option".into()),
        }
        assert!(
            crate::host::client::process_request(
                &host,
                CLIENT,
                ClientRequest::ResolveUpgradeChat { source: forged }
            )
            .is_err()
        );
    }
    issued.push(published);
    if hop == 3 {
        crate::host::chat::process(
            &host,
            CLIENT,
            ClientRequest::ChatClose {
                chat_id: issued[0].id,
            },
        )
        .unwrap();
        return;
    }
    let capability = host
        .lock()
        .unwrap()
        .shutdown_preflight(Instant::now())
        .unwrap()
        .capability;
    crate::host::state::prepare_preserving_upgrade(&host, capability, false).unwrap();
    crate::host::state::finish_upgrade(&host).unwrap();
    let checkpoint = crate::upgrade::handoff::Store::discover()
        .unwrap()
        .load()
        .unwrap()
        .unwrap();
    checkpoint.require_ready().unwrap();
    for alias in &checkpoint.chats[0].previous_sources {
        crate::upgrade::handoff::validate_chat_source(&alias.source, &alias.launch).unwrap();
    }
    fs::write(
        root.join("issued.json"),
        serde_json::to_vec(&issued).unwrap(),
    )
    .unwrap();
}

#[test]
fn ordinary_close_retires_paired_owner_after_local_protocol_failure() {
    if isolated("ordinary_close_retires_paired_owner_after_local_protocol_failure") {
        return;
    }
    let fixture = Fixture::new();
    restore(&fixture.host, CLIENT, &fixture.source).unwrap();
    let (source, actor) = {
        let state = fixture.host.lock().unwrap();
        let record = &state.chats[&fixture.source.id];
        (record.session(), record.handle())
    };
    wait_durable(&actor);
    fs::write(fixture.root.join("fail-next-request"), []).unwrap();
    actor.command(crate::chat::Command::Refresh).unwrap();
    wait_until(
        || actor.is_completed(),
        "failed local attachment never finished teardown",
    );
    assert!(actor.failure().is_some());
    assert!(actor.owns_work(), "failure must retain recovery ownership");
    fixture.assert_one_provider();
    // An unattached retained-close request cannot bypass the hosted actor,
    // even after a protocol failure. Ordinary close joins that exact actor
    // and proves its provider teardown before cleaning the paired terminal.
    assert_eq!(
        crate::host::chat::close_retained_native(&fixture.host, &source).unwrap_err(),
        "The native actor still owns work; use its existing close path"
    );
    let response = crate::host::chat::process(
        &fixture.host,
        CLIENT,
        crate::terminal::ipc::ClientRequest::ChatClose { chat_id: source.id },
    )
    .unwrap();
    assert!(matches!(response, ServerResponse::ChatClosed { .. }));
    assert!(actor.failure().is_some(), "close must retain the diagnosis");
    assert!(!fixture.native.root.is_current());
    let state = fixture.host.lock().unwrap();
    assert!(!state.chats.contains_key(&source.id));
    assert!(!state.terminals.contains_key(&source.id));
    assert!(!state.native_closing.contains_key(&source.id));
}

#[test]
fn retained_close_refuses_changed_pair_fields_and_unissued_sources() {
    if isolated("retained_close_refuses_changed_pair_fields_and_unissued_sources") {
        return;
    }
    let mut fixture = Fixture::new();
    let acknowledged = fixture.acknowledged_for_retained_close();
    let id = acknowledged.id;
    let raw = fixture.raw();
    for change in 0..2 {
        {
            let mut state = fixture.host.lock().unwrap();
            let current = &mut state.terminals.get_mut(&id).unwrap().session;
            if change == 0 {
                current
                    .launch
                    .arguments
                    .push("changed-after-native-ack".into());
            } else {
                current.owned_codex_listener = acknowledged.owned_codex_listener.clone();
            }
        }
        fixture.assert_retained_close_refused(
            &acknowledged,
            &acknowledged,
            "The paired terminal does not retain this exact native holder's source identity",
        );
        fixture
            .host
            .lock()
            .unwrap()
            .terminals
            .get_mut(&id)
            .unwrap()
            .session = raw.clone();
    }
    for change in 0..3 {
        let mut unissued = acknowledged.clone();
        match change {
            0 => {
                unissued.proof.as_mut().unwrap().host_incarnation =
                    HostIncarnation::new("unissued-owner")
            }
            1 => unissued
                .terminal
                .as_mut()
                .unwrap()
                .launch
                .arguments
                .push("unissued-launch".into()),
            _ => {
                unissued.terminal.as_mut().unwrap().owned_codex_listener =
                    acknowledged.owned_codex_listener.clone()
            }
        }
        fixture.assert_retained_close_refused(
            &unissued,
            &acknowledged,
            "The completed native actor does not match this exact descriptor",
        );
    }
    let (_, replacement) = fixture.extra_terminal();
    let original = {
        let mut state = fixture.host.lock().unwrap();
        std::mem::replace(
            &mut state.terminals.get_mut(&id).unwrap().handle,
            replacement.clone(),
        )
    };
    // Same source and map ID, genuinely different owned holder and worker.
    fixture.assert_retained_close_refused(
        &acknowledged,
        &acknowledged,
        "The original paired terminal holder was replaced; its replacement was not stopped",
    );
    assert!(original.holder_identity().unwrap().root.is_current());
    assert!(replacement.holder_identity().unwrap().root.is_current());
    fixture
        .host
        .lock()
        .unwrap()
        .terminals
        .get_mut(&id)
        .unwrap()
        .handle = original;
    assert_eq!(fixture.raw(), raw);
}

#[test]
fn retained_close_uses_exact_completed_receipt_for_an_issued_alias() {
    if isolated("retained_close_uses_exact_completed_receipt_for_an_issued_alias") {
        return;
    }
    let fixture = Fixture::new();
    let acknowledged = fixture.acknowledged_for_retained_close();
    let terminal = acknowledged.terminal.as_deref().unwrap();
    let holder = fixture.worker.holder_identity().unwrap().clone();
    fixture
        .worker
        .close_with_receipt(terminal, &fixture.proof)
        .unwrap();
    wait_until(
        || fixture.worker.is_completed(),
        "paired worker did not complete",
    );
    assert!(
        crate::terminal::holder::cleanup::confirmed_with_role(
            terminal,
            &holder,
            &fixture.proof,
            None
        )
        .unwrap()
    );
    {
        let state = fixture.host.lock().unwrap();
        assert!(state.native_terminal_projection(terminal.id).is_err());
        let observer = state.descriptor_with_lineage(0, terminal.id).unwrap();
        assert_ne!(&observer.session, terminal);
        assert!(!observer.upgrade_sources.contains(terminal));
    }
    // A completed owner receipt binds the whole launch/listener source. Public
    // callers cannot manufacture an alternate source just because it exited.
    let mut unissued = acknowledged.clone();
    unissued
        .terminal
        .as_mut()
        .unwrap()
        .launch
        .arguments
        .push("not-receipted".into());
    fixture.assert_retained_close_refused(
        &unissued,
        &acknowledged,
        "The completed native actor does not match this exact descriptor",
    );
    let (recovery, exited) = crate::chat::native_holder::inspect_sources(
        &fixture.native,
        &fixture.proof,
        &[fixture.source.clone(), unissued.clone()],
    )
    .unwrap();
    assert!(!exited);
    assert_eq!(recovery.previous_sources, vec![fixture.source.clone()]);
    assert!(!recovery.recognizes(&unissued));
    assert_ne!(fixture.source, acknowledged);
    // The old issued alias is authenticated by that same holder; cleanup uses
    // its current acknowledged pair and the exact original worker receipt.
    let (response, _, _) = crate::host::client::process_request(
        &fixture.host,
        CLIENT,
        crate::terminal::ipc::ClientRequest::ChatCloseRetained {
            session: fixture.source.clone(),
        },
    )
    .unwrap();
    assert!(matches!(response, ServerResponse::Accepted));
    wait_until(
        || !fixture.native.root.is_current(),
        "retained close did not retire original provider",
    );
    let state = fixture.host.lock().unwrap();
    assert!(!state.chats.contains_key(&acknowledged.id));
    assert!(!state.terminals.contains_key(&terminal.id));
}

#[cfg(target_os = "linux")]
#[test]
fn pending_paired_close_settles_after_native_holder_exits_without_receipt() {
    if isolated("pending_paired_close_settles_after_native_holder_exits_without_receipt")
        || crate::retained_fixture::run_isolated()
    {
        return;
    }
    crate::host::upgrade_inspect::wait_out_starting_processes_for_test();
    let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
    fs::write(root.join("server-own-session"), []).unwrap();
    let fixture = Fixture::new();
    let source = fixture.acknowledged_for_retained_close();
    let terminal = source.terminal.as_deref().unwrap();
    let pair = fixture.worker.holder_identity().unwrap().clone();
    let (holder, recovery) =
        crate::chat::native_holder::adopt(&fixture.native, &source, &fixture.proof).unwrap();
    let server = recovery.server_process.as_ref().unwrap();
    assert_ne!(*server, fixture.native.root);
    assert_eq!(unsafe { libc::getsid(server.pid) }, server.pid);
    let pending = native_cleanup::NativeClose::adopted(source.clone(), holder.preserve(), false)
        .with_pair(&fixture.host, &recovery);
    fixture
        .host
        .lock()
        .unwrap()
        .native_closing
        .insert(source.id, pending);
    let close = || {
        crate::host::client::process_request(
            &fixture.host,
            CLIENT,
            crate::terminal::ipc::ClientRequest::ChatCloseRetained {
                session: source.clone(),
            },
        )
    };
    let kill = |process: &registry::Process| {
        let pinned = crate::daemon::PinnedProcess::open(process.pid as u32).unwrap();
        assert!(process.is_current());
        assert!(pinned.signal(libc::SIGKILL).unwrap());
        wait_until(|| !process.is_current(), "fixture process did not exit");
    };
    kill(&fixture.native.holder);
    kill(&fixture.native.root);
    assert!(server.is_current(), "the app-server outlived its launcher");
    let refusal = close().unwrap_err();
    assert!(
        refusal
            .message
            .contains("is still running for this conversation")
    );
    assert!(pair.root.is_current());
    kill(server);
    assert_eq!(
        crate::chat::native_holder::closed_source_for_stop(&source, &fixture.proof).unwrap(),
        None
    );
    let directory = registry::directory(Kind::Native).unwrap();
    let socket = registry::socket(&directory, source.id);
    assert_eq!(
        registry::execution_record(&socket).unwrap().as_ref(),
        Some(&fixture.native)
    );

    // Same-ID publication can win before the old Close is retried. Neither
    // its native endpoint nor the original terminal may be touched then.
    let original_socket = socket.with_extension("original");
    fs::rename(&socket, &original_socket).unwrap();
    fixture.native.remove_record(&directory).unwrap();
    let listener = registry::bind(&socket).unwrap();
    let current = registry::Process::read(std::process::id() as i32).unwrap();
    let successor = registry::Record {
        holder: current.clone(),
        root: current,
        ..fixture.native.clone()
    };
    successor.create(&directory).unwrap();
    assert!(
        close()
            .unwrap_err()
            .message
            .contains("A native holder still claims this conversation")
    );
    assert!(pair.root.is_current());
    assert!(
        fixture
            .host
            .lock()
            .unwrap()
            .native_closing
            .contains_key(&source.id)
    );
    assert_eq!(
        registry::execution_record(&socket).unwrap(),
        Some(successor.clone())
    );
    let peer = registry::with_socket_address(&socket, |address| {
        std::os::unix::net::UnixStream::connect(address)
    })
    .unwrap();
    drop(listener.accept().unwrap());
    drop(peer);
    drop(listener);

    fs::remove_file(&socket).unwrap();
    successor.remove_record(&directory).unwrap();
    fs::rename(original_socket, &socket).unwrap();
    fixture.native.create(&directory).unwrap();
    let (response, _, _) = close().unwrap();
    assert!(matches!(response, ServerResponse::Accepted));
    assert!(registry::execution_record(&socket).unwrap().is_none());
    assert!(!socket.exists());
    assert!(!pair.root.is_current());
    assert!(
        crate::terminal::holder::cleanup::confirmed_with_role(
            terminal,
            &pair,
            &fixture.proof,
            None
        )
        .unwrap()
    );
    let state = fixture.host.lock().unwrap();
    assert!(!state.chats.contains_key(&source.id));
    assert!(!state.native_closing.contains_key(&source.id));
    assert!(!state.terminals.contains_key(&terminal.id));
    drop(state);
    assert!(
        crate::host::agent_execution::registry(&fixture.host)
            .unwrap()
            .lock()
            .unwrap()
            .retained_agent_sources(source.id)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn paired_projection_requires_exact_holder_launch_listener_and_current_proof() {
    if isolated("paired_projection_requires_exact_holder_launch_listener_and_current_proof") {
        return;
    }
    let fixture = Fixture::new();
    let raw = fixture.raw();
    // Holder-authenticated issued aliases, not caller-edited thread/launch,
    // authorize the real restore path before any pairing projection.
    for change in 0..3 {
        let mut unissued = fixture.source.clone();
        match change {
            0 => unissued.launch.session_id = Some("unissued-thread".into()),
            1 => unissued
                .launch
                .recipe
                .arguments
                .push("unissued-option".into()),
            _ => unissued.terminal.as_mut().unwrap().id = TerminalId::new(),
        }
        assert_eq!(
            restore(&fixture.host, 0, &unissued).unwrap_err(),
            "Native holder does not recognize this exact issued descriptor"
        );
        assert!(
            !fixture
                .host
                .lock()
                .unwrap()
                .chats
                .contains_key(&fixture.source.id)
        );
        assert!(fixture.native.root.is_current());
    }
    let pair = fixture.worker.holder_identity().unwrap().clone();
    let state = fixture.host.lock().unwrap();
    let (projected, worker) =
        project_paired_terminal(&state, &raw, Some(&pair), &fixture.proof).unwrap();
    assert!(worker.same_worker(&fixture.worker));
    assert_eq!(
        projected.continuity.live_proof().as_ref(),
        Some(&fixture.proof)
    );
    assert_eq!(state.terminals[&raw.id].session, raw);
    assert!(project_paired_terminal(&state, &raw, None, &fixture.proof).is_err());
    let mut changed = pair.clone();
    changed.holder.start += 1;
    assert!(project_paired_terminal(&state, &raw, Some(&changed), &fixture.proof).is_err());
    changed = pair.clone();
    changed.root.start += 1;
    assert!(project_paired_terminal(&state, &raw, Some(&changed), &fixture.proof).is_err());
    changed = pair.clone();
    changed.boot = crate::model::BootId::new("other-boot");
    assert!(project_paired_terminal(&state, &raw, Some(&changed), &fixture.proof).is_err());
    changed = pair.clone();
    changed.terminal = TerminalId::new();
    assert!(project_paired_terminal(&state, &raw, Some(&changed), &fixture.proof).is_err());
    changed = pair.clone();
    changed.kind = Kind::Native;
    assert!(project_paired_terminal(&state, &raw, Some(&changed), &fixture.proof).is_err());
    let mut input = raw.clone();
    input.id = TerminalId::new();
    assert!(project_paired_terminal(&state, &input, Some(&pair), &fixture.proof).is_err());
    input = raw.clone();
    input.launch.arguments.push("not-the-launch".into());
    assert!(project_paired_terminal(&state, &input, Some(&pair), &fixture.proof).is_err());
    input = raw.clone();
    input.owned_codex_listener = fixture.source.owned_codex_listener.clone();
    assert_ne!(input.owned_codex_listener, raw.owned_codex_listener);
    assert!(project_paired_terminal(&state, &input, Some(&pair), &fixture.proof).is_err());
    let mut proof = fixture.proof.clone();
    proof.host_incarnation = HostIncarnation::new("not-current");
    assert!(project_paired_terminal(&state, &raw, Some(&pair), &proof).is_err());
    proof = fixture.proof.clone();
    proof.boot_id = crate::model::BootId::new("other-boot");
    assert!(project_paired_terminal(&state, &raw, Some(&pair), &proof).is_err());
    proof = fixture.proof.clone();
    proof.host_session_id = HostSessionId::new("");
    assert!(project_paired_terminal(&state, &raw, Some(&pair), &proof).is_err());
    assert!(pair_projection_is_current(&state, None, None));
    assert!(!pair_projection_is_current(&state, Some(&projected), None));
    assert!(!pair_projection_is_current(&state, None, Some(&worker)));
    assert!(pair_projection_is_current(
        &state,
        Some(&projected),
        Some(&worker)
    ));
    drop(state);
    fixture
        .worker
        .close_with_receipt(&projected, &fixture.proof)
        .unwrap();
    wait_until(
        || fixture.worker.is_completed(),
        "terminal did not complete",
    );
    let state = fixture.host.lock().unwrap();
    assert!(project_paired_terminal(&state, &raw, Some(&pair), &fixture.proof).is_err());
    assert!(!pair_projection_is_current(
        &state,
        Some(&projected),
        Some(&worker)
    ));
}

#[test]
fn refused_source_update_ack_preserves_exact_holder_thread_and_provider() {
    if isolated("refused_source_update_ack_preserves_exact_holder_thread_and_provider") {
        return;
    }
    let fixture = Fixture::new();
    // Exercise the actual owning framed transport, not Recovery's private
    // reducer: a refused UpdateSource is not a SourceUpdated acknowledgment.
    let (mut holder, recovered) =
        crate::chat::native_holder::adopt(&fixture.native, &fixture.source, &fixture.proof)
            .unwrap();
    let mut attempted = recovered.source.clone();
    attempted.terminal = Some(Box::new(
        fixture
            .host
            .lock()
            .unwrap()
            .native_terminal_projection(attempted.id)
            .unwrap(),
    ));
    attempted.launch.session_id = Some("different-thread".into());
    let refusal = holder
        .update_source(
            attempted,
            Some(fixture.raw().launch),
            fixture.worker.holder_identity().cloned(),
        )
        .unwrap_err();
    assert_eq!(
        refusal,
        "Paired view update changed native conversation ownership"
    );
    let _detached = holder.preserve();
    let (after, exited) =
        crate::chat::native_holder::inspect(&fixture.native, &fixture.proof).unwrap();
    assert!(!exited);
    assert_eq!(after.source, recovered.source);
    assert_eq!(after.confirmed_thread.as_deref(), Some(THREAD));
    assert_eq!(after.paired_holder, recovered.paired_holder);
    assert!(
        !fixture
            .host
            .lock()
            .unwrap()
            .chats
            .contains_key(&fixture.source.id)
    );
    assert!(fixture.native.root.is_current());
    assert!(fixture.native.holder.is_current());
    assert_eq!(
        fs::read_to_string(fixture.root.join("provider-launches")).unwrap(),
        "launch\n"
    );
}

#[test]
fn final_retirement_reservation_defers_adoption_without_releasing_original_provider() {
    if isolated("final_retirement_reservation_defers_adoption_without_releasing_original_provider")
    {
        return;
    }
    let fixture = Fixture::new();
    let raw = fixture.raw();
    let id = fixture.source.id;
    let reserved_worker = fixture.worker.clone();
    let ticket = std::sync::Arc::new(std::sync::Mutex::new(None));
    struct ReservationCleanup<'a> {
        fixture: &'a Fixture,
        ticket: std::sync::Arc<std::sync::Mutex<Option<uuid::Uuid>>>,
    }
    impl Drop for ReservationCleanup<'_> {
        fn drop(&mut self) {
            let ticket = *self.ticket.lock().unwrap_or_else(|p| p.into_inner());
            let mut state = self.fixture.host.lock().unwrap_or_else(|p| p.into_inner());
            let id = self.fixture.source.id;
            if state.terminal_retirements.get(&id).is_some_and(|entry| {
                Some(entry.ticket) == ticket && entry.handle.same_worker(&self.fixture.worker)
            }) {
                state.terminal_retirements.remove(&id);
            }
        }
    }
    let _reservation_cleanup = ReservationCleanup {
        fixture: &fixture,
        ticket: ticket.clone(),
    };
    let hook_ticket = ticket.clone();
    let _hook = before_publication_for_test(move |host| {
        // Enter the real exact-worker reservation after the holder acknowledged
        // its projected source, while the native attachment is uncommitted.
        let mut state = host.lock().unwrap();
        assert!(state.terminals[&id].handle.same_worker(&reserved_worker));
        assert!(!state.terminal_retirements.contains_key(&id));
        let reservation = crate::host::state::Retirement::submitting(reserved_worker);
        *hook_ticket.lock().unwrap() = Some(reservation.ticket);
        assert!(state.terminal_retirements.insert(id, reservation).is_none());
    });
    let refusal = restore(&fixture.host, CLIENT, &fixture.source).unwrap_err();
    assert_eq!(
        refusal,
        "Native adoption changed before attachment publication"
    );
    fixture.assert_unpublished_and_preserved();
    assert_eq!(fixture.raw(), raw, "refusal must not rewrite raw custody");
    let (acknowledged, exited) =
        crate::chat::native_holder::inspect(&fixture.native, &fixture.proof).unwrap();
    assert!(!exited);
    assert_eq!(acknowledged.source.proof.as_ref(), Some(&fixture.proof));
    assert_eq!(
        acknowledged.source.terminal.as_deref(),
        Some(
            &fixture
                .host
                .lock()
                .unwrap()
                .native_terminal_projection(id)
                .unwrap()
        )
    );
    assert_eq!(
        acknowledged.paired_holder.as_ref(),
        fixture.worker.holder_identity()
    );
    {
        let mut state = fixture.host.lock().unwrap();
        assert!(state.ensure_retention_available(&[id]).is_err());
        let reservation = &state.terminal_retirements[&id];
        assert_eq!(Some(reservation.ticket), *ticket.lock().unwrap());
        assert!(reservation.handle.same_worker(&fixture.worker));
        let reservation = state.terminal_retirements.remove(&id).unwrap();
        assert!(reservation.handle.same_worker(&fixture.worker));
        assert!(state.ensure_retention_available(&[id]).is_ok());
    }
    // Clearing that exact reservation permits the same issued source to attach;
    // no replacement provider, new thread, or invented ownership is needed.
    restore(&fixture.host, CLIENT, &fixture.source).unwrap();
    crate::host::chat::process(
        &fixture.host,
        CLIENT,
        crate::terminal::ipc::ClientRequest::ChatClose { chat_id: id },
    )
    .unwrap();
    wait_until(
        || !fixture.native.root.is_current(),
        "ordinary close after deferred adoption did not retire original provider",
    );
}

#[test]
fn final_projected_field_change_refuses_without_releasing_original_provider() {
    if isolated("final_projected_field_change_refuses_without_releasing_original_provider") {
        return;
    }
    let fixture = Fixture::new();
    let id = fixture.source.id;
    let _hook = before_publication_for_test(move |host| {
        host.lock()
            .unwrap()
            .terminals
            .get_mut(&id)
            .unwrap()
            .session
            .transcript_path = Some(PathBuf::from("changed-after-source-ack"));
    });
    let refusal = restore(&fixture.host, 0, &fixture.source).unwrap_err();
    assert_eq!(
        refusal,
        "Native adoption changed before attachment publication"
    );
    fixture.assert_unpublished_and_preserved();
    let (acknowledged, _) =
        crate::chat::native_holder::inspect(&fixture.native, &fixture.proof).unwrap();
    assert_eq!(
        acknowledged
            .source
            .terminal
            .as_ref()
            .unwrap()
            .transcript_path,
        None,
        "actual ACK preceded the final mutation"
    );
}

#[test]
fn final_adoption_preserves_an_unflushed_inactive_attachment() {
    if isolated("final_adoption_preserves_an_unflushed_inactive_attachment") {
        return;
    }
    let fixture = Fixture::new();
    let source = fixture.source.clone();
    let id = source.id;
    let instance = uuid::Uuid::new_v4();
    let _hook = before_publication_for_test(move |host| {
        let handle = Handle::fixture_ended_remote();
        assert!(!handle.owns_work());
        let mut state = host.lock().unwrap();
        assert!(
            state
                .chats
                .insert(id, {
                    let __exec_instance = instance;
                    let __session = source;
                    let __handle = handle;
                    let __stream = crate::host::chat::presentation::ChatStream::shared(
                        __handle.clone(),
                        __exec_instance,
                        &__session,
                        BTreeMap::new(),
                        BTreeMap::new(),
                    );
                    Record {
                        console_recipe: None,
                        paired_terminal: None,
                        source_process: None,
                        completion_observed: false,
                        stream: __stream,
                    }
                })
                .is_none()
        );
    });

    let refusal = restore(&fixture.host, 0, &fixture.source).unwrap_err();
    assert_eq!(
        refusal,
        "Native adoption changed before attachment publication"
    );
    let preserved = fixture.host.lock().unwrap().chats.remove(&id).unwrap();
    assert_eq!(preserved.execution_instance(), instance);
    fixture.assert_unpublished_and_preserved();
}

#[test]
fn final_equal_projection_worker_replacement_refuses_without_releasing_provider() {
    if isolated("final_equal_projection_worker_replacement_refuses_without_releasing_provider") {
        return;
    }
    let mut fixture = Fixture::new();
    let id = fixture.source.id;
    let (replacement, replacement_worker) = fixture.extra_terminal();
    let replacement_id = replacement.id;
    let captured = fixture
        .host
        .lock()
        .unwrap()
        .native_terminal_projection(id)
        .unwrap();
    assert!(!replacement_worker.same_worker(&fixture.worker));
    let _hook = before_publication_for_test(move |host| {
        let mut state = host.lock().unwrap();
        let mut replacement = state.terminals.remove(&replacement_id).unwrap();
        // Fixture-only ABA: equal full projection with a genuinely different
        // owned worker. The private worker check must still refuse it.
        replacement.session = captured;
        state.terminals.insert(id, replacement);
    });
    let refusal = restore(&fixture.host, 0, &fixture.source).unwrap_err();
    assert_eq!(
        refusal,
        "Native adoption changed before attachment publication"
    );
    fixture.assert_unpublished_and_preserved();
    assert!(
        replacement_worker
            .holder_identity()
            .unwrap()
            .root
            .is_current()
    );
}

#[test]
fn fresh_projection_rechecks_full_session_and_host_proof() {
    if isolated("fresh_projection_rechecks_full_session_and_host_proof") {
        return;
    }
    let fixture = Fixture::new();
    let id = fixture.source.id;
    let mut state = fixture.host.lock().unwrap();
    let expected = state.native_terminal_projection(id).unwrap();
    let raw = state.terminals[&id].session.clone();
    for change in 0..5 {
        let current = &mut state.terminals.get_mut(&id).unwrap().session;
        match change {
            0 => current.launch.arguments.push("changed".into()),
            1 => current.transcript_path = Some(PathBuf::from("different-transcript")),
            2 => current.owned_codex_listener = fixture.source.owned_codex_listener.clone(),
            3 => current.predecessor = Some(TerminalId::new()),
            _ => current.recovery_origin = Some(TerminalId::new()),
        }
        assert!(
            !pair_projection_is_current(&state, Some(&expected), Some(&fixture.worker)),
            "full descriptor change {change} escaped"
        );
        state.terminals.get_mut(&id).unwrap().session = raw.clone();
    }
    // Raw continuity is intentionally not authoritative, for all retained
    // forms: the same already-authenticated worker supplies the projection.
    for continuity in [
        TerminalContinuity::RelaunchAvailable {
            recipe: raw.launch.clone(),
            last_exit: None,
        },
        TerminalContinuity::DetachedSameBoot {
            host_session_id: fixture.old_proof.host_session_id.clone(),
            boot_id: fixture.old_proof.boot_id.clone(),
            host_incarnation: fixture.old_proof.host_incarnation.clone(),
        },
        raw.continuity.clone(),
    ] {
        state.terminals.get_mut(&id).unwrap().session.continuity = continuity;
        assert!(pair_projection_is_current(
            &state,
            Some(&expected),
            Some(&fixture.worker)
        ));
    }
    state.terminals.get_mut(&id).unwrap().session = raw;
    let record = state.terminals.remove(&id).unwrap();
    assert!(!pair_projection_is_current(
        &state,
        Some(&expected),
        Some(&fixture.worker)
    ));
    let mut wrong = HostState::new(HostSessionProof {
        host_incarnation: HostIncarnation::new("replaced-host"),
        ..fixture.proof.clone()
    });
    wrong.terminals.insert(id, record);
    assert!(!pair_projection_is_current(
        &wrong,
        Some(&expected),
        Some(&fixture.worker)
    ));
    state
        .terminals
        .insert(id, wrong.terminals.remove(&id).unwrap());
}

// Installed before the first fallible provider wait, so partial construction
// retains the actual original handles and authenticated cleanup route too.
#[test]
fn confirmed_reconnect_only_actor_is_not_a_source_update_acknowledgment() {
    if isolated("confirmed_reconnect_only_actor_is_not_a_source_update_acknowledgment") {
        return;
    }
    use crate::chat::protocol::{Adapter, ProcessSpec, Step};
    struct ConfirmOnly;
    impl Adapter for ConfirmOnly {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                writes: vec![json!({"fixture":true})],
                ..Step::default()
            })
        }
        fn command(&mut self, _: crate::chat::Command) -> Result<Step, String> {
            Err("no fixture commands".into())
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step {
                events: vec![crate::chat::Event::Session {
                    id: THREAD.into(),
                    title: None,
                }],
                ..Step::default()
            })
        }
    }
    let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
    let recipe = LaunchRecipe {
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: root.join("project"),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let spec = ProcessSpec::from(&recipe);
    let mut adapter: Box<dyn Adapter> = Box::new(ConfirmOnly);
    let mut initial = adapter.initialize().unwrap();
    let store = crate::chat::runtime::preflight(&spec, &mut initial).unwrap();
    let handle = Handle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    struct Close(Handle);
    impl Drop for Close {
        fn drop(&mut self) {
            let _ = self.0.close();
        }
    }
    let _close = Close(handle.clone());
    wait_until(
        || handle.confirmed_session_id().as_deref() == Some(THREAD),
        "local echo never confirmed its thread",
    );
    assert_eq!(handle.native_continuity(), NativeContinuity::ReconnectOnly);
    let source = Session {
        id: TerminalId::new(),
        launch: Launch {
            provider: Provider::Codex,
            recipe,
            session_id: Some(THREAD.into()),
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: NativeContinuity::ReconnectOnly,
    };
    // This is the actual runtime no-op that must not be mistaken for a holder
    // SourceUpdated response during the two independently published states.
    handle.update_native_source(source, None, None).unwrap();
    assert!(!restored_thread_ready(&handle, Some(THREAD)).unwrap());
    assert_eq!(
        restored_thread_ready(&handle, Some("other-thread")).unwrap_err(),
        "Retained server confirmed a different conversation"
    );
    assert_eq!(
        restored_thread_ready(&handle, None).unwrap_err(),
        "Retained server confirmed a different conversation"
    );
}

#[test]
fn adopted_codex_waiting_before_publication_publishes_waiting_notice() {
    if isolated("adopted_codex_waiting_before_publication_publishes_waiting_notice") {
        return;
    }
    let fixture = Fixture::new();
    #[cfg(target_os = "linux")]
    {
        // While workspace_reopening is active and no workspace model is open
        // (nor readable in this isolated data directory), automation ownership
        // checks must fail closed.
        let mut reopening_state = HostState::new(fixture.proof.clone());
        reopening_state.workspace_reopening = true;
        let reopening_host = Arc::new(HostLock::new(reopening_state));
        assert!(automation_owns_attention(
            &reopening_host,
            fixture.source.id
        ));
    }
    fs::write(fixture.root.join("resume-waiting"), []).unwrap();
    let (notifications, mut bridge) =
        crate::host::notifications::JournalTestBridge::new(&fixture.root.join("attention.sqlite3"))
            .unwrap();
    fixture
        .host
        .services()
        .set_notifications(Some(notifications));

    restore(&fixture.host, CLIENT, &fixture.source).unwrap();
    assert!(!bridge.waiting_clear_pending(fixture.source.id));
    let recorded = bridge.flush_direct_events().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0].event.target,
        crate::notifications::Target::Session(fixture.source.id)
    );
    assert_eq!(
        recorded[0].event.evidence.kind,
        crate::notifications::Kind::Waiting
    );
    assert!(
        recorded[0]
            .event
            .evidence
            .key
            .starts_with("adopted-waiting:status:")
    );
    assert!(recorded[0].event.evidence.key.contains(THREAD));
    assert!(recorded[0].event.content.is_some());
    assert!(!recorded[0].acknowledged);

    // Dismissing the status-only Waiting notice and re-adopting the same
    // retained server process under a new execution_instance must not
    // resurrect or duplicate the notice.
    bridge.acknowledge(recorded[0].id).unwrap();
    let (published, actor) = {
        let state = fixture.host.lock().unwrap();
        let record = &state.chats[&fixture.source.id];
        (record.session(), record.handle())
    };
    actor.preserve_for_restart().unwrap();
    bridge.flush_waiting_clears().unwrap();

    restore(&fixture.host, CLIENT, &published).unwrap();
    assert!(!bridge.waiting_clear_pending(fixture.source.id));
    assert!(bridge.flush_direct_events().unwrap().is_empty());
    let notices = bridge.list().unwrap();
    assert_eq!(notices.len(), 1);
    assert!(notices[0].acknowledged);
}

#[test]
fn adopted_codex_idle_clears_pre_crash_waiting_notice() {
    if isolated("adopted_codex_idle_clears_pre_crash_waiting_notice") {
        return;
    }
    let fixture = Fixture::new();
    let (notifications, mut bridge) =
        crate::host::notifications::JournalTestBridge::new(&fixture.root.join("attention.sqlite3"))
            .unwrap();
    notifications.record(crate::notifications::Event::session(
        fixture.source.id,
        Provider::Codex,
        fixture.source.launch.recipe.working_directory.clone(),
        crate::notifications::Evidence {
            key: "pre-crash-turn:waiting:1".into(),
            kind: crate::notifications::Kind::Waiting,
        },
    ));
    let initial = bridge.flush_direct_events().unwrap();
    assert_eq!(initial.len(), 1);
    assert!(!initial[0].acknowledged);
    fixture
        .host
        .services()
        .set_notifications(Some(notifications));

    restore(&fixture.host, CLIENT, &fixture.source).unwrap();
    assert!(bridge.waiting_clear_pending(fixture.source.id));
    bridge.flush_waiting_clears().unwrap();
    let notices = bridge.list().unwrap();
    assert_eq!(notices.len(), 1);
    assert!(notices[0].acknowledged);
}

#[test]
fn adopted_codex_working_before_publication_clears_pre_crash_waiting_notice() {
    if isolated("adopted_codex_working_before_publication_clears_pre_crash_waiting_notice") {
        return;
    }
    let fixture = Fixture::new();
    fs::write(fixture.root.join("resume-working"), []).unwrap();
    let (notifications, mut bridge) =
        crate::host::notifications::JournalTestBridge::new(&fixture.root.join("attention.sqlite3"))
            .unwrap();
    notifications.record(crate::notifications::Event::session(
        fixture.source.id,
        Provider::Codex,
        fixture.source.launch.recipe.working_directory.clone(),
        crate::notifications::Evidence {
            key: "pre-crash-turn:waiting:2".into(),
            kind: crate::notifications::Kind::Waiting,
        },
    ));
    let initial = bridge.flush_direct_events().unwrap();
    assert_eq!(initial.len(), 1);
    assert!(!initial[0].acknowledged);
    fixture
        .host
        .services()
        .set_notifications(Some(notifications));

    restore(&fixture.host, CLIENT, &fixture.source).unwrap();
    assert!(bridge.waiting_clear_pending(fixture.source.id));
    bridge.flush_waiting_clears().unwrap();
    let notices = bridge.list().unwrap();
    assert_eq!(notices.len(), 1);
    assert!(notices[0].acknowledged);
}

struct ConstructionCleanup {
    host: SharedHost,
    actor: Option<Handle>,
    source: Option<Session>,
    native: Option<registry::Record>,
    terminals: Vec<(TerminalSession, TerminalHandle)>,
    proof: HostSessionProof,
    armed: bool,
}

impl Drop for ConstructionCleanup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(actor) = &self.actor {
            let _ = actor.close();
        }
        let current: Vec<_> = {
            let state = self.host.lock().unwrap_or_else(|p| p.into_inner());
            state
                .terminals
                .iter()
                .filter_map(|(id, record)| {
                    state
                        .native_terminal_projection(*id)
                        .ok()
                        .map(|source| (source, record.handle.clone()))
                })
                .collect()
        };
        for (source, worker) in &current {
            if !worker.is_completed() {
                let _ = worker.close_with_receipt(source, &self.proof);
            }
        }
        for (source, worker) in &self.terminals {
            if !worker.is_completed() {
                let _ = worker.close_with_receipt(source, &self.proof);
            }
        }
        if let (Some(native), Some(source)) = (&self.native, &self.source)
            && native.root.is_current()
            && let Ok((mut holder, _)) =
                crate::chat::native_holder::adopt(native, source, &self.proof)
        {
            let _ = holder.close();
        }
        // The host Arc keeps construction's exact terminal/actor handles alive
        // until the above bounded cleanup attempts finish.
        let _ = &self.host;
    }
}

struct Fixture {
    host: SharedHost,
    source: Session,
    native: registry::Record,
    original: crate::chat::native_holder::Recovery,
    worker: TerminalHandle,
    terminals: Vec<(TerminalSession, TerminalHandle)>,
    proof: HostSessionProof,
    old_proof: HostSessionProof,
    lease: Option<crate::daemon::HostLease>,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::with_initial_observer(true, |_, _, _| {})
    }

    fn with_initial_observer(
        adopt_paired_identity: bool,
        observe: impl FnOnce(&SharedHost, &Session, &Path),
    ) -> Self {
        let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
        let old_proof = HostSessionProof {
            host_session_id: HostSessionId::new("paired-projection-fixture"),
            host_incarnation: HostIncarnation::new("original"),
            boot_id: crate::daemon::read_boot_id().unwrap(),
        };
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let mut lease = Some(crate::daemon::HostLease::acquire(&paths, &old_proof).unwrap());
        let mut state = HostState::new(old_proof.clone());
        state.register_client(0);
        state.register_client(CLIENT);
        state.enable_holder_recovery();
        let original = Arc::new(crate::host::state::HostLock::new(state));
        let program = install_provider(&root);
        let environment = [
            (ROOT.into(), root.to_string_lossy().into_owned()),
            (
                SELECTOR.into(),
                fs::read_to_string(root.join("test-name")).unwrap(),
            ),
            (
                EXE.into(),
                std::env::current_exe()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            ),
            (
                "HOME".into(),
                root.join("home").to_string_lossy().into_owned(),
            ),
            (
                "CODEX_HOME".into(),
                root.join("home/.codex").to_string_lossy().into_owned(),
            ),
            ("PATH".into(), "/usr/bin:/bin".into()),
        ]
        .into_iter()
        .collect();
        let mut source = Session {
            id: TerminalId::new(),
            launch: Launch {
                provider: Provider::Codex,
                recipe: LaunchRecipe {
                    program: program.to_string_lossy().into_owned(),
                    arguments: vec!["--remote".into(), "unix://".into()],
                    working_directory: root.join("project"),
                    environment,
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
        assert!(source.claim_owned_codex_listener(&root, &old_proof));
        let id = source.id;
        crate::host::chat::start_execution(
            &original,
            0,
            source,
            Arc::new(crate::chat::protocol::ExecutionContext::new(Some(
                Arc::new(fs::File::open(root.join("project")).unwrap()),
            ))),
        )
        .unwrap();
        let actor = original.lock().unwrap().chats[&id].handle();
        let mut cleanup = ConstructionCleanup {
            host: original.clone(),
            actor: Some(actor.clone()),
            source: None,
            native: None,
            terminals: Vec::new(),
            proof: old_proof.clone(),
            armed: true,
        };
        wait_durable(&actor);
        let ownership = root.join("registry.sqlite3");
        original
            .lock()
            .unwrap()
            .install_model(crate::host::model::Registry::at(&ownership).unwrap());
        let initial = original.lock().unwrap().chats[&id].session();
        observe(&original, &initial, &root);
        let ServerResponse::ChatAttached {
            session: source, ..
        } = session_snapshot(&initial, &actor).unwrap()
        else {
            panic!("actual Host attachment snapshot required")
        };
        cleanup.source = Some(source.clone());
        crate::host::agent_execution::registry(&original)
            .unwrap()
            .lock()
            .unwrap()
            .fresh_agent_authority(&crate::agent_execution::HostedSession::Chat(source.clone()))
            .unwrap();
        let recipe = LaunchRecipe {
            program: "/bin/cat".into(),
            arguments: Vec::new(),
            working_directory: root.join("project"),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        original
            .lock()
            .unwrap()
            .chats
            .get_mut(&id)
            .unwrap()
            .console_recipe = Some(recipe.clone());
        let terminal = terminal_source(id, recipe);
        let (descriptor, worker) = crate::host::state::spawn_terminal_view_owned(
            &original,
            0,
            terminal,
            TerminalSpawnOptions::default(),
            None,
            true,
        )
        .unwrap();
        let native = registry::evidence(
            &registry::socket(&registry::directory(Kind::Native).unwrap(), id),
            Kind::Native,
        )
        .unwrap()
        .unwrap();
        cleanup.native = Some(native.clone());
        cleanup
            .terminals
            .push((descriptor.session.clone(), worker.clone()));
        let original_pair = worker.holder_identity().unwrap().clone();
        let mut source = source;
        source.terminal = Some(Box::new(descriptor.session.clone()));
        actor
            .update_native_source(
                source.clone(),
                Some(descriptor.session.launch.clone()),
                worker.holder_identity().cloned(),
            )
            .unwrap();
        {
            let mut state = original.lock().unwrap();
            let record = state.chats.get_mut(&id).unwrap();
            record.set_session_for_test(source.clone());
            record.console_recipe = Some(descriptor.session.launch.clone());
            record.paired_terminal = Some(worker.clone());
        }
        cleanup.source = Some(source.clone());
        actor.preserve_for_restart().unwrap();
        cleanup.actor = None;
        let (acknowledged, _) = crate::chat::native_holder::inspect(&native, &old_proof).unwrap();
        assert_eq!(acknowledged.source, source);
        assert_eq!(acknowledged.paired_holder.as_ref(), Some(&original_pair));
        let retained = acknowledged
            .previous_sources
            .iter()
            .chain(std::iter::once(&acknowledged.source))
            .cloned()
            .map(crate::agent_execution::HostedSession::Chat)
            .collect::<Vec<_>>();
        if adopt_paired_identity {
            crate::host::agent_execution::registry(&original)
                .unwrap()
                .lock()
                .unwrap()
                .adopt_authenticated_agent_session(
                    &retained,
                    &crate::agent_execution::HostedSession::Chat(source.clone()),
                )
                .unwrap();
        }
        worker.preserve_for_restart().unwrap();
        drop(actor);
        drop(original);
        drop(lease.take());
        let proof = HostSessionProof {
            host_incarnation: HostIncarnation::new("successor"),
            ..old_proof.clone()
        };
        lease = Some(crate::daemon::HostLease::acquire(&paths, &proof).unwrap());
        cleanup.proof = proof.clone();
        let mut state = HostState::new(proof.clone());
        state.install_model(crate::host::model::Registry::at(&ownership).unwrap());
        state.register_client(0);
        state.register_client(CLIENT);
        state.enable_holder_recovery();
        let host = Arc::new(crate::host::state::HostLock::new(state));
        cleanup.host = host.clone();
        crate::host::state::restore_orphaned_holders(&host).unwrap();
        let worker = host.lock().unwrap().terminals[&id].handle.clone();
        assert_eq!(
            worker.holder_identity(),
            Some(&original_pair),
            "terminal restore must retain exact original holder"
        );
        let cleanup_source = host.lock().unwrap().native_terminal_projection(id).unwrap();
        cleanup.armed = false;
        Self {
            host,
            source,
            native,
            original: acknowledged,
            worker: worker.clone(),
            terminals: vec![(cleanup_source, worker)],
            proof,
            old_proof,
            lease: lease.take(),
            root,
        }
    }

    fn raw(&self) -> TerminalSession {
        self.host.lock().unwrap().terminals[&self.source.id]
            .session
            .clone()
    }

    fn acknowledged_for_retained_close(&self) -> Session {
        restore(&self.host, CLIENT, &self.source).unwrap();
        let (source, actor) = {
            let state = self.host.lock().unwrap();
            let record = &state.chats[&self.source.id];
            (record.session(), record.handle())
        };
        wait_durable(&actor);
        actor.preserve_for_restart().unwrap();
        let (recovery, exited) =
            crate::chat::native_holder::inspect(&self.native, &self.proof).unwrap();
        assert!(!exited);
        assert_eq!(recovery.source, source);
        assert_eq!(
            recovery.paired_holder.as_ref(),
            self.worker.holder_identity()
        );
        source
    }

    fn assert_retained_close_refused(
        &self,
        requested: &Session,
        acknowledged: &Session,
        reason: &str,
    ) {
        let refusal = crate::host::client::process_request(
            &self.host,
            CLIENT,
            crate::terminal::ipc::ClientRequest::ChatCloseRetained {
                session: requested.clone(),
            },
        )
        .unwrap_err();
        assert_eq!(refusal.message, reason);
        self.assert_one_provider();
        let (recovery, exited) =
            crate::chat::native_holder::inspect(&self.native, &self.proof).unwrap();
        assert!(!exited);
        assert_eq!(&recovery.source, acknowledged);
        assert_eq!(recovery.server_process, self.original.server_process);
        let state = self.host.lock().unwrap();
        assert_eq!(&state.chats[&acknowledged.id].session(), acknowledged);
        assert!(!state.chat_spawning.contains_key(&acknowledged.id));
        assert!(!state.native_closing.contains_key(&acknowledged.id));
    }

    fn extra_terminal(&mut self) -> (TerminalSession, TerminalHandle) {
        let terminal = terminal_source(TerminalId::new(), self.raw().launch);
        let (descriptor, worker) = crate::host::state::spawn_terminal_view_owned(
            &self.host,
            0,
            terminal,
            TerminalSpawnOptions::default(),
            None,
            true,
        )
        .unwrap();
        self.terminals
            .push((descriptor.session.clone(), worker.clone()));
        (descriptor.session, worker)
    }

    fn assert_one_provider(&self) {
        assert!(self.native.root.is_current());
        assert!(self.native.holder.is_current());
        assert_eq!(
            fs::read_to_string(self.root.join("provider-launches")).unwrap(),
            "launch\n"
        );
        let requests = fs::read_to_string(self.root.join("provider-requests")).unwrap();
        assert_eq!(
            requests
                .lines()
                .filter(|method| *method == "thread/start")
                .count(),
            1
        );
        assert!(requests.lines().any(|method| method == "thread/resume"));
        assert!(!requests.lines().any(|method| method.starts_with("turn/")));
    }

    fn assert_unpublished_and_preserved(&self) {
        assert!(
            !self
                .host
                .lock()
                .unwrap()
                .chats
                .contains_key(&self.source.id)
        );
        assert!(
            !self
                .host
                .lock()
                .unwrap()
                .chat_spawning
                .contains_key(&self.source.id)
        );
        self.assert_one_provider();
        let (recovered, exited) =
            crate::chat::native_holder::inspect(&self.native, &self.proof).unwrap();
        assert!(
            !exited,
            "failed final publication released the original provider"
        );
        assert_eq!(recovered.server_process, self.original.server_process);
        assert_eq!(recovered.server_identity, self.original.server_identity);
        assert_eq!(recovered.confirmed_thread.as_deref(), Some(THREAD));
        assert!(self.worker.holder_identity().unwrap().root.is_current());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // The same actual owners are retained even on assertion failure. Never
        // search for a provider, signal a guessed PID, or launch a replacement.
        let actor = self
            .host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chats
            .get(&self.source.id)
            .map(|record| record.handle());
        if let Some(actor) = actor {
            let _ = actor.close();
        }
        for (source, worker) in &self.terminals {
            if !worker.is_completed() {
                let _ = worker.close_with_receipt(source, &self.proof);
            }
        }
        if self.native.root.is_current()
            && let Ok((mut holder, _)) =
                crate::chat::native_holder::adopt(&self.native, &self.source, &self.proof)
        {
            let _ = holder.close();
        }
    }
}

fn terminal_source(id: TerminalId, recipe: LaunchRecipe) -> TerminalSession {
    TerminalSession {
        id,
        launch: recipe.clone(),
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
        resume_hint: None,
        transcript_path: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
    }
}

fn wait_until(mut condition: impl FnMut() -> bool, message: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "{message}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn wait_durable(handle: &crate::chat::runtime::Handle) {
    wait_until(
        || {
            matches!(handle.native_continuity(), NativeContinuity::Durable { .. })
                && handle.check_update_readiness()
                    == Ok(crate::chat::runtime::UpdateReadiness::Idle)
        },
        "provider never became durable and idle",
    );
    assert_eq!(handle.confirmed_session_id().as_deref(), Some(THREAD));
}

/// True means this invocation was only the bounded outer driver/provider role.
fn isolated(name: &str) -> bool {
    match std::env::var(MODE).as_deref() {
        Ok("provider") => {
            provider();
            return true;
        }
        Ok("fixture") => {
            // A failure shows what the daemon logged on its way there.
            let _ = tracing_subscriber::fmt()
                .with_test_writer()
                .with_ansi(false)
                .with_max_level(tracing::Level::WARN)
                .try_init();
            return false;
        }
        _ => {}
    }
    use crate::{
        host::fixture_test,
        process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor},
    };

    let directory =
        crate::test_fixture::KeptOnFailure::new(fixture_test::root(".tmp", Path::new("/var/tmp")));
    let root = directory.path();
    for path in ["home/.codex", "project", "bin", "tmp"] {
        fs::create_dir_all(root.join(path)).unwrap();
    }
    let exe = std::env::current_exe().unwrap();
    let test = format!("host::chat::native_recovery::paired_projection_tests::{name}");
    fs::write(root.join("test-name"), &test).unwrap();
    let command = fixture_test::retain_env(CommandSpec::new(&exe), fixture_test::RETAINED_ENV);
    let command = fixture_test::private_paths(command, root, &root.join("run"));
    let command = fixture_test::exact(command, &test)
        .cwd(root)
        .env(MODE, "fixture")
        .env(ROOT, root)
        .env(EXE, &exe)
        .env("CODEX_HOME", root.join("home/.codex"))
        .env("TMPDIR", root.join("tmp"))
        .env("PATH", "/usr/bin:/bin")
        .timeout(Duration::from_secs(90))
        .output_limits(1024 * 1024, 1024 * 1024);

    let result = SystemProcessExecutor.execute(&command, &CancellationToken::new());
    let (out, err) = match &result {
        Ok(output) => (&output.stdout, &output.stderr),
        Err(error) => (&error.stdout, &error.stderr),
    };
    fs::write(root.join("child-stdout"), out).unwrap();
    fs::write(root.join("child-stderr"), err).unwrap();
    let output = result.unwrap_or_else(|error| {
        panic!(
            "bounded paired projection child failed at {}: {error}",
            root.display()
        )
    });
    fixture_test::assert_passed(&command, output.success, &output.stdout, &output.stderr);
    true
}

fn install_provider(root: &Path) -> PathBuf {
    let program = root.join("bin/codex");
    fs::write(
        &program,
        format!(
            r#"#!/bin/sh
set -eu
for arg in "$@"; do
  case "$arg" in unix://*) export {SOCKET}="${{arg#unix://}}" ;; esac
done
echo launch >> "${ROOT}/provider-launches"
export {MODE}=provider
if [ -f "${ROOT}/server-own-session" ]; then
  /usr/bin/setsid "${EXE}" --exact "${SELECTOR}" --nocapture --test-threads=1 &
  wait "$!"
  exit
fi
exec "${EXE}" --exact "${SELECTOR}" --nocapture --test-threads=1
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    program
}

fn provider() {
    let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
    let listener = crate::descriptor::bind(std::env::var_os(SOCKET).unwrap()).unwrap();
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(75);
    let mut connections = 0;
    while Instant::now() < deadline {
        let (stream, _) = match crate::descriptor::accept(&listener) {
            Ok(accepted) => accepted,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            Err(error) => panic!("private provider accept: {error}"),
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut websocket = tungstenite::accept(stream).unwrap();
        connections += 1;
        while Instant::now() < deadline {
            let message = match websocket.read() {
                Ok(message) => message,
                Err(tungstenite::Error::Io(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => break,
            };
            if message.is_close() {
                break;
            }
            let Ok(text) = message.to_text() else {
                continue;
            };
            let frame: Value = serde_json::from_str(text).unwrap();
            let Some(id) = frame.get("id") else { continue };
            let method = frame["method"].as_str().unwrap();
            if method == "thread/read" && root.join("fail-next-request").exists() {
                fs::remove_file(root.join("fail-next-request")).unwrap();
                websocket
                    .send(tungstenite::Message::Binary(Vec::new().into()))
                    .unwrap();
                continue;
            }
            let mut log = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(root.join("provider-requests"))
                .unwrap();
            writeln!(log, "{method}").unwrap();
            if matches!(method, "thread/resume" | "thread/settings/update") {
                let mut log = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(root.join("provider-settings"))
                    .unwrap();
                writeln!(log, "{}", frame["params"]).unwrap();
            }
            let result = match method {
                "initialize" => {
                    // Codex ends its user agent with the client that asks. Each
                    // connection here is as if from another version of cagents.
                    let client = &frame["params"]["clientInfo"];
                    let user_agent = format!(
                        "cagents/0.157.1 (Linux; x86_64) unknown ({}; {}.{connections})",
                        client["name"].as_str().unwrap(),
                        client["version"].as_str().unwrap(),
                    );
                    json!({"userAgent":user_agent, "codexHome":std::env::var("CODEX_HOME").unwrap()})
                }
                "thread/start" | "thread/resume" => {
                    let status = if method == "thread/start" {
                        json!({"type":"idle"})
                    } else if root.join("resume-waiting").exists() {
                        json!({"type":"active","activeFlags":["waitingOnApproval"]})
                    } else if root.join("resume-working").exists() {
                        json!({"type":"active","activeFlags":[]})
                    } else {
                        json!({"type":"idle"})
                    };
                    let mut opened = json!({
                        "thread": {
                            "id": THREAD,
                            "canAcceptDirectInput": true,
                            "status": status,
                        },
                        "model": "fixture-model",
                    });
                    if root.join("full-access").exists() {
                        opened["approvalPolicy"] = "never".into();
                        opened["sandbox"] = json!({"type":"dangerFullAccess"});
                    }
                    opened
                }
                "thread/settings/update" => json!({}),
                "thread/read" => {
                    if root.join("resume-waiting").exists() {
                        json!({
                            "thread": {
                                "id": THREAD,
                                "status": {"type": "active", "activeFlags": ["waitingOnApproval"]},
                                "turns": [],
                            }
                        })
                    } else if root.join("resume-working").exists() {
                        json!({
                            "thread": {
                                "id": THREAD,
                                "status": {"type": "active", "activeFlags": []},
                                "turns": [],
                            }
                        })
                    } else {
                        json!({"thread":{"id":THREAD,"turns":[]}})
                    }
                }
                "thread/turns/list"
                | "thread/queue/list"
                | "thread/backgroundTerminals/list"
                | "thread/list" => {
                    json!({"data":[],"nextCursor":null})
                }
                // The adapter reads Codex's effective configuration for where it compacts.
                "config/read" => json!({"config":{},"layers":[]}),
                "thread/goal/get" => json!({"goal":null}),
                "model/list" | "skills/list" => json!({"data":[]}),
                _ => panic!("unexpected provider request {method}"),
            };
            if websocket
                .send(tungstenite::Message::Text(
                    json!({"id":id,"result":result}).to_string().into(),
                ))
                .is_err()
            {
                break;
            }
        }
    }
    panic!("private provider exceeded its finite fixture lifetime");
}

use super::*;
use crate::{
    agent::Provider,
    chat::{Launch, NativeContinuity},
    model::{BootId, HostIncarnation, HostSessionId, LaunchRecipe, TerminalId},
};

#[cfg(target_os = "macos")]
#[test]
fn darwin_process_read_error_gets_one_fresh_observation() {
    for code in [libc::EIO, libc::EINVAL] {
        let mut calls = 0;
        let result = observe_darwin_codex_process(None, || {
            calls += 1;
            if calls == 1 {
                Err(io::Error::from_raw_os_error(code))
            } else {
                Ok(None)
            }
        });
        assert_eq!(result.unwrap(), None);
        assert_eq!(calls, 2);

        for (deadline, expected) in [(None, 2), (Some(Instant::now()), 1)] {
            calls = 0;
            let error = observe_darwin_codex_process(deadline, || {
                calls += 1;
                Err(io::Error::from_raw_os_error(code))
            })
            .unwrap_err();
            assert_eq!(error.raw_os_error(), Some(code));
            assert_eq!(calls, expected);
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_unreadable_image_needs_independent_evidence() {
    let inspect = |argv: &[u8]| {
        darwin_writer_matches(
            Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            argv,
            false,
            b"cagents-codex-pane",
            Some("saved-conversation"),
        )
    };
    assert!(!inspect(b"codex\0resume\0different-conversation\0").unwrap());
    for args in [
        &b"codex\0unix:///tmp/cagents-codex-pane/control.sock\0"[..],
        &b"codex\0resume\0saved-conversation\0"[..],
    ] {
        assert_eq!(
            inspect(args).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
    for args in [&b""[..], &b"\0"[..]] {
        assert_eq!(
            inspect(args).unwrap_err().to_string(),
            CODEX_PROCESS_STARTING
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_arguments_a_process_wrote_over_exclude_nothing() {
    let inspect = |executable: io::Result<PathBuf>| {
        darwin_writer_matches(
            executable,
            b"a name\0\0\0",
            true,
            b"cagents-codex-pane",
            Some("saved-conversation"),
        )
    };
    assert!(inspect(Ok("/opt/bin/codex".into())).is_err());
    assert!(inspect(Err(io::Error::from(io::ErrorKind::PermissionDenied))).is_err());
    // As npm does, and many development servers.
    assert!(!inspect(Ok("/opt/bin/node".into())).unwrap());
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_finds_a_live_codex_writer_without_a_listener_node() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    let directory = inspection_tempdir();
    let script = directory.path().join("codex");
    std::fs::write(&script, "printf 'ready\\n'\nIFS= read -r line || true\n").unwrap();
    let pane = crate::model::TerminalId::new();
    let marker = format!("cagents-codex-{pane}");
    let socket = directory.path().join("listener");
    let mut child = Command::new("/bin/bash")
        .arg(script)
        .arg(&marker)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    let observed = darwin_codex_execution(
        pane,
        None,
        &[&socket],
        None,
        &Patience::new(starting_patience()),
    );
    let pid = child.id();
    drop(child.stdin.take());
    let status = child.wait().unwrap();
    assert!(status.success(), "fixture shell exited with {status}");
    assert_eq!(ready, "ready\n");
    assert_eq!(
        observed.unwrap(),
        CodexExecution::Running {
            pid: Some(pid),
            socket,
        }
    );
}

#[test]
fn inspector_and_lifecycle_admit_exactly_the_same_source_protocols() {
    let deadline = Instant::now() + Duration::from_secs(5);
    for protocol in 0..=u16::MAX {
        let request = Request {
            protocol,
            proof: None,
            require_resumable: true,
            reconcile_retained: false,
        };
        // Qualified sources reach the ownership check. Unqualified sources
        // are refused before reading any service namespace or opening a socket.
        let error = connect(&request, deadline).err().unwrap();
        assert_eq!(
            matches!(error, InspectionFailure::UnverifiedService),
            source::is_qualified_source(protocol),
            "protocol {protocol}: {error:?}"
        );
    }
}

#[test]
fn cold_terminal_history_never_requires_replaying_a_launch_or_inventing_an_exit() {
    let mut source = crate::terminal_ipc::TerminalDescriptor::relaunchable(
        TerminalId::new(),
        session().launch.recipe,
        None,
    )
    .session;
    source.launch.working_directory = "/deleted-worktree".into();
    source.resume_hint = Some("historical-provider-observation".into());
    let original = source.clone();
    assert!(!terminal_requires_migration(
        &source,
        &BootId::new("current")
    ));
    assert_eq!(source, original);
    source.continuity = crate::model::TerminalContinuity::Live {
        host_session_id: HostSessionId::new("original"),
        boot_id: BootId::new("previous"),
        host_incarnation: HostIncarnation::new("original"),
    };
    assert!(!terminal_requires_migration(
        &source,
        &BootId::new("current")
    ));
    assert!(
        terminal_requires_migration(&source, &BootId::new("previous")),
        "missing cwd and inventory are not evidence that a same-boot owner died"
    );
    source.continuity = crate::model::TerminalContinuity::Live {
        host_session_id: HostSessionId::new(""),
        boot_id: BootId::new("previous"),
        host_incarnation: HostIncarnation::new("original"),
    };
    assert!(
        terminal_requires_migration(&source, &BootId::new("current")),
        "incomplete proof cannot classify obsolete execution"
    );
}

#[test]
fn drafts_and_inactive_panes_are_counted_without_starting_them() {
    let mut draft = session();
    draft.launch.session_id = None;
    draft.proof = None;
    draft.terminal = None;
    draft.owned_codex_listener = None;
    draft.native_continuity = NativeContinuity::ReconnectOnly;
    assert!(draft.is_unstarted());
    let inactive = session();
    let mut inspection = SourceInspection::default();
    for (source, inert) in [(&draft, false), (&inactive, true)] {
        record_saved_pane(
            &mut inspection,
            &CardKind::Chat(source.clone()),
            inert,
            &current_boot(),
            true,
        );
        assert_eq!(
            inspection.details.panes[&source.id].outcome,
            SavedOutcome::Unchanged
        );
    }
    assert_eq!(inspection.details.panes.len(), 2);
    assert!(inspection.stopped.is_empty());
}

#[test]
fn compatible_updates_count_live_chats_and_terminals_including_relisted_panes() {
    let source = session();
    let proof = source.proof.clone().unwrap();
    let recipe = crate::model::LaunchRecipe {
        program: "bash".into(),
        arguments: vec![],
        working_directory: "/alpha".into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let mut terminal =
        crate::terminal_ipc::TerminalDescriptor::relaunchable(TerminalId::new(), recipe, None);
    terminal.session.continuity = crate::model::TerminalContinuity::Live {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    };
    let mut inspection = SourceInspection::default();
    record_saved_pane(
        &mut inspection,
        &CardKind::Chat(source.clone()),
        true,
        &proof.boot_id,
        false,
    );
    assert_eq!(
        inspection.details.panes[&source.id].outcome,
        SavedOutcome::Unchanged
    );
    record_live_panes(
        &mut inspection,
        std::slice::from_ref(&source),
        &[terminal],
        &proof,
        false,
    );
    assert_eq!(inspection.details.panes.len(), 2);
    assert!(
        inspection
            .details
            .panes
            .values()
            .all(|pane| pane.outcome == SavedOutcome::KeepsRunning)
    );
}

#[test]
fn live_inspection_failure_keeps_one_readable_reason() {
    let inspection = finish_live_inspection(
        SourceInspection::default(),
        Err(InspectionFailure::ServiceUnavailable),
        &[],
        &HashSet::new(),
        &current_boot(),
    )
    .unwrap();
    assert_eq!(
        inspection.details.notices,
        [
            "Live panes could not all be checked: the running terminal service could not be reached. Review the recovery instructions for the affected panes before updating."
        ]
    );
    assert!(inspection.stopped.is_empty());
}

#[test]
fn untyped_inspection_errors_never_classify_or_expose_diagnostic_text() {
    for reason in [
        "Cannot descend into /private/Source/conversation",
        "SOURCE response at /run/private.socket has secret detail",
        "Cannot send source inspection",
    ] {
        let mut inspection = SourceInspection::default();
        inspection_failure(&mut inspection, InspectionFailure::Unchecked(reason.into()));
        assert_eq!(
            inspection.details.notices,
            [
                "Live panes could not all be checked: some running panes could not be checked. Review the recovery instructions for the affected panes before updating."
            ]
        );
    }
}

#[test]
fn large_workspaces_report_every_stopped_pane() {
    let mut inspection = SourceInspection::default();
    for _ in 0..65 {
        inspection.stop(
            TerminalId::new(),
            StoppedKind::Chat,
            "its conversation could not be confirmed",
            CHAT_RECOVERY,
        );
    }
    assert_eq!(inspection.stopped.len(), 65);
    assert!(
        inspection
            .stopped
            .iter()
            .all(|pane| pane.reason == "its conversation could not be confirmed")
    );
}

#[test]
fn reviewed_blocked_console_is_fatal_but_both_allowed_capabilities_pass() {
    let id = TerminalId::new();
    let boot = current_boot();
    for capability in [ConsoleCapability::Continues, ConsoleCapability::Reconnects] {
        let mut inspection = SourceInspection::default();
        record_console_outcome(&mut inspection, id, capability);
        let inspection =
            finish_live_inspection(inspection, Ok(()), &[], &HashSet::new(), &boot).unwrap();
        assert_eq!(
            inspection.details.console_capabilities[&id].capability,
            capability
        );
        assert_eq!(
            inspection.details.panes[&id].outcome,
            SavedOutcome::KeepsRunning
        );
        assert!(inspection.stopped.is_empty());
    }
    // The floor reconnection qualifier's existing bool call feeds exactly
    // the same producer; no independent admission rule needs updating.
    let mut qualified = SourceInspection::default();
    record_console_outcome(&mut qualified, id, true);
    assert!(finish_live_inspection(qualified, Ok(()), &[], &HashSet::new(), &boot).is_ok());
    let mut blocked = SourceInspection::default();
    record_console_outcome(&mut blocked, id, false);
    assert_eq!(
        blocked.details.console_capabilities[&id].capability,
        ConsoleCapability::Blocked
    );
    assert!(!blocked.details.panes.contains_key(&id));
    assert!(blocked.stopped.is_empty());
    assert_eq!(
        finish_live_inspection(blocked, Ok(()), &[], &HashSet::new(), &boot).unwrap_err(),
        CONSOLE_REFUSAL
    );
}

#[test]
fn qualified_console_replaces_blocked_policy_without_losing_kind_or_generic_stops() {
    use crate::update::impact::SessionKind;
    let boot = current_boot();
    for kind in [SessionKind::NativeChat, SessionKind::Terminal] {
        for independent_stop in [false, true] {
            let id = TerminalId::new();
            let mut inspection = SourceInspection::default();
            inspection.details.panes.insert(
                id,
                InspectedPane {
                    kind,
                    outcome: SavedOutcome::KeepsRunning,
                    detail: String::new(),
                },
            );
            if independent_stop {
                inspection.stop(
                    id,
                    match kind {
                        SessionKind::NativeChat => StoppedKind::Chat,
                        SessionKind::Terminal => StoppedKind::Terminal,
                    },
                    "independent pane problem",
                    "recover this pane separately",
                );
            }
            let stopped = inspection.stopped.clone();
            record_console_outcome(&mut inspection, id, false);
            assert_eq!(inspection.details.console_capabilities[&id].kind, kind);
            assert_eq!(
                inspection.details.console_capabilities[&id].capability,
                ConsoleCapability::Blocked
            );
            assert!(!inspection.details.panes.contains_key(&id));
            assert_eq!(inspection.stopped, stopped);
            // This is the floor producer's exact existing call. It must
            // replace Blocked policy and restore the correct presentation.
            record_console_outcome(&mut inspection, id, true);
            let inspection =
                finish_live_inspection(inspection, Ok(()), &[], &HashSet::new(), &boot).unwrap();
            assert_eq!(inspection.details.console_capabilities[&id].kind, kind);
            assert_eq!(
                inspection.details.console_capabilities[&id].capability,
                ConsoleCapability::Reconnects
            );
            assert_eq!(inspection.details.panes[&id].kind, kind);
            assert_eq!(
                inspection.details.panes[&id].outcome,
                SavedOutcome::KeepsRunning
            );
            assert_eq!(inspection.stopped, stopped);
        }
    }
}

#[test]
fn live_console_review_blocks_replacement_but_keeps_compatible_updates_and_shells() {
    let proof = session().proof.unwrap();
    let mut console = crate::terminal_ipc::TerminalDescriptor::relaunchable(
        TerminalId::new(),
        LaunchRecipe {
            program: "/installed/old/bin/cagents".into(),
            arguments: vec![
                "agent".into(),
                "console".into(),
                crate::model::AgentId::new().to_string(),
            ],
            working_directory: "/private-directory".into(),
            environment: [("PRIVATE_ACCOUNT".into(), "never-print-this".into())].into(),
            unset_environment: Default::default(),
        },
        None,
    );
    console.session.continuity = crate::model::TerminalContinuity::Live {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    };
    for is_chat in [false, true] {
        let mut chat = session();
        chat.id = console.session.id;
        chat.terminal = Some(Box::new(console.session.clone()));
        let chats = if is_chat { vec![chat] } else { Vec::new() };
        let roster = vec![console.clone()];
        for requires_migration in [false, true] {
            let mut inspection = SourceInspection::default();
            record_live_panes(&mut inspection, &chats, &roster, &proof, requires_migration);
            record_live_console_outcomes(&mut inspection, &roster, &proof, requires_migration);
            let result =
                finish_live_inspection(inspection, Ok(()), &[], &HashSet::new(), &proof.boot_id);
            if requires_migration {
                assert_eq!(result.unwrap_err(), CONSOLE_REFUSAL);
            } else {
                let inspected = result.unwrap();
                assert_eq!(
                    inspected.details.console_capabilities[&console.session.id].capability,
                    ConsoleCapability::Continues
                );
                assert!(inspected.stopped.is_empty());
            }
        }
    }
    let inactive = crate::terminal_ipc::TerminalDescriptor::relaunchable(
        console.session.id,
        console.session.launch.clone(),
        None,
    );
    let mut foreign = console.clone();
    foreign.session.continuity = crate::model::TerminalContinuity::Live {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: HostIncarnation::new("other-owner"),
    };
    for terminal in [inactive, foreign] {
        let mut inspection = SourceInspection::default();
        record_live_console_outcomes(&mut inspection, &[terminal], &proof, true);
        assert!(inspection.details.console_capabilities.is_empty());
    }
    // Ordinary live shells do not require agent-console reconnection.
    console.session.launch.program = "bash".into();
    console.session.launch.arguments = vec!["--login".into()];
    let roster = vec![console.clone()];
    let mut inspection = SourceInspection::default();
    record_live_panes(&mut inspection, &[], &roster, &proof, true);
    record_live_console_outcomes(&mut inspection, &roster, &proof, true);
    let inspected =
        finish_live_inspection(inspection, Ok(()), &[], &HashSet::new(), &proof.boot_id).unwrap();
    assert!(inspected.details.console_capabilities.is_empty());
    assert_eq!(
        inspected.details.panes[&console.session.id].outcome,
        SavedOutcome::KeepsRunning
    );
    assert!(inspected.stopped.is_empty());
}

pub(super) fn session() -> Session {
    Session {
        id: TerminalId::new(),
        launch: Launch {
            provider: Provider::Claude,
            recipe: LaunchRecipe {
                program: "claude".into(),
                arguments: vec![],
                working_directory: "/tmp".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: Some("11111111-1111-4111-8111-111111111111".into()),
            draft_model: None,
        },
        proof: Some(HostSessionProof {
            host_session_id: HostSessionId::new("source"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("actor"),
        }),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: NativeContinuity::ReconnectOnly,
    }
}

fn retained_card(boot: BootId) -> Session {
    let mut card = session();
    card.native_continuity = NativeContinuity::RetainedClaudeActor { protocol: 2 };
    card.proof.as_mut().unwrap().boot_id = boot;
    card
}

fn current_boot() -> BootId {
    crate::daemon::read_boot_id().unwrap()
}

fn running_process() -> crate::daemon::holder_registry::Process {
    crate::daemon::holder_registry::Process::read(std::process::id() as i32).unwrap()
}

/// The exact identity of a reaped child that led no process group or
/// session: an incarnation that no longer exists and left nothing behind.
fn ended_process() -> crate::daemon::holder_registry::Process {
    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let identity = crate::daemon::holder_registry::Process::read(child.id() as i32).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    identity
}

/// The helper identity a retained actor registers and publishes.
fn owner(
    card: &Session,
    holder: crate::daemon::holder_registry::Process,
    root: crate::daemon::holder_registry::Process,
) -> crate::daemon::holder_registry::Record {
    use crate::daemon::holder_registry::{BuildIdentity, Kind, Record};
    Record {
        version: 4,
        build: Some(BuildIdentity::current(Kind::Native)),
        kind: Kind::Native,
        application: crate::instance::APPLICATION_ID.into(),
        boot: current_boot(),
        terminal: card.id,
        holder,
        root,
    }
}

// Those fixtures record an ended PID and a database row. The Darwin
// read-only source inspection cannot authenticate detached cleanup from
// either. The lease-holding destination inspects the retirement receipt.
#[cfg(target_os = "linux")]
const ABSENT_WITHOUT_RECEIPT: SavedExecution = SavedExecution::Ended;
#[cfg(target_os = "macos")]
const ABSENT_WITHOUT_RECEIPT: SavedExecution = SavedExecution::Unchecked;

fn evidence(
    holders: &Path,
    census: Vec<(TerminalId, crate::daemon::holder_registry::Record)>,
) -> ExecutionEvidence {
    ExecutionEvidence {
        boot: current_boot(),
        native_holders: Ok(holders.to_owned()),
        census: Ok(census),
        retired: Ok(Vec::new()),
        processes: "/proc".into(),
        exec_settle: EXEC_SETTLE,
        starting_patience: Duration::ZERO,
        #[cfg(target_os = "macos")]
        exit_patience: Patience::new(starting_patience()),
        deadline: None,
    }
}

fn installed_retirement(owner: crate::daemon::holder_registry::Record) -> RetirementEvidence {
    RetirementEvidence {
        owner,
        installed: true,
        confirmed_session: None,
    }
}

fn inspection_tempdir() -> tempfile::TempDir {
    // A Codex listener adds a pane UUID and control.sock beneath this root.
    crate::test_fixture::try_tempdir_in(&std::env::temp_dir(), "").unwrap()
}

#[test]
fn inspection_fixtures_use_selected_tmpdir_and_fit_real_sockets() {
    const WORKER: &str = "CAGENTS_UPGRADE_INSPECTION_TMPDIR_TEST";
    if std::env::var_os(WORKER).is_none() {
        let base = inspection_tempdir();
        let test = concat!(
            module_path!(),
            "::inspection_fixtures_use_selected_tmpdir_and_fit_real_sockets"
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test.split_once("::").unwrap().1, "--nocapture"])
            .env("TMPDIR", base.path())
            .env(WORKER, base.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed; 0 failed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(std::fs::read_dir(base.path()).unwrap().count(), 0);
        return;
    }

    let selected = std::env::var_os(WORKER).unwrap();
    let root = inspection_tempdir();
    let processes = LiveProcesses::new();
    for directory in [root.path(), processes.0.path()] {
        assert_eq!(directory.parent().unwrap(), Path::new(&selected));
    }
    // The build gate uses a short Linux runtime base. Darwin's default
    // TMPDIR can already be too long for this production socket layout.
    #[cfg(target_os = "linux")]
    {
        let card = codex_card(root.path(), NativeContinuity::ReconnectOnly);
        let socket = card.owned_codex_listener.unwrap().socket;
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let _listener = crate::descriptor::bind(&socket).unwrap();
    }
}

/// The proc parser's fixture, scoped to this test's explicitly owned
/// Linux processes and sockets, or an empty synthetic table on Darwin.
struct LiveProcesses(tempfile::TempDir);

impl LiveProcesses {
    fn new() -> Self {
        let processes = Self(inspection_tempdir());
        std::fs::create_dir(processes.0.path().join("net")).unwrap();
        let sockets = processes.0.path().join("net/unix");
        #[cfg(target_os = "linux")]
        {
            std::os::unix::fs::symlink("/proc/net/unix", sockets).unwrap();
            processes.include(std::process::id());
        }
        #[cfg(target_os = "macos")]
        std::fs::write(sockets, "Num RefCount Protocol Flags Type St Inode Path\n").unwrap();
        processes
    }

    #[cfg(target_os = "linux")]
    fn include(&self, pid: u32) {
        std::os::unix::fs::symlink(format!("/proc/{pid}"), self.0.path().join(pid.to_string()))
            .unwrap();
    }

    #[cfg(target_os = "linux")]
    fn remove(&self, pid: u32) {
        std::fs::remove_file(self.0.path().join(pid.to_string())).unwrap();
    }

    fn evidence(&self, holders: &Path) -> ExecutionEvidence {
        ExecutionEvidence {
            processes: self.0.path().into(),
            ..evidence(holders, Vec::new())
        }
    }
}

/// A Codex pane served on its own daemon-allocated listener under `root`.
fn codex_card(root: &Path, continuity: NativeContinuity) -> Session {
    let mut card = session();
    card.launch.provider = Provider::Codex;
    card.launch.recipe.program = "codex".into();
    card.native_continuity = continuity;
    card.proof.as_mut().unwrap().boot_id = current_boot();
    let socket = root
        .join(format!("cagents-codex-{}", card.id))
        .join("control.sock");
    card.launch.recipe.arguments = vec!["--remote".into(), format!("unix://{}", socket.display())];
    card.owned_codex_listener = Some(crate::chat::OwnedCodexListener {
        socket,
        allocator: card.proof.clone().unwrap(),
    });
    assert!(card.owns_codex_listener() && card.has_valid_native_continuity());
    card
}

fn codex_cards(root: &Path) -> [Session; 2] {
    [
        codex_card(root, NativeContinuity::ReconnectOnly),
        codex_card(
            root,
            NativeContinuity::Durable {
                provider_version: "0.157.1".into(),
            },
        ),
    ]
}

#[test]
fn earlier_boot_retirements_with_conflicting_conversations_stop_update_resume() {
    let directory = inspection_tempdir();
    let path = directory.path().join("registry.sqlite3");
    let mut registry = crate::host::model::Registry::at(&path).unwrap();
    let boot = BootId::new("earlier-boot");
    let mut unnamed = retained_card(boot.clone());
    unnamed.launch.session_id = None;
    for _ in 0..2 {
        let mut confirmed = unnamed.clone();
        confirmed.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        let mut retired = owner(&confirmed, ended_process(), ended_process());
        retired.boot = boot.clone();
        let actor = uuid::Uuid::new_v4();
        registry
            .register_native_actor_ownership(actor, &retired, &unnamed, Err("no account scope"))
            .unwrap();
        registry
            .commit_native_actor_retirement(
                actor,
                &retired,
                &confirmed,
                Err("no account scope"),
                confirmed.launch.session_id.as_deref(),
            )
            .unwrap();
    }
    let holders = inspection_tempdir();
    let mut evidence = evidence(holders.path(), read_census(&path).unwrap());
    evidence.retired = read_retired_owners(&path);

    let (reason, recovery) = saved_chat_problem(&unnamed, &[], &evidence, || {
        panic!("the confirmed retirement conflict should be reported directly")
    })
    .expect("the update must disclose that this pane cannot resume automatically");
    assert_eq!(
        reason,
        "its retired Claude actors confirmed different conversations"
    );
    assert!(recovery.contains("Resume conversation"));
}

#[test]
fn verified_retired_pane_read_from_the_real_census_has_nothing_to_preserve() {
    use crate::account::scope::LaunchAccountScope;
    use std::os::unix::fs::MetadataExt;
    let root = inspection_tempdir();
    let mut issued = retained_card(current_boot());
    issued.launch.session_id = None;
    issued.launch.recipe.working_directory = root.path().into();
    let mut card = issued.clone();
    card.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    let retired = owner(&card, ended_process(), ended_process());
    let metadata = std::fs::metadata(root.path()).unwrap();
    let scope = LaunchAccountScope {
        provider: Provider::Claude,
        canonical_home: root.path().canonicalize().unwrap(),
        device: metadata.dev(),
        inode: metadata.ino(),
        registered_id: None,
        purge_ids: vec![],
    };
    let path = root.path().join("registry.sqlite3");
    let actor = uuid::Uuid::new_v4();
    let mut registry = crate::host::model::Registry::at(&path).unwrap();
    registry
        .register_native_actor_ownership(actor, &retired, &issued, Ok(&scope))
        .unwrap();
    registry
        .commit_native_actor_retirement(
            actor,
            &retired,
            &card,
            Ok(&scope),
            card.launch.session_id.as_deref(),
        )
        .unwrap();
    // The census is read while its writer still holds the store open.
    let census = read_census(&path).unwrap();
    assert_eq!(census, vec![(card.id, retired.clone())]);
    // Verified retirement removed the discovery record.
    let holders = inspection_tempdir();
    let mut evidence = evidence(holders.path(), census);
    assert_eq!(evidence.classify(&card), ABSENT_WITHOUT_RECEIPT);
    assert_eq!(
        evidence.classify_for_resume(&issued),
        if cfg!(target_os = "macos") {
            SavedExecution::Unchecked
        } else {
            SavedExecution::Unrecorded
        },
        "a pre-ID card reopens only what a recorded retirement confirmed"
    );
    evidence.retired = read_retired_owners(&path);
    assert_eq!(
        evidence.retired,
        Ok(vec![RetirementEvidence {
            confirmed_session: card.launch.session_id.clone(),
            ..installed_retirement(retired.clone())
        }])
    );
    assert_eq!(
        evidence.classify_for_resume(&issued),
        ABSENT_WITHOUT_RECEIPT,
        "a registry row alone cannot confirm Darwin detached cleanup"
    );
    let db = rusqlite::Connection::open(&path).unwrap();
    let receipt: String = db
        .query_row(
            "SELECT receipt FROM native_actor_retirements WHERE actor = ?1",
            [actor.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let receipt: serde_json::Value = serde_json::from_str(&receipt).unwrap();
    db.execute(
        "UPDATE native_actor_retirements SET receipt = ?1 WHERE actor = ?2",
        [
            serde_json::json!({ "pending": receipt }).to_string(),
            actor.to_string(),
        ],
    )
    .unwrap();
    let cleanup_only = Ok(vec![RetirementEvidence {
        owner: retired.clone(),
        installed: false,
        confirmed_session: None,
    }]);
    assert_eq!(read_retired_owners(&path), cleanup_only);
    let mut invalid = receipt;
    invalid["confirmed_session"] = serde_json::json!("not a conversation UUID");
    db.execute(
        "UPDATE native_actor_retirements SET receipt = ?1 WHERE actor = ?2",
        [invalid.to_string(), actor.to_string()],
    )
    .unwrap();
    assert_eq!(read_retired_owners(&path), cleanup_only);
    // A provider only a later version has still names its pane and helper.
    db.execute(
        r#"UPDATE native_actor_ownerships
           SET ownership = replace(ownership, '"provider":"Claude"', '"provider":"Later"')"#,
        [],
    )
    .unwrap();
    assert_eq!(read_census(&path), Ok(vec![(card.id, retired)]));
    assert_eq!(read_retired_owners(&path), cleanup_only);
    db.execute(
        "UPDATE native_actor_ownerships SET ownership = replace(ownership, '\"owner\"', '\"own\"')",
        [],
    )
    .unwrap();
    assert!(read_census(&path).is_err());
    assert!(read_retired_owners(&path).is_err());
    drop(registry);
    assert!(read_census(&root.path().join("absent.sqlite3")).is_err());
    assert!(
        !root.path().join("absent.sqlite3").exists(),
        "inspection never creates a store"
    );
}

#[test]
fn previous_boot_pane_has_nothing_to_preserve_without_any_census() {
    let holders = inspection_tempdir();
    let mut evidence = evidence(holders.path(), Vec::new());
    evidence.census = Err("unreadable".into());
    let mut card = retained_card(BootId::new("previous-boot"));
    assert_eq!(evidence.classify(&card), SavedExecution::Ended);
    card.native_continuity = NativeContinuity::ReconnectOnly;
    card.launch.provider = Provider::Codex;
    assert_eq!(
        evidence.classify(&card),
        SavedExecution::Ended,
        "a kernel boot change ends every provider"
    );
}

#[test]
fn abandoned_actor_is_ended_only_when_no_owner_process_survives() {
    let holders = inspection_tempdir();
    let card = retained_card(current_boot());
    let abandoned = owner(&card, ended_process(), ended_process());
    // A stale discovery record of the same ended helper.
    abandoned.create(holders.path()).unwrap();
    let mut older_boot = abandoned.clone();
    older_boot.boot = BootId::new("previous-boot");
    older_boot.holder = running_process();
    let census = vec![(card.id, abandoned.clone()), (card.id, older_boot)];
    assert_eq!(
        evidence(holders.path(), census).classify(&card),
        ABSENT_WITHOUT_RECEIPT
    );
    for (holder, root) in [
        (running_process(), ended_process()),
        (ended_process(), running_process()),
    ] {
        let card = retained_card(current_boot());
        let census = vec![(card.id, owner(&card, holder, root))];
        assert_eq!(
            evidence(holders.path(), census).classify(&card),
            SavedExecution::Running,
            "a surviving helper or provider is live work"
        );
    }
}

#[test]
fn a_helper_not_yet_in_the_census_is_live_work() {
    let holders = inspection_tempdir();
    let card = retained_card(current_boot());
    // An earlier actor ended; a restart published its record but has not
    // answered the census registration yet.
    owner(&card, running_process(), running_process())
        .create(holders.path())
        .unwrap();
    let census = vec![(card.id, owner(&card, ended_process(), ended_process()))];
    let evidence = evidence(holders.path(), census);
    assert_eq!(evidence.classify(&card), SavedExecution::Running);
    #[cfg(target_os = "macos")]
    assert_eq!(evidence.running_pid(&card), Some(std::process::id() as i32));
}

#[test]
fn same_boot_claude_execution_without_complete_evidence_is_unproved() {
    let holders = inspection_tempdir();
    let card = retained_card(current_boot());
    let ended = vec![(card.id, owner(&card, ended_process(), ended_process()))];
    assert_eq!(
        evidence(holders.path(), Vec::new()).classify(&card),
        SavedExecution::Unproved,
        "no registered owner is no evidence that one ended"
    );
    let mut paired = card.clone();
    paired.terminal = Some(Box::new(
        crate::terminal_ipc::TerminalDescriptor::relaunchable(
            paired.id,
            paired.launch.recipe.clone(),
            None,
        )
        .session,
    ));
    let mut unowned = card.clone();
    unowned.proof = None;
    let mut reconnect_only = card.clone();
    reconnect_only.native_continuity = NativeContinuity::ReconnectOnly;
    let mut codex = reconnect_only.clone();
    codex.launch.provider = Provider::Codex;
    assert_eq!(
        LiveProcesses::new()
            .evidence(holders.path())
            .classify(&codex),
        SavedExecution::Ended,
        "Codex uses process and socket evidence, not the Claude census"
    );
    for card in [paired, unowned, reconnect_only] {
        assert_eq!(
            evidence(holders.path(), ended.clone()).classify(&card),
            SavedExecution::Unproved
        );
    }
    let mut unreadable = evidence(holders.path(), ended.clone());
    unreadable.census = Err("unreadable".into());
    assert_eq!(unreadable.classify(&card), SavedExecution::Unchecked);
    // Discovery evidence that cannot be authenticated is never absence.
    std::fs::write(
        crate::daemon::holder_registry::socket(holders.path(), card.id).with_extension("json"),
        b"{\"not\":\"a record\"}",
    )
    .unwrap();
    assert_eq!(
        evidence(holders.path(), ended).classify(&card),
        SavedExecution::Unchecked
    );
}

#[test]
fn codex_pane_whose_server_is_gone_has_nothing_to_preserve() {
    let holders = inspection_tempdir();
    let root = inspection_tempdir();
    let live_processes = LiveProcesses::new();
    for card in codex_cards(root.path()) {
        assert_eq!(
            live_processes.evidence(holders.path()).classify(&card),
            SavedExecution::Ended,
            "{:?}",
            card.native_continuity
        );
        // A stale record of a holder that ended with its server.
        owner(&card, ended_process(), ended_process())
            .create(holders.path())
            .unwrap();
        assert_eq!(
            live_processes.evidence(holders.path()).classify(&card),
            ABSENT_WITHOUT_RECEIPT
        );
        // A prior-boot record cannot name a surviving holder, even when
        // its PID and start time happen to match a process of this boot.
        let mut older = owner(&card, running_process(), running_process());
        older.boot = BootId::new("previous-boot");
        let holders = inspection_tempdir();
        older.create(holders.path()).unwrap();
        assert_eq!(
            live_processes.evidence(holders.path()).classify(&card),
            SavedExecution::Ended
        );
    }
}

/// Real kernel coverage beside the controlled state fixtures: a process
/// read while it runs `execve`, exits, or is reaped is either absent or
/// explicit uncertainty. Every other error must stay visible instead of
/// being collapsed into SavedExecution::Unproved.
///
/// The scan reads only this test's own processes, through
/// [`LiveProcesses`], so its cost does not grow with the host's process
/// count, and each pass meets the transitions instead of rarely finding
/// one among every other process on the host. A process of this user
/// that hides its executable, as `systemd --user` or ssh-agent do on a
/// real host, is among them.
// Linux only: it hides a process with `prctl` and scans `/proc`, which the
// Linux upgrade inspection reads.
#[cfg(target_os = "linux")]
#[test]
fn real_exec_churn_reports_only_explicit_argument_settlement_uncertainty() {
    use std::os::unix::process::CommandExt;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    const NON_DUMPABLE: &str = "CAGENTS_TEST_NON_DUMPABLE_PROCESS";
    if std::env::var_os(NON_DUMPABLE).is_some() {
        // The rerun below: hide this process's executable from its own
        // user, then live until the scanning test closes stdin. Under another
        // name, as whoever looks for versions in use, like the tests of
        // `cagents-install` that run beside these, stops at a process of ours
        // that it can't look at.
        std::fs::write("/proc/self/comm", "hidden-fixture").unwrap();
        // SAFETY: prctl touches no memory of this process.
        assert_eq!(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) }, 0);
        let _ = io::Read::read(&mut io::stdin(), &mut [0]);
        return;
    }
    // Each child dies with this test, however it ends, rather than
    // outlive it as an orphan the shared host keeps running.
    fn with_parent(command: &mut std::process::Command) -> &mut std::process::Command {
        // SAFETY: prctl is async-signal-safe and touches no memory.
        unsafe {
            command.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == 0 {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }
            })
        }
    }
    struct Reaped(std::process::Child);
    impl Drop for Reaped {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    // At least this many passes, each with enough execs and process
    // lifetimes overlapping them.
    const SCANS: usize = 2_000;
    const TRANSITIONS: u64 = 200;
    let root = inspection_tempdir();
    let holders = inspection_tempdir();
    let [card, _] = codex_cards(root.path());
    let listener = &card.owned_codex_listener.as_ref().unwrap().socket;
    let control = crate::daemon::holder_registry::socket(holders.path(), card.id);
    let processes = Arc::new(LiveProcesses::new());
    // Socket rows play no part here; the host's whole table would
    // dominate every pass.
    let sockets = processes.0.path().join("net/unix");
    std::fs::remove_file(&sockets).unwrap();
    std::fs::write(
        &sockets,
        "Num       RefCount Protocol Flags    Type St Inode Path\n",
    )
    .unwrap();
    // One process that replaces its own image without pause, so its
    // arguments and threads are read mid-`execve` under a stable pid.
    // Its last argument counts the replacements still to come.
    const REEXEC: &str =
        "n=$1; [ \"$n\" -gt 0 ] && exec /bin/sh -c \"$0\" \"$0\" $((n - 1)); exec /bin/sleep 60";
    let reexec = Reaped(
        with_parent(std::process::Command::new("/bin/sh").args([
            "-c",
            REEXEC,
            REEXEC,
            "1000000000",
        ]))
        .spawn()
        .unwrap(),
    );
    processes.include(reexec.0.id());
    let hidden = Reaped(
        with_parent(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "host::upgrade_inspect::tests::real_exec_churn_reports_only_explicit_argument_settlement_uncertainty",
                    "--test-threads=1",
                ])
                .env(NON_DUMPABLE, "1")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null()),
        )
        .spawn()
        .unwrap(),
    );
    processes.include(hidden.0.id());
    let remaining = || {
        std::fs::read(format!("/proc/{}/cmdline", reexec.0.id()))
            .ok()
            .and_then(|argv| {
                let argv = String::from_utf8(argv).ok()?;
                argv.trim_end_matches('\0')
                    .rsplit('\0')
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
    };
    let published = Instant::now() + Duration::from_secs(5);
    let first = loop {
        if let Some(first) = remaining() {
            break first;
        }
        assert!(
            Instant::now() < published,
            "the re-executing process never ran"
        );
        std::thread::sleep(Duration::from_millis(1));
    };
    // Its arguments stay readable; its executable does not.
    if crate::daemon::current_uid() != 0 {
        loop {
            match std::fs::read_link(format!("/proc/{}/exe", hidden.0.id())) {
                Err(error) if error.raw_os_error() == Some(libc::EACCES) => break,
                result => assert!(
                    Instant::now() < published,
                    "the rerun never hid its executable: {result:?}"
                ),
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    // Stops the churn however the test ends, so a failed assertion
    // cannot leave it starting processes.
    struct Stop(Arc<AtomicBool>);
    impl Drop for Stop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let stop = Stop(Arc::new(AtomicBool::new(false)));
    // Short-lived processes that start, exit, linger unreaped and are
    // reaped while the scan reads them; then their entries go.
    let spawned = Arc::new(AtomicUsize::new(0));
    let churn = {
        let stop = stop.0.clone();
        let processes = processes.clone();
        let spawned = spawned.clone();
        std::thread::spawn(move || -> io::Result<()> {
            while !stop.load(Ordering::Relaxed) {
                let mut child = std::process::Command::new("/usr/bin/true").spawn()?;
                processes.include(child.id());
                let status = child.wait()?;
                processes.remove(child.id());
                if !status.success() {
                    return Err(io::Error::other(format!("exec churn failed: {status}")));
                }
                spawned.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        })
    };
    let mut scans = 0;
    let mut absent = 0;
    let mut unpublished = 0;
    let mut unexpected = std::collections::BTreeMap::<String, usize>::new();
    // A loaded host may run few transitions in the first passes: scan
    // until enough of each have overlapped the scans, not for a fixed
    // count that could pass without them.
    let overlapped = Instant::now() + Duration::from_secs(60);
    while scans < SCANS
        || (spawned.load(Ordering::Relaxed) as u64) < TRANSITIONS
        || remaining().is_none_or(|now| first - now < TRANSITIONS)
    {
        assert!(
            Instant::now() < overlapped,
            "too few execs and exits overlapped the scans"
        );
        scans += 1;
        match codex_listener_survives(
            processes.0.path(),
            card.id,
            card.launch.session_id.as_deref(),
            &[listener.as_path(), control.as_path()],
            EXEC_SETTLE,
            Duration::ZERO,
            None,
        ) {
            Ok(CodexExecution::Ended) => absent += 1,
            Err(error) if error == CODEX_PROCESS_STARTING => unpublished += 1,
            result => *unexpected.entry(format!("{result:?}")).or_default() += 1,
        }
    }
    drop(stop);
    churn.join().unwrap().unwrap();
    let spawned = spawned.load(Ordering::Relaxed);
    let last = loop {
        if let Some(last) = remaining() {
            break last;
        }
        assert!(
            Instant::now() < published + Duration::from_secs(60),
            "the re-executing process ended"
        );
        std::thread::sleep(Duration::from_millis(1));
    };
    drop(reexec);
    drop(hidden);
    eprintln!(
        "CODEX_KERNEL_CENSUS scans={scans} absent={absent} unpublished={unpublished} spawned={spawned} reexecs={} unexpected={unexpected:?}",
        first.saturating_sub(last)
    );
    assert!(
        spawned as u64 >= TRANSITIONS && first - last >= TRANSITIONS,
        "execs and exits overlapped the scans"
    );
    assert!(
        unexpected.is_empty(),
        "an inspection of exec churn may only report absence or the exact unpublished-arguments condition: {unexpected:?}"
    );
    assert_eq!(absent + unpublished, scans);
}

#[test]
fn process_publication_and_exit_preserve_exact_codex_execution_evidence() {
    let root = inspection_tempdir();
    let holders = inspection_tempdir();
    let processes = inspection_tempdir();
    std::fs::create_dir(processes.path().join("net")).unwrap();
    std::fs::write(
        processes.path().join("net/unix"),
        "Num       RefCount Protocol Flags    Type St Inode Path\n",
    )
    .unwrap();
    let process = processes.path().join("4242");
    let thread = process.join("task/4242");
    std::fs::create_dir_all(&thread).unwrap();
    let uid = crate::daemon::current_uid();
    std::fs::write(
        process.join("status"),
        format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
    )
    .unwrap();
    std::os::unix::fs::symlink("/usr/bin/codex", process.join("exe")).unwrap();
    std::fs::write(process.join("cmdline"), b"").unwrap();
    std::fs::write(process.join("stat"), fake_stat(4242, 1)).unwrap();
    std::fs::write(thread.join("cmdline"), b"").unwrap();
    std::fs::write(
        thread.join("stat"),
        "4242 (true) R 1 4242 4242 0 0 0 0 0 0 0 0 0 0 0 20 0 1 0 1",
    )
    .unwrap();
    std::fs::write(
        thread.join("status"),
        "SigPnd:\t0000000000000000\nShdPnd:\t0000000000000000\n",
    )
    .unwrap();
    let [card, _] = codex_cards(root.path());
    let evidence = ExecutionEvidence {
        processes: processes.path().into(),
        // A runnable process is allowed to stay between exec and argument
        // publication indefinitely. Exercise the exhausted budget directly,
        // without assuming anything about how soon the host schedules it.
        exec_settle: Duration::ZERO,
        ..evidence(holders.path(), Vec::new())
    };
    assert!(matches!(
        process_arguments(&process).unwrap(),
        Threads::Unsettled
    ));
    assert_eq!(evidence.classify(&card), SavedExecution::Unchecked);

    // Publish an unrelated process's actual arguments. The exact Ended
    // assertion must hold once that process no longer needs settlement.
    let unrelated = b"true\0";
    let mut waits = 0;
    let argv = settled_process_arguments(
        || process_arguments(&process),
        || {
            assert_eq!(
                waits, 0,
                "publication needs exactly one further observation"
            );
            waits += 1;
            std::fs::write(process.join("cmdline"), unrelated).unwrap();
            Ok(())
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(waits, 1);
    assert_eq!(argv, unrelated);
    let Threads::Arguments(argv) = process_arguments(&process).unwrap() else {
        panic!("published arguments were not observed");
    };
    assert_eq!(argv, unrelated);
    assert_eq!(evidence.classify(&card), SavedExecution::Ended);

    let listener = &card.owned_codex_listener.as_ref().unwrap().socket;
    let server = format!(
        "codex\0app-server\0--listen\0unix://{}\0",
        listener.display()
    );
    std::fs::write(process.join("cmdline"), &server).unwrap();
    assert_eq!(evidence.classify(&card), SavedExecution::Running);

    // A leader that released its memory can still have a live thread.
    // Publication through that thread provides the same exact evidence.
    std::fs::write(process.join("cmdline"), b"").unwrap();
    std::fs::write(
        thread.join("stat"),
        "4242 (true) Z 1 4242 4242 0 0 4 0 0 0 0 0 0 0 0 20 0 1 0 1",
    )
    .unwrap();
    let worker = process.join("task/4243");
    std::fs::create_dir(&worker).unwrap();
    // A zombie leader also stops exposing exe. A live sibling retains
    // both the executable and argv needed to identify the writer.
    std::fs::remove_file(process.join("exe")).unwrap();
    std::os::unix::fs::symlink("/usr/bin/codex", worker.join("exe")).unwrap();
    std::fs::write(
        worker.join("stat"),
        "4243 (true) R 1 4242 4242 0 0 0 0 0 0 0 0 0 0 0 20 0 1 0 1",
    )
    .unwrap();
    std::fs::copy(thread.join("status"), worker.join("status")).unwrap();
    std::fs::write(worker.join("cmdline"), unrelated).unwrap();
    assert_eq!(evidence.classify(&card), SavedExecution::Ended);
    std::fs::write(worker.join("cmdline"), &server).unwrap();
    assert_eq!(evidence.classify(&card), SavedExecution::Running);

    // Exit makes an empty argument list conclusive, unlike the live exec.
    std::fs::remove_dir_all(worker).unwrap();
    assert!(matches!(
        process_arguments(&process).unwrap(),
        Threads::Ended
    ));
    assert_eq!(evidence.classify(&card), SavedExecution::Ended);
    std::fs::remove_dir_all(&process).unwrap();
    assert!(matches!(
        process_arguments(&process).unwrap(),
        Threads::Ended
    ));
    assert_eq!(evidence.classify(&card), SavedExecution::Ended);
}

#[test]
// The fixture checks bound sockets through Linux's /proc/net/unix.
#[cfg(target_os = "linux")]
fn codex_pane_with_a_surviving_server_or_holder_is_live_work() {
    use std::io::Read;
    // Other tests must not fork while this test owns a listener whose
    // final descriptor close is meant to remove its /proc/net/unix row.
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let root = inspection_tempdir();
    for card in codex_cards(root.path()) {
        let socket = card.owned_codex_listener.clone().unwrap().socket;
        let holders = inspection_tempdir();
        let live_processes = LiveProcesses::new();
        // A server still naming the pane's listener, as `codex app-server
        // --listen unix://<socket>` does.
        let program = holders.path().join("codex");
        std::fs::copy("/bin/sh", &program).unwrap();
        let mut server = std::process::Command::new(&program)
            .args([
                "-c",
                "printf ready; IFS= read -r release",
                "server",
                "app-server",
                "--listen",
            ])
            .arg(format!("unix://{}", socket.display()))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = [0; 5];
        server
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut ready)
            .unwrap();
        assert_eq!(&ready, b"ready");
        live_processes.include(server.id());
        let named = live_processes.evidence(holders.path()).classify(&card);
        server
            .stdin
            .take()
            .unwrap()
            .write_all(b"release\n")
            .unwrap();
        assert!(server.wait().unwrap().success());
        live_processes.remove(server.id());
        assert_eq!(named, SavedExecution::Running);
        // A server under another name still bound to the listener path.
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let bound = crate::descriptor::bind(&socket).unwrap();
        assert_eq!(
            live_processes.evidence(holders.path()).classify(&card),
            SavedExecution::Running
        );
        drop(bound);
        assert_eq!(
            live_processes.evidence(holders.path()).classify(&card),
            SavedExecution::Ended,
            "a socket file nobody listens on is no server"
        );
        std::fs::remove_file(&socket).unwrap();
        // Recent Codex binds in its own runtime directory and publishes
        // the listener path as a symlink to that socket.
        let runtime = inspection_tempdir();
        let target = runtime.path().join("served");
        std::os::unix::fs::symlink(&target, &socket).unwrap();
        let bound = crate::descriptor::bind(&target).unwrap();
        assert_eq!(
            live_processes.evidence(holders.path()).classify(&card),
            SavedExecution::Running,
            "a server bound behind the published listener"
        );
        drop(bound);
        assert_eq!(
            live_processes.evidence(holders.path()).classify(&card),
            SavedExecution::Ended
        );
        std::fs::remove_dir_all(socket.parent().unwrap()).unwrap();
        for (holder, provider) in [
            (running_process(), ended_process()),
            (ended_process(), running_process()),
        ] {
            let holders = inspection_tempdir();
            owner(&card, holder, provider)
                .create(holders.path())
                .unwrap();
            assert_eq!(
                live_processes.evidence(holders.path()).classify(&card),
                SavedExecution::Running,
                "a registered holder or its server survives"
            );
        }
    }
}

#[test]
fn codex_writer_identity_uses_executable_and_recognizes_script_launchers() {
    let marker = b"cagents-codex-pane";
    let thread = "12345678-1234-4234-8234-123456789abc";
    for (exe, argv, expected) in [
        (
            "/usr/bin/ls",
            "codex\0cagents-codex-pane\0".to_owned(),
            false,
        ),
        (
            "/usr/bin/codex (deleted)",
            "custom-name\0app-server\0cagents-codex-pane\0".to_owned(),
            true,
        ),
        (
            "/usr/bin/bash",
            "bash\0-c\0ls /path/codex cagents-codex-pane\0".to_owned(),
            false,
        ),
        (
            "/usr/bin/bash",
            format!("bash\0/path/codex\0resume\0{thread}\0"),
            true,
        ),
        (
            "/usr/bin/node",
            format!("node\0/path/codex.js\0resume\0{thread}\0"),
            true,
        ),
        (
            "/usr/bin/cagents",
            format!("cagents\0--holder\0{{\"threadId\":\"{thread}\"}}\0"),
            true,
        ),
    ] {
        assert_eq!(
            codex_writer_arguments(Path::new(exe), argv.as_bytes(), marker, Some(thread)),
            expected,
            "{exe}: {argv:?}"
        );
    }
}

/// On macOS a standalone Codex conversation is restored on this proof alone.
/// It stops on a Codex that has left the conversation too, so an update must
/// count the conversation among those such an agent refuses.
#[test]
fn a_codex_that_left_a_conversation_stops_its_standalone_restore() {
    use crate::upgrade::handoff::{Chat, Checkpoint};
    let thread = uuid::Uuid::new_v4();
    let mut source = codex_card(Path::new("/tmp"), NativeContinuity::ReconnectOnly);
    source.launch.session_id = Some(thread.to_string());
    assert!(source.terminal.is_none());
    let (id, proof) = (source.id, source.proof.clone().unwrap());
    let checkpoint = Checkpoint::new(
        proof,
        Vec::new(),
        Vec::new(),
        vec![Chat {
            launch: source.launch.clone(),
            source,
            previous_sources: Vec::new(),
        }],
    );
    assert_eq!(
        checkpoint.restarted_conversations(),
        [(id, Provider::Codex, thread)]
    );
    assert!(codex_writer_arguments(
        Path::new("/usr/bin/codex"),
        format!("codex\0resume\0{thread}\0").as_bytes(),
        format!("cagents-codex-{id}").as_bytes(),
        Some(&thread.to_string()),
    ));
}

#[test]
fn codex_supported_script_launcher_is_a_writer_before_a_server_exists() {
    let root = inspection_tempdir();
    let holders = inspection_tempdir();
    let [card, _] = codex_cards(root.path());
    let processes = inspection_tempdir();
    std::fs::create_dir(processes.path().join("net")).unwrap();
    std::fs::write(processes.path().join("net/unix"), "header\n").unwrap();
    let process = processes.path().join("4242");
    std::fs::create_dir(&process).unwrap();
    let uid = crate::daemon::current_uid();
    std::fs::write(
        process.join("status"),
        format!("Uid: {uid} {uid} {uid} {uid}\n"),
    )
    .unwrap();
    for interpreter in ["node", "nodejs", "bun"] {
        let executable = process.join("exe");
        std::os::unix::fs::symlink(format!("/usr/bin/{interpreter}"), &executable).unwrap();
        std::fs::write(
            process.join("cmdline"),
            format!(
                "{interpreter}\0/path/codex.js\0resume\0{}\0",
                card.launch.session_id.as_deref().unwrap()
            ),
        )
        .unwrap();
        let table = ExecutionEvidence {
            processes: processes.path().into(),
            ..evidence(holders.path(), Vec::new())
        };
        assert!(
            matches!(
                table.codex_execution(&card),
                CodexExecution::Running {
                    pid: Some(4242),
                    ..
                }
            ),
            "{interpreter} launcher alone must fence a replacement"
        );
        std::fs::remove_file(executable).unwrap();
    }
}

#[test]
fn codex_live_holder_without_a_bound_control_retains_processes() {
    let root = inspection_tempdir();
    let holders = inspection_tempdir();
    let [card, _] = codex_cards(root.path());
    let record = owner(&card, running_process(), running_process());
    record.create(holders.path()).unwrap();
    let processes = LiveProcesses::new();
    let table = processes.evidence(holders.path());
    assert!(!crate::daemon::holder_registry::socket(holders.path(), card.id).exists());
    assert_eq!(
        table.codex_execution(&card),
        CodexExecution::RetainedProcesses
    );
    record.remove(holders.path());
    assert_eq!(table.codex_execution(&card), CodexExecution::Ended);
}

#[test]
// The fixture checks bound sockets through Linux's /proc/net/unix.
#[cfg(target_os = "linux")]
fn codex_long_holder_socket_alias_blocks_until_listener_exits() {
    // A concurrent fork can retain a listener until its child execs. Keep
    // final-close assertions in a child where other tests cannot fork it.
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let root = inspection_tempdir();
    let directory = root.path().join("holders".repeat(20));
    crate::secure_file::prepare_private_directory(&directory).unwrap();
    let pane = TerminalId::new();
    let socket = crate::daemon::holder_registry::socket(&directory, pane);
    assert!(!crate::daemon::holder_registry::socket_fits(&socket));
    let listener = crate::daemon::holder_registry::bind(&socket).unwrap();
    let processes = LiveProcesses::new();
    assert_eq!(
        codex_listener_survives(
            processes.0.path(),
            pane,
            None,
            &[&socket],
            Duration::ZERO,
            Duration::ZERO,
            None
        )
        .unwrap(),
        CodexExecution::Running {
            pid: None,
            socket: socket.clone()
        }
    );
    drop(listener);
    assert_eq!(
        codex_listener_survives(
            processes.0.path(),
            pane,
            None,
            &[&socket],
            Duration::ZERO,
            Duration::ZERO,
            None
        )
        .unwrap(),
        CodexExecution::Ended
    );
}

#[test]
fn codex_process_scan_skips_inaccessible_and_unpublished_kernel_processes() {
    for errno in [libc::EACCES, libc::EPERM, libc::ESRCH, libc::ENOENT] {
        assert!(inaccessible_process(&io::Error::from_raw_os_error(errno)));
    }
    assert!(!inaccessible_process(&io::Error::from_raw_os_error(
        libc::EIO
    )));
    let root = inspection_tempdir();
    let holders = inspection_tempdir();
    let [card, _] = codex_cards(root.path());
    let processes = inspection_tempdir();
    let process = processes.path().join("4242");
    let thread = process.join("task/4242");
    std::fs::create_dir_all(&thread).unwrap();
    std::fs::create_dir(processes.path().join("net")).unwrap();
    std::fs::write(processes.path().join("net/unix"), "header\n").unwrap();
    let uid = crate::daemon::current_uid();
    std::fs::write(
        process.join("status"),
        format!("Uid: {uid} {uid} {uid} {uid}\n"),
    )
    .unwrap();
    std::fs::write(process.join("cmdline"), b"").unwrap();
    std::fs::write(thread.join("cmdline"), b"").unwrap();
    std::fs::write(thread.join("stat"), "4242 (kernel) R 1 4242 4242 0 0 0 0").unwrap();
    std::fs::write(process.join("stat"), fake_stat(4242, 7)).unwrap();
    std::fs::write(thread.join("status"), "SigPnd: 0\nShdPnd: 0\n").unwrap();
    let table = ExecutionEvidence {
        processes: processes.path().into(),
        exec_settle: Duration::ZERO,
        ..evidence(holders.path(), Vec::new())
    };
    assert_eq!(table.codex_execution(&card), CodexExecution::Ended);
    std::os::unix::fs::symlink("/usr/bin/codex", process.join("exe")).unwrap();
    assert!(
        matches!(table.codex_execution(&card), CodexExecution::Unproved { reason } if reason == "A process has not published its arguments yet")
    );
    let mut stale = card.clone();
    stale.proof.as_mut().unwrap().boot_id = BootId::new("earlier-boot");
    stale
        .owned_codex_listener
        .as_mut()
        .unwrap()
        .allocator
        .boot_id = BootId::new("earlier-boot");
    assert!(
        matches!(table.codex_execution(&stale), CodexExecution::Unproved { reason } if reason == CODEX_PROCESS_STARTING)
    );
    // Permission-denied process entries must not poison the entire census.
    std::fs::set_permissions(
        &process,
        std::os::unix::fs::PermissionsExt::from_mode(0o000),
    )
    .unwrap();
    if crate::daemon::current_uid() != 0 {
        assert_eq!(table.codex_execution(&card), CodexExecution::Ended);
    }
    std::fs::set_permissions(
        &process,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
}

/// A `/proc/<pid>/stat` naming a runnable process that started at `start`.
fn fake_stat(pid: u32, start: u64) -> String {
    format!("{pid} (sh) R 1 {pid} {pid} 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {start} 0 0")
}

/// Adds to a fake process table a process of this user in `execve`:
/// runnable, with an executable, and no arguments yet. It appears whole,
/// as a real one does.
fn starting_process(processes: &Path, pid: u32) {
    let staging = processes.join(format!(".{pid}"));
    let thread = staging.join(format!("task/{pid}"));
    std::fs::create_dir_all(&thread).unwrap();
    let uid = crate::daemon::current_uid();
    std::fs::write(
        staging.join("status"),
        format!("Uid: {uid} {uid} {uid} {uid}\n"),
    )
    .unwrap();
    std::fs::write(staging.join("stat"), fake_stat(pid, u64::from(pid))).unwrap();
    std::fs::write(staging.join("cmdline"), b"").unwrap();
    std::fs::write(thread.join("cmdline"), b"").unwrap();
    std::fs::write(thread.join("stat"), fake_stat(pid, u64::from(pid))).unwrap();
    std::fs::write(thread.join("status"), "SigPnd: 0\nShdPnd: 0\n").unwrap();
    std::os::unix::fs::symlink("/usr/bin/sh", staging.join("exe")).unwrap();
    std::fs::rename(staging, processes.join(pid.to_string())).unwrap();
}

/// Lets a fake process finish `execve`, publishing unrelated arguments
/// in one step.
fn publish(processes: &Path, pid: u32) {
    let process = processes.join(pid.to_string());
    std::fs::write(process.join(".cmdline"), b"sh\0-c\0true\0").unwrap();
    std::fs::rename(process.join(".cmdline"), process.join("cmdline")).unwrap();
}

fn fake_table() -> tempfile::TempDir {
    let processes = inspection_tempdir();
    std::fs::create_dir(processes.path().join("net")).unwrap();
    std::fs::write(processes.path().join("net/unix"), "header\n").unwrap();
    processes
}

#[test]
fn codex_proof_waits_for_a_process_that_publishes_its_arguments() {
    let root = inspection_tempdir();
    let holders = inspection_tempdir();
    let [card, _] = codex_cards(root.path());
    let processes = fake_table();
    starting_process(processes.path(), 4242);
    let impatient = ExecutionEvidence {
        processes: processes.path().into(),
        exec_settle: Duration::ZERO,
        ..evidence(holders.path(), Vec::new())
    };
    assert!(matches!(
        impatient.codex_execution(&card),
        CodexExecution::Unproved { reason } if reason == CODEX_PROCESS_STARTING
    ));
    // It publishes unrelated arguments a moment later. A proof with
    // patience waits for that and finds nothing of the pane.
    let (published, publishing) = crossbeam_channel::bounded(1);
    let table = processes.path().to_path_buf();
    let publisher = std::thread::spawn(move || {
        publishing.recv().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        publish(&table, 4242);
    });
    let patient = ExecutionEvidence {
        starting_patience: crate::test_timing::EVENTUALLY,
        ..impatient
    };
    published.send(()).unwrap();
    assert_eq!(patient.codex_execution(&card), CodexExecution::Ended);
    publisher.join().unwrap();
}

/// A busy host always has some process in `execve`. The proof waits
/// only on those it found starting, so processes that start after it
/// read the table cannot keep it from settling.
#[test]
fn codex_proof_settles_while_other_processes_keep_starting() {
    let root = inspection_tempdir();
    let holders = inspection_tempdir();
    let [card, _] = codex_cards(root.path());
    let processes = fake_table();
    starting_process(processes.path(), 4242);
    let evidence = ExecutionEvidence {
        processes: processes.path().into(),
        exec_settle: Duration::ZERO,
        starting_patience: crate::test_timing::EVENTUALLY,
        ..evidence(holders.path(), Vec::new())
    };
    let (stop, stopped) = crossbeam_channel::bounded::<()>(0);
    let table = processes.path().to_path_buf();
    let churn = std::thread::spawn(move || {
        // Each process publishes a moment after it appears, and by then
        // another has always just appeared.
        let mut pending = std::collections::VecDeque::from([4242]);
        for pid in 5000.. {
            match stopped.recv_timeout(Duration::from_millis(10)) {
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                _ => return pid - 5000,
            }
            starting_process(&table, pid);
            pending.push_back(pid);
            if pending.len() > 5 {
                publish(&table, pending.pop_front().unwrap());
            }
        }
        unreachable!()
    });
    assert_eq!(evidence.codex_execution(&card), CodexExecution::Ended);
    drop(stop);
    // 4242 published only once five more had started.
    assert!(churn.join().unwrap() >= 5);
}

fn starting_in(processes: &Path, pids: &[u32]) -> Vec<StartingProcess> {
    pids.iter()
        .map(|&pid| StartingProcess {
            pid,
            path: processes.join(pid.to_string()),
            start: Some(u64::from(pid)),
        })
        .collect()
}

fn unrelated_judge() -> CodexProcessJudge<'static> {
    CodexProcessJudge {
        marker: b"cagents-codex-pane",
        conversation: None,
        uid: crate::daemon::current_uid().to_string(),
    }
}

#[test]
fn codex_proof_settles_a_starting_process_that_exits_or_is_replaced() {
    let processes = fake_table();
    starting_process(processes.path(), 4242);
    starting_process(processes.path(), 4243);
    let judge = unrelated_judge();
    let mut unreadable = None;
    // Looked at again for a moment, they are still starting.
    assert_eq!(
        judge.look_again(
            starting_in(processes.path(), &[4242, 4243]),
            Instant::now() + Duration::from_millis(500),
            None,
            &mut unreadable
        ),
        LookedAgain::Starting
    );
    // 4242 exits, and a later process, itself starting, takes 4243's ID.
    std::fs::remove_dir_all(processes.path().join("4242")).unwrap();
    let replaced = processes.path().join("4243");
    std::fs::write(replaced.join("stat"), fake_stat(4243, 9_999)).unwrap();
    assert_eq!(
        judge.look_again(
            starting_in(processes.path(), &[4242, 4243]),
            Instant::now() + crate::test_timing::EVENTUALLY,
            None,
            &mut unreadable
        ),
        LookedAgain::Settled
    );
    assert_eq!(unreadable, None);
    // One whose identity cannot be read can't be told replaced, so it
    // stays starting.
    std::fs::write(replaced.join("stat"), "unreadable").unwrap();
    assert_eq!(
        judge.look_again(
            starting_in(processes.path(), &[4243]),
            Instant::now() + Duration::from_millis(500),
            None,
            &mut unreadable
        ),
        LookedAgain::Starting
    );
}

#[test]
fn codex_proof_finds_a_writer_among_the_processes_it_found_starting() {
    let processes = fake_table();
    starting_process(processes.path(), 4242);
    starting_process(processes.path(), 4243);
    let writer = processes.path().join("4243");
    std::fs::remove_file(writer.join("exe")).unwrap();
    std::os::unix::fs::symlink("/usr/bin/codex", writer.join("exe")).unwrap();
    std::fs::write(
        writer.join(".cmdline"),
        b"codex\0--profile\0cagents-codex-pane\0",
    )
    .unwrap();
    std::fs::rename(writer.join(".cmdline"), writer.join("cmdline")).unwrap();
    let mut unreadable = None;
    assert_eq!(
        unrelated_judge().look_again(
            starting_in(processes.path(), &[4242, 4243]),
            Instant::now() + crate::test_timing::EVENTUALLY,
            None,
            &mut unreadable
        ),
        LookedAgain::Writer(4243)
    );
}

/// Linux cuts a process name at 15 bytes, which can split a character. Any
/// user's program can have such a name.
#[test]
fn codex_proof_reads_past_a_name_cut_inside_a_character() {
    let processes = fake_table();
    starting_process(processes.path(), 4242);
    let process = processes.path().join("4242");
    let status = |uid: u32| {
        let ids = format!("\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n");
        [&b"Name:\t\xd0"[..], ids.as_bytes()].concat()
    };
    let judge = |uid: u32| {
        std::fs::write(process.join("status"), status(uid)).unwrap();
        unrelated_judge().judge(&process, |_| Err("its arguments were read".into()))
    };
    let uid = crate::daemon::current_uid();
    assert!(matches!(
        judge(uid.wrapping_add(1)),
        Ok(Judgement::Unrelated)
    ));
    assert!(matches!(judge(uid), Err(reason) if reason == "its arguments were read"));

    let thread = process.join("task/4242");
    let stat = |state: &str| {
        let fields = format!(") {state} 1 4242 4242 0 0 0 0");
        [&b"4242 (\xd0"[..], fields.as_bytes()].concat()
    };
    std::fs::write(thread.join("stat"), stat("Z")).unwrap();
    assert_eq!(thread_ended(&thread), Ok(true));
    std::fs::write(thread.join("stat"), stat("S")).unwrap();
    for (pending, ended) in [(0, false), (1 << (libc::SIGKILL - 1), true)] {
        let mask = format!("\nSigPnd:\t{pending:016x}\n");
        std::fs::write(
            thread.join("status"),
            [&b"Name:\t\xd0"[..], mask.as_bytes()].concat(),
        )
        .unwrap();
        assert_eq!(thread_ended(&thread), Ok(ended));
    }
}

/// A process still starting outranks a reason the table could not be
/// read; once it settles, that reason is the answer.
#[test]
fn codex_proof_reports_a_process_starting_before_other_unreadable_state() {
    let root = inspection_tempdir();
    let holders = inspection_tempdir();
    let [card, _] = codex_cards(root.path());
    let processes = fake_table();
    starting_process(processes.path(), 4242);
    // A process whose user cannot be read.
    let unreadable = processes.path().join("4243");
    std::fs::create_dir(&unreadable).unwrap();
    std::fs::write(unreadable.join("status"), "Name:\tx\n").unwrap();
    std::fs::remove_file(processes.path().join("net/unix")).unwrap();
    let impatient = ExecutionEvidence {
        processes: processes.path().into(),
        exec_settle: Duration::ZERO,
        ..evidence(holders.path(), Vec::new())
    };
    assert_eq!(
        impatient.codex_execution(&card),
        CodexExecution::Unproved {
            reason: CODEX_PROCESS_STARTING.into()
        }
    );
    publish(processes.path(), 4242);
    assert_eq!(
        impatient.codex_execution(&card),
        CodexExecution::Unproved {
            reason: "Cannot read a process's user".into()
        }
    );
}

/// Linux cuts a process name to 15 bytes, here inside a character, and prints
/// it as it is. Neither another user's process nor one of this user's that is
/// exiting says anything about the pane.
#[test]
fn codex_proof_reads_past_a_process_name_cut_inside_a_character() {
    let root = inspection_tempdir();
    let holders = inspection_tempdir();
    let [card, _] = codex_cards(root.path());
    let processes = fake_table();
    let uid = crate::daemon::current_uid();
    let status = |uid: u32| {
        let mut status = b"Name:\tabc\xd0\n".to_vec();
        status.extend(format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}\n").bytes());
        status
    };
    let other = processes.path().join("4242");
    std::fs::create_dir(&other).unwrap();
    std::fs::write(other.join("status"), status(uid + 1)).unwrap();

    starting_process(processes.path(), 4243);
    let exiting = processes.path().join("4243");
    std::fs::write(exiting.join("status"), status(uid)).unwrap();
    let thread = exiting.join("task/4243");
    let mut stat = b"4243 (abc\xd0".to_vec();
    stat.extend(b") S 1 1 1 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0");
    std::fs::write(thread.join("stat"), stat).unwrap();
    let mut pending = b"Name:\tabc\xd0\n".to_vec();
    pending.extend(b"SigPnd: 100\nShdPnd: 0\n");
    std::fs::write(thread.join("status"), pending).unwrap();

    let table = ExecutionEvidence {
        processes: processes.path().into(),
        exec_settle: Duration::ZERO,
        ..evidence(holders.path(), Vec::new())
    };
    assert_eq!(table.codex_execution(&card), CodexExecution::Ended);
}

#[test]
fn codex_earlier_boot_descriptors_still_scan_for_current_writers() {
    let root = inspection_tempdir();
    let holders = inspection_tempdir();
    let [mut card, _] = codex_cards(root.path());
    let prior_boot = BootId::new("prior-boot");
    card.proof.as_mut().unwrap().boot_id = prior_boot.clone();
    card.owned_codex_listener
        .as_mut()
        .unwrap()
        .allocator
        .boot_id = prior_boot.clone();
    let mut old_holder = owner(&card, running_process(), running_process());
    old_holder.boot = prior_boot.clone();
    old_holder.create(holders.path()).unwrap();
    // Stale descriptors cannot hide an orphaned writer of this boot.
    let processes = inspection_tempdir();
    let process = processes.path().join("4242");
    std::fs::create_dir(&process).unwrap();
    let uid = crate::daemon::current_uid();
    std::fs::write(
        process.join("status"),
        format!("Uid: {uid} {uid} {uid} {uid}\n"),
    )
    .unwrap();
    std::fs::write(
        process.join("cmdline"),
        format!(
            "codex\0app-server\0--listen\0unix://{}\0",
            card.owned_codex_listener.as_ref().unwrap().socket.display()
        ),
    )
    .unwrap();
    std::os::unix::fs::symlink("/usr/bin/codex", process.join("exe")).unwrap();
    let current_writer = ExecutionEvidence {
        processes: processes.path().into(),
        ..evidence(holders.path(), Vec::new())
    };
    assert!(matches!(
        current_writer.codex_execution(&card),
        CodexExecution::Running {
            pid: Some(4242),
            ..
        }
    ));
    // An exhausted inspection budget cannot establish absence, even when
    // every saved descriptor belongs to an earlier boot.
    let expired = ExecutionEvidence {
        deadline: Some(Instant::now()),
        ..current_writer
    };
    assert_eq!(expired.classify(&card), SavedExecution::Unchecked);
    // Earlier boots only settle scans whose kernel evidence is unreadable.
    // Matching PIDs alone cannot revive an earlier holder identity.
    let unreadable_kernel = ExecutionEvidence {
        processes: root.path().join("unavailable-proc"),
        ..evidence(holders.path(), Vec::new())
    };
    assert_eq!(
        unreadable_kernel.codex_execution(&card),
        CodexExecution::Ended
    );
    // The same applies to the original legacy shape: only Session.proof
    // records the boot, and no allocator/native capability ever existed.
    let mut legacy = card.clone();
    legacy.owned_codex_listener = None;
    assert_eq!(
        unreadable_kernel.codex_execution(&legacy),
        CodexExecution::Ended
    );

    // Each independent record can disprove that shortcut. With this boot
    // represented, an unreadable process table must remain an explicit
    // read failure rather than being masked by Session.proof.
    card.owned_codex_listener
        .as_mut()
        .unwrap()
        .allocator
        .boot_id = current_boot();
    assert!(
        matches!(unreadable_kernel.codex_execution(&card), CodexExecution::Unproved { reason } if reason.contains("Cannot enumerate processes"))
    );
    card.owned_codex_listener
        .as_mut()
        .unwrap()
        .allocator
        .boot_id = prior_boot;
    let mut console = crate::terminal_ipc::TerminalDescriptor::relaunchable(
        TerminalId::new(),
        card.launch.recipe.clone(),
        None,
    )
    .session;
    console.continuity = crate::model::TerminalContinuity::Live {
        host_session_id: "console".into(),
        boot_id: current_boot(),
        host_incarnation: "console".into(),
    };
    card.terminal = Some(Box::new(console));
    assert!(
        matches!(unreadable_kernel.codex_execution(&card), CodexExecution::Unproved { reason } if reason.contains("Cannot enumerate processes"))
    );
    // The console's listener allocator is an independent execution record.
    let terminal = card.terminal.as_mut().unwrap();
    if let crate::model::TerminalContinuity::Live { boot_id, .. } = &mut terminal.continuity {
        *boot_id = BootId::new("prior-boot");
    }
    terminal.owned_codex_listener = card.owned_codex_listener.clone();
    terminal
        .owned_codex_listener
        .as_mut()
        .unwrap()
        .allocator
        .boot_id = current_boot();
    assert!(
        matches!(unreadable_kernel.codex_execution(&card), CodexExecution::Unproved { reason } if reason.contains("Cannot enumerate processes"))
    );
    card.terminal = None;
    old_holder.remove(holders.path());
    old_holder.boot = current_boot();
    old_holder.create(holders.path()).unwrap();
    assert!(matches!(
        unreadable_kernel.codex_execution(&card),
        CodexExecution::RetainedProcesses
    ));
}

#[test]
fn codex_pane_missing_capabilities_uses_execution_evidence() {
    let root = inspection_tempdir();
    let holders = inspection_tempdir();
    let [card, _] = codex_cards(root.path());
    let live_processes = LiveProcesses::new();
    let mut paired = card.clone();
    paired.terminal = Some(Box::new(
        crate::terminal_ipc::TerminalDescriptor::relaunchable(
            paired.id,
            paired.launch.recipe.clone(),
            None,
        )
        .session,
    ));
    let mut unowned = card.clone();
    unowned.owned_codex_listener = None;
    let mut foreign = card.clone();
    foreign.launch.recipe.arguments[1] = "unix:///elsewhere/control.sock".into();
    let mut unproved = card.clone();
    unproved.proof = None;
    // A console paired in this boot may still run outside the server.
    let mut console = paired.clone();
    let mut console_proof = card.proof.clone().unwrap();
    console.terminal.as_mut().unwrap().continuity = crate::model::TerminalContinuity::Live {
        host_session_id: console_proof.host_session_id.clone(),
        boot_id: console_proof.boot_id.clone(),
        host_incarnation: console_proof.host_incarnation.clone(),
    };
    for card in [paired, unowned, foreign, unproved, console.clone()] {
        assert_eq!(
            live_processes.evidence(holders.path()).classify(&card),
            SavedExecution::Ended
        );
    }
    // One paired in an earlier boot cannot, so the server alone decides.
    console_proof.boot_id = BootId::new("previous-boot");
    console.terminal.as_mut().unwrap().continuity = crate::model::TerminalContinuity::Live {
        host_session_id: console_proof.host_session_id,
        boot_id: console_proof.boot_id,
        host_incarnation: console_proof.host_incarnation,
    };
    assert_eq!(
        live_processes.evidence(holders.path()).classify(&console),
        SavedExecution::Ended
    );
    let mut unreadable = live_processes.evidence(holders.path());
    unreadable.native_holders = Err("unavailable".into());
    assert_eq!(unreadable.classify(&card), SavedExecution::Unchecked);
    // A process table that cannot be read proves nothing.
    let mut absent = live_processes.evidence(holders.path());
    absent.processes = root.path().join("absent");
    assert_eq!(absent.classify(&card), SavedExecution::Unchecked);
    // A process that has not published its arguments might be the
    // server, unless none of its threads can run again: each is a zombie,
    // exiting (PF_EXITING, like a PID-namespace init waiting in do_exit)
    // or has SIGKILL pending. A group exit leaves killed or exiting
    // threads behind a zombie leader. A live thread can still exec.
    let processes = inspection_tempdir();
    std::fs::create_dir_all(processes.path().join("net")).unwrap();
    std::fs::write(
        processes.path().join("net/unix"),
        "Num       RefCount Protocol Flags    Type St Inode Path\n",
    )
    .unwrap();
    let process = processes.path().join("4242");
    std::fs::create_dir(&process).unwrap();
    std::os::unix::fs::symlink("/usr/bin/codex", process.join("exe")).unwrap();
    std::fs::write(process.join("cmdline"), b"").unwrap();
    std::fs::write(process.join("stat"), fake_stat(4242, 1)).unwrap();
    let uid = crate::daemon::current_uid();
    let user = |uid: u32| format!("Name:\tcodex\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n");
    std::fs::write(process.join("status"), user(uid)).unwrap();
    let mut table = live_processes.evidence(holders.path());
    table.processes = processes.path().into();
    let thread = |tid: u32, state: char, flags: u64, pending: (u64, u64)| {
        let thread = process.join("task").join(tid.to_string());
        std::fs::create_dir_all(&thread).unwrap();
        std::fs::write(
            thread.join("stat"),
            format!("{tid} (a) b) {state} 1 4242 4242 0 0 {flags} 0 0 0 0 0 0 0 0 20 0 1 0 1"),
        )
        .unwrap();
        std::fs::write(
            thread.join("status"),
            format!(
                "Name:\ta\nSigPnd:\t{:016x}\nShdPnd:\t{:016x}\n",
                pending.0, pending.1
            ),
        )
        .unwrap();
        std::fs::write(thread.join("cmdline"), b"").unwrap();
    };
    let kill = 1 << (libc::SIGKILL - 1);
    let term = 1 << (libc::SIGTERM - 1);
    for (leader, other, expected) in [
        (('Z', 0, (0, 0)), None, SavedExecution::Ended),
        (('X', 0, (0, 0)), None, SavedExecution::Ended),
        (('D', 0x4, (0, 0)), None, SavedExecution::Ended),
        (('R', 0, (kill, 0)), None, SavedExecution::Ended),
        (('R', 0, (0, kill)), None, SavedExecution::Ended),
        (
            ('Z', 0x4, (0, 0)),
            Some(('R', 0x4, (0, 0))),
            SavedExecution::Ended,
        ),
        (
            ('Z', 0x4, (0, 0)),
            Some(('S', 0, (kill, 0))),
            SavedExecution::Ended,
        ),
        (
            ('Z', 0x4, (0, 0)),
            Some(('Z', 0, (0, 0))),
            SavedExecution::Ended,
        ),
        (
            ('Z', 0, (0, 0)),
            Some(('S', 0, (0, 0))),
            SavedExecution::Unchecked,
        ),
        (
            ('Z', 0, (0, 0)),
            Some(('S', 0, (term, term))),
            SavedExecution::Unchecked,
        ),
        (
            ('D', 0x4, (0, 0)),
            Some(('R', 0, (0, 0))),
            SavedExecution::Unchecked,
        ),
        (
            ('R', 0, (0, 0)),
            Some(('Z', 0, (0, 0))),
            SavedExecution::Unchecked,
        ),
        (('R', 0, (0, 0)), None, SavedExecution::Unchecked),
        (('D', 0, (0, 0)), None, SavedExecution::Unchecked),
    ] {
        let _ = std::fs::remove_dir_all(process.join("task"));
        thread(4242, leader.0, leader.1, leader.2);
        if let Some(other) = other {
            thread(4243, other.0, other.1, other.2);
        }
        assert_eq!(table.classify(&card), expected, "{leader:?} {other:?}");
    }
    // A live thread behind a zombie leader shows the arguments they share.
    let served = card.owned_codex_listener.clone().unwrap().socket;
    for (argv, expected) in [
        ("python\0worker\0".to_owned(), SavedExecution::Ended),
        (
            format!("codex\0app-server\0--listen\0unix://{}\0", served.display()),
            SavedExecution::Running,
        ),
    ] {
        std::fs::remove_dir_all(process.join("task")).unwrap();
        thread(4242, 'Z', 0x4, (0, 0));
        thread(4243, 'S', 0, (0, 0));
        std::fs::write(process.join("task/4243/cmdline"), &argv).unwrap();
        assert_eq!(table.classify(&card), expected, "{argv:?}");
    }
    // A thread already reaped is gone; the group is gone with its last one.
    std::fs::remove_dir_all(process.join("task")).unwrap();
    thread(4243, 'Z', 0, (0, 0));
    std::fs::create_dir_all(process.join("task/4242")).unwrap();
    assert_eq!(table.classify(&card), SavedExecution::Ended);
    std::fs::remove_dir_all(process.join("task")).unwrap();
    assert_eq!(table.classify(&card), SavedExecution::Ended);
    // A truncated status line proves nothing.
    thread(4242, 'Z', 0, (0, 0));
    std::fs::write(
        process.join("task/4242/stat"),
        b"4242 (codex) Z 1 4242 4242",
    )
    .unwrap();
    assert_eq!(table.classify(&card), SavedExecution::Unchecked);
    // The effective user decides, not the owner of the process directory,
    // which is root for a non-dumpable process of this user.
    thread(4242, 'R', 0, (0, 0));
    std::fs::write(process.join("status"), user(uid.wrapping_add(1))).unwrap();
    assert_eq!(table.classify(&card), SavedExecution::Ended);
    std::fs::write(process.join("status"), b"Name:\tcodex\n").unwrap();
    assert_eq!(table.classify(&card), SavedExecution::Unchecked);
    std::fs::write(process.join("status"), user(uid)).unwrap();
    let named = card.owned_codex_listener.clone().unwrap().socket;
    std::fs::write(
        process.join("cmdline"),
        format!("codex\0app-server\0--listen\0unix://{}\0", named.display()),
    )
    .unwrap();
    assert_eq!(table.classify(&card), SavedExecution::Running);
    std::fs::remove_dir_all(&process).unwrap();
    assert_eq!(table.classify(&card), SavedExecution::Ended);
    // A socket bound at the listener, or at a starting holder's control
    // endpoint, is live work; a different path that ends alike is not.
    let listener = card.owned_codex_listener.clone().unwrap().socket;
    let control = crate::daemon::holder_registry::socket(holders.path(), card.id);
    for (path, expected) in [
        (listener.clone(), SavedExecution::Running),
        (control, SavedExecution::Running),
        (
            format!("/elsewhere{}", listener.display()).into(),
            SavedExecution::Ended,
        ),
    ] {
        std::fs::write(
            processes.path().join("net/unix"),
            format!(
                "Num       RefCount Protocol Flags    Type St Inode Path\n\
                     0000000000000000: 00000002 00000000 00010000 0001 01 4242 {}\n",
                std::path::Path::new(&path).display()
            ),
        )
        .unwrap();
        assert_eq!(table.classify(&card), expected, "{}", path.display());
    }
    // Discovery evidence that cannot be authenticated is never absence.
    std::fs::write(
        crate::daemon::holder_registry::socket(holders.path(), card.id).with_extension("json"),
        b"{\"not\":\"a record\"}",
    )
    .unwrap();
    assert_eq!(
        live_processes.evidence(holders.path()).classify(&card),
        SavedExecution::Unchecked
    );
}

#[test]
fn ended_panes_stay_unchanged_and_live_unlisted_panes_report_recovery() {
    let holders = inspection_tempdir();
    #[cfg(target_os = "linux")]
    let retired = retained_card(current_boot());
    #[cfg(target_os = "macos")]
    let retired = retained_card(BootId::new("prior-retirement-boot"));
    let previous = retained_card(BootId::new("previous-boot"));
    let live = retained_card(current_boot());
    let held = retained_card(current_boot());
    let census = vec![
        (
            retired.id,
            owner(&retired, ended_process(), ended_process()),
        ),
        (live.id, owner(&live, running_process(), running_process())),
        (held.id, owner(&held, ended_process(), ended_process())),
    ];
    let evidence = evidence(holders.path(), census);
    let inventory = [held.clone()];
    let mut inspection = SourceInspection::default();
    let saved: Vec<_> = [&retired, &live, &previous, &held]
        .into_iter()
        .map(|source| {
            let kind = CardKind::Chat(source.clone());
            record_saved_pane(&mut inspection, &kind, false, &current_boot(), true);
            (crate::model::CardId::new(), kind)
        })
        .collect();
    record_ended_panes(&mut inspection, &saved, &evidence);
    assert_eq!(inspection.details.panes.len(), 4);
    for source in [&retired, &previous] {
        assert_eq!(
            inspection.details.panes[&source.id].outcome,
            SavedOutcome::Unchanged
        );
    }
    for source in [&retired, &live, &previous, &held] {
        if let Some((reason, recovery)) =
            saved_chat_problem(source, &inventory, &evidence, || Err("unqualified".into()))
        {
            inspection.stop(source.id, StoppedKind::Chat, &reason, recovery);
        }
    }
    assert_eq!(inspection.stopped.len(), 2);
    let running = inspection
        .stopped
        .iter()
        .find(|pane| pane.pane == live.id)
        .unwrap();
    assert_eq!(
        running.reason,
        format!(
            "Claude is still running outside cagents (pid {})",
            std::process::id()
        )
    );
    assert_eq!(
        running.recovery,
        "Stop that process, then open its tab; if the conversation doesn't reopen, the tab says what to do"
    );
    let held = inspection
        .stopped
        .iter()
        .find(|pane| pane.pane == held.id)
        .unwrap();
    assert_eq!(held.reason, "its conversation could not be confirmed");
    assert_eq!(held.recovery, CHAT_RECOVERY);
    assert!(saved_chat_problem(&live, &inventory, &evidence, || Ok(())).is_none());
}

#[test]
fn an_unnamed_pane_whose_actor_ended_unrecorded_reopens_stopped() {
    let holders = inspection_tempdir();
    let mut unrecorded = retained_card(current_boot());
    unrecorded.launch.session_id = None;
    let mut running = retained_card(current_boot());
    running.launch.session_id = None;
    let ended = owner(&unrecorded, ended_process(), ended_process());
    let census = vec![
        (unrecorded.id, ended.clone()),
        (
            running.id,
            owner(&running, running_process(), running_process()),
        ),
    ];
    let mut evidence = evidence(holders.path(), census);
    assert_eq!(
        evidence.classify_for_resume(&running),
        SavedExecution::Running
    );
    #[cfg(target_os = "macos")]
    {
        assert_eq!(
            evidence.classify_for_resume(&unrecorded),
            SavedExecution::Unchecked
        );
        let problem = saved_chat_problem(&unrecorded, &[], &evidence, || Err("unqualified".into()));
        assert_eq!(problem, Some((UNCHECKED.into(), CHAT_RECOVERY)));
        evidence.retired = Ok(vec![installed_retirement(ended)]);
        assert_eq!(
            evidence.classify_for_resume(&unrecorded),
            SavedExecution::Unchecked
        );
    }
    #[cfg(target_os = "linux")]
    {
        assert_eq!(
            evidence.classify_for_resume(&unrecorded),
            SavedExecution::Unrecorded
        );
        let (reason, recovery) = saved_chat_problem(&unrecorded, &[], &evidence, || {
            panic!("an ended unrecorded pane needs no qualification")
        })
        .unwrap();
        let mut inspection = SourceInspection::default();
        inspection.stop(unrecorded.id, StoppedKind::Chat, &reason, recovery);
        assert_eq!(
            inspection.stopped[0].reason,
            "ended before it recorded its conversation"
        );
        assert_eq!(
            inspection.stopped[0].recovery,
            "Choose Resume conversation in the new tab (+) menu to find a saved conversation, or start a new conversation"
        );
        assert!(
            saved_chat_problem(&running, &[], &evidence, || Err("unqualified".into())).is_some()
        );
        assert_eq!(
            saved_chat_problem(
                &unrecorded,
                std::slice::from_ref(&unrecorded),
                &evidence,
                || Err("unqualified".into())
            )
            .unwrap()
            .0,
            "its conversation could not be confirmed"
        );
        evidence.retired = Ok(vec![installed_retirement(ended)]);
        assert_eq!(
            evidence.classify_for_resume(&unrecorded),
            SavedExecution::Ended
        );
        evidence.retired = Err("unreadable".into());
        assert_eq!(
            evidence.classify_for_resume(&unrecorded),
            SavedExecution::Unchecked
        );
    }
}

#[test]
fn an_unnamed_pane_from_an_earlier_boot_needs_its_actors_retirement() {
    let holders = inspection_tempdir();
    let previous = BootId::new("previous-boot");
    let mut pane = retained_card(previous.clone());
    pane.launch.session_id = None;
    let process = crate::daemon::holder_registry::Process { pid: 42, start: 17 };
    let mut actor = owner(&pane, process.clone(), process);
    actor.boot = previous;
    let mut evidence = evidence(holders.path(), vec![(pane.id, actor.clone())]);

    assert_eq!(evidence.classify(&pane), SavedExecution::Ended);
    assert_eq!(
        evidence.classify_for_resume(&pane),
        SavedExecution::Unrecorded
    );
    let (reason, _) = saved_chat_problem(&pane, &[], &evidence, || {
        panic!("an unrecorded past actor should be reported before qualification")
    })
    .unwrap();
    assert_eq!(reason, "ended before it recorded its conversation");

    evidence.retired = Ok(vec![RetirementEvidence {
        owner: actor.clone(),
        installed: false,
        confirmed_session: None,
    }]);
    assert_eq!(
        evidence.classify_for_resume(&pane),
        SavedExecution::Unrecorded
    );
    evidence.retired = Ok(vec![installed_retirement(actor.clone())]);
    assert_eq!(evidence.classify_for_resume(&pane), SavedExecution::Ended);
    let kind = CardKind::Chat(pane.clone());
    let saved = [(crate::model::CardId::new(), kind)];
    let mut inspection = SourceInspection::default();
    record_saved_pane(&mut inspection, &saved[0].1, false, &current_boot(), true);
    evidence.retired = Ok(Vec::new());
    record_ended_panes(&mut inspection, &saved, &evidence);
    assert_ne!(
        inspection.details.panes[&pane.id].outcome,
        SavedOutcome::Unchanged
    );
    // Reopen authority belongs to the exact pane issued to the actor.
    evidence.census = Ok(vec![(TerminalId::new(), actor)]);
    evidence.retired = Ok(Vec::new());
    assert_eq!(evidence.classify_for_resume(&pane), SavedExecution::Ended);
    evidence.census = Ok(Vec::new());
    assert_eq!(evidence.classify_for_resume(&pane), SavedExecution::Ended);
}

#[test]
fn an_earlier_boot_pane_still_checks_current_discovery() {
    let holders = inspection_tempdir();
    let mut pane = retained_card(BootId::new("previous-boot"));
    pane.launch.session_id = None;
    let current = owner(&pane, running_process(), running_process());
    let scope = evidence(holders.path(), Vec::new());
    assert_eq!(scope.classify_for_resume(&pane), SavedExecution::Ended);
    let mut stale = current.clone();
    stale.boot = pane.proof.as_ref().unwrap().boot_id.clone();
    stale.create(holders.path()).unwrap();
    assert_eq!(scope.classify_for_resume(&pane), SavedExecution::Ended);
    stale.remove_record(holders.path()).unwrap();
    for invalid_boot in [BootId::new(""), BootId::new("x".repeat(129))] {
        stale.boot = invalid_boot;
        stale.create(holders.path()).unwrap();
        assert_eq!(scope.classify_for_resume(&pane), SavedExecution::Unchecked);
        stale.remove_record(holders.path()).unwrap();
    }
    current.create(holders.path()).unwrap();
    assert_eq!(
        scope.classify_for_resume(&pane),
        SavedExecution::Running,
        "a current exact discovery record must count before census registration"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn an_unnamed_pane_with_mixed_boot_owners_needs_their_retirements() {
    let holders = inspection_tempdir();
    let mut pane = retained_card(current_boot());
    pane.launch.session_id = None;
    let current = owner(&pane, ended_process(), ended_process());
    let mut earlier = current.clone();
    earlier.boot = BootId::new("previous-boot");
    let mut scope = evidence(
        holders.path(),
        vec![(pane.id, current.clone()), (pane.id, earlier.clone())],
    );
    scope.retired = Ok(vec![installed_retirement(current.clone())]);
    assert_eq!(scope.classify(&pane), SavedExecution::Ended);
    assert_eq!(scope.classify_for_resume(&pane), SavedExecution::Unrecorded);
    scope.retired = Ok(vec![
        installed_retirement(current),
        installed_retirement(earlier.clone()),
    ]);
    assert_eq!(scope.classify_for_resume(&pane), SavedExecution::Ended);
    let alias = owner(&pane, ended_process(), ended_process());
    scope
        .census
        .as_mut()
        .unwrap()
        .push((TerminalId::new(), alias));
    assert_eq!(scope.classify_for_resume(&pane), SavedExecution::Ended);

    let running = owner(&pane, running_process(), running_process());
    scope.census = Ok(vec![(pane.id, running), (pane.id, earlier.clone())]);
    assert_eq!(scope.classify_for_resume(&pane), SavedExecution::Running);
    pane.proof.as_mut().unwrap().boot_id = earlier.boot;
    assert_eq!(scope.classify_for_resume(&pane), SavedExecution::Running);
    scope.census.as_mut().unwrap()[0].0 = TerminalId::new();
    assert_eq!(scope.classify_for_resume(&pane), SavedExecution::Running);
}

#[test]
#[cfg(target_os = "linux")]
fn an_unnamed_pane_checks_an_actor_visible_before_census_registration() {
    let holders = inspection_tempdir();
    let mut pane = retained_card(current_boot());
    pane.launch.session_id = None;
    let registered = owner(&pane, ended_process(), ended_process());
    let discovered = owner(&pane, ended_process(), ended_process());
    discovered.create(holders.path()).unwrap();
    let mut scope = evidence(holders.path(), vec![(pane.id, registered.clone())]);
    scope.retired = Ok(vec![installed_retirement(registered)]);
    assert_eq!(scope.classify_for_resume(&pane), SavedExecution::Unrecorded);
}

#[test]
fn exhausted_budget_omits_checked_panes_and_cold_terminals() {
    let live = retained_card(current_boot());
    let checked = retained_card(current_boot());
    let cold = crate::terminal_ipc::TerminalDescriptor::relaunchable(
        TerminalId::new(),
        live.launch.recipe.clone(),
        None,
    )
    .session;
    let panes = vec![
        (crate::model::CardId::new(), CardKind::Chat(live.clone())),
        (crate::model::CardId::new(), CardKind::Chat(checked.clone())),
        (crate::model::CardId::new(), CardKind::Terminal(cold)),
    ];
    let mut inspection = SourceInspection::default();
    stop_unchecked(
        &mut inspection,
        &panes,
        &HashSet::from([checked.id]),
        &current_boot(),
    );
    assert_eq!(inspection.stopped.len(), 1);
    assert_eq!(inspection.stopped[0].pane, live.id);
    assert_eq!(inspection.stopped[0].reason, UNCHECKED);
}

#[test]
fn census_and_process_scan_failures_reopen_only_the_unchecked_pane_stopped() {
    let holders = inspection_tempdir();
    let card = retained_card(current_boot());
    for reason in [
        "Cannot enumerate processes",
        "The retained actor census exceeds its inspection bound",
        "exceeded its bounded budget",
    ] {
        let mut evidence = evidence(holders.path(), Vec::new());
        evidence.census = Err(reason.into());
        let (reason, recovery) =
            saved_chat_problem(&card, &[], &evidence, || Err("unqualified".into())).unwrap();
        let mut inspection = SourceInspection::default();
        inspection.stop(card.id, StoppedKind::Chat, &reason, recovery);
        assert_eq!(inspection.stopped[0].pane, card.id);
        assert_eq!(inspection.stopped[0].reason, UNCHECKED);
    }
}

#[test]
fn replacing_only_the_ui_does_not_require_resuming_a_live_actor() {
    let mut live = session();
    live.launch.session_id = None;
    validate_live_chat(&live, false).unwrap();
    assert!(validate_live_chat(&live, true).is_err());
    qualify_with_mode(
        &live,
        std::slice::from_ref(&live),
        live.proof.as_ref().unwrap(),
        false,
        |_| panic!("an exact current actor needs no replacement"),
    )
    .unwrap();
}

#[test]
fn paired_codex_issued_recipe_and_exact_execution_are_qualified_separately() {
    let mut live = session();
    live.launch.provider = Provider::Codex;
    live.launch.recipe.program = "codex".into();
    let recipe = live.launch.terminal_recipe().unwrap();
    let proof = live.proof.clone().unwrap();
    let mut paired =
        crate::terminal_ipc::TerminalDescriptor::relaunchable(live.id, recipe.clone(), None)
            .session;
    paired.continuity = crate::model::TerminalContinuity::Live {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    };
    live.terminal = Some(Box::new(paired));
    validate_live_chat(&live, true).unwrap();
    qualify(&live, std::slice::from_ref(&live), &proof, |_| {
        panic!("current pair")
    })
    .unwrap();
    for launch in [
        live.launch.recipe.clone(),
        LaunchRecipe::shell("/tmp".into()).unwrap(),
    ] {
        live.terminal.as_mut().unwrap().launch = launch;
        validate_live_chat(&live, true).unwrap();
        qualify(&live, std::slice::from_ref(&live), &proof, |_| {
            panic!("current pair")
        })
        .unwrap();
        let mut changed = live.clone();
        changed
            .terminal
            .as_mut()
            .unwrap()
            .launch
            .environment
            .insert("CODEX_HOME".into(), "/another".into());
        assert!(qualify(&live, &[changed], &proof, |_| panic!("same daemon source")).is_err());
    }
}

#[test]
fn exact_live_actor_can_supply_a_previously_unobserved_thread_identity() {
    let live = session();
    let mut saved = live.clone();
    saved.launch.session_id = None;
    qualify(
        &saved,
        std::slice::from_ref(&live),
        live.proof.as_ref().unwrap(),
        |_| panic!("current exact actor needs no lineage resolution"),
    )
    .unwrap();
    let mut changed = live.clone();
    changed
        .launch
        .recipe
        .environment
        .insert("ACCOUNT_SECRET".into(), "never print this".into());
    let error = qualify(&saved, &[changed], live.proof.as_ref().unwrap(), |_| {
        panic!("not a recovery request")
    })
    .unwrap_err();
    assert!(!error.contains("never print this"));
}

#[test]
fn supplied_thread_must_match_the_authenticated_live_actor() {
    let live = session();
    let mut supplied = live.clone();
    supplied.launch.session_id = Some("22222222-2222-4222-8222-222222222222".into());
    assert!(
        qualify(
            &supplied,
            std::slice::from_ref(&live),
            live.proof.as_ref().unwrap(),
            |_| panic!("same-proof requests cannot invent a thread identity"),
        )
        .is_err()
    );
}

#[test]
fn known_thread_cannot_be_qualified_by_unidentified_inventory() {
    let saved = session();
    let mut unidentified = saved.clone();
    unidentified.launch.session_id = None;
    assert!(
        qualify(
            &saved,
            &[unidentified],
            saved.proof.as_ref().unwrap(),
            |_| panic!("a current known identity cannot be erased")
        )
        .is_err()
    );
}

#[test]
fn old_proof_requires_authenticated_resolution_and_exact_current_inventory() {
    let saved = session();
    let mut current = saved.clone();
    current.proof.as_mut().unwrap().host_incarnation = HostIncarnation::new("new-actor");
    qualify(
        &saved,
        std::slice::from_ref(&current),
        current.proof.as_ref().unwrap(),
        |_| Ok(current.clone()),
    )
    .unwrap();
    let mut altered = current.clone();
    altered
        .launch
        .recipe
        .arguments
        .push("--different-account".into());
    assert!(
        qualify(
            &saved,
            std::slice::from_ref(&altered),
            current.proof.as_ref().unwrap(),
            |_| Ok(altered.clone())
        )
        .is_err()
    );
}

#[test]
fn already_corrupted_77_published_resume_argv_cannot_qualify_a_saved_pane() {
    let saved = session();
    let mut current = saved.clone();
    current.launch.recipe.arguments.extend([
        "--resume".into(),
        "11111111-1111-4111-8111-111111111111".into(),
    ]);
    assert!(
        qualify(
            &saved,
            &[current],
            saved.proof.as_ref().unwrap(),
            |_| panic!("same proof cannot authorize recipe drift")
        )
        .is_err()
    );
}

#[test]
fn terminal_source_requires_exact_recipe_and_authenticated_lineage() {
    let chat = session();
    let proof = chat.proof.unwrap();
    let mut descriptor =
        crate::terminal::ipc::TerminalDescriptor::relaunchable(chat.id, chat.launch.recipe, None);
    descriptor.session.continuity = crate::model::TerminalContinuity::Live {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    };
    let saved = descriptor.session.clone();
    qualify_terminal(&saved, &[descriptor.clone()], &proof).unwrap();
    descriptor.session.resume_hint = Some("observed-agent-inside-original-shell".into());
    qualify_terminal(&saved, &[descriptor.clone()], &proof).unwrap();
    let mut detached = saved.clone();
    detached.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    };
    qualify_terminal(&detached, &[descriptor.clone()], &proof).unwrap();
    for field in 0..5 {
        let mut changed = descriptor.clone();
        match field {
            0 => changed.session.launch.working_directory = "/another".into(),
            1 => {
                changed
                    .session
                    .launch
                    .unset_environment
                    .insert("ACCOUNT".into());
            }
            2 => changed.session.transcript_path = Some("/another/transcript".into()),
            3 => changed.session.id = crate::model::TerminalId::new(),
            _ => {
                changed.session.owned_codex_listener = Some(crate::chat::OwnedCodexListener {
                    socket: "/another/socket".into(),
                    allocator: proof.clone(),
                })
            }
        }
        assert!(
            qualify_terminal(&saved, &[changed], &proof).is_err(),
            "immutable field {field}"
        );
    }
    descriptor
        .session
        .launch
        .environment
        .insert("ACCOUNT".into(), "different".into());
    assert!(qualify_terminal(&saved, &[descriptor.clone()], &proof).is_err());
    descriptor.session.launch = saved.launch.clone();
    let mut replacement = proof.clone();
    replacement.host_incarnation = HostIncarnation::new("replacement");
    descriptor.session.continuity = crate::model::TerminalContinuity::Live {
        host_session_id: replacement.host_session_id.clone(),
        boot_id: replacement.boot_id.clone(),
        host_incarnation: replacement.host_incarnation.clone(),
    };
    assert!(qualify_terminal(&saved, &[descriptor.clone()], &replacement).is_err());
    descriptor.upgrade_sources.push(detached);
    qualify_terminal(&saved, &[descriptor.clone()], &replacement).unwrap();
    descriptor.upgrade_sources[0]
        .launch
        .environment
        .insert("ACCOUNT".into(), "another".into());
    assert!(qualify_terminal(&saved, &[descriptor], &replacement).is_err());
}

#[test]
fn a_pane_held_by_several_saved_windows_is_one_outcome() {
    let mut inspection = SourceInspection::default();
    let pane = TerminalId::new();
    for _ in 0..3 {
        inspection.stop(
            pane,
            StoppedKind::Chat,
            "its conversation could not be confirmed",
            CHAT_RECOVERY,
        );
    }
    assert_eq!(inspection.stopped.len(), 1);
    assert_eq!(inspection.stopped[0].pane, pane);
}

#[test]
fn a_proofless_pane_ends_only_when_every_owner_it_had_is_retired() {
    let holders = inspection_tempdir();
    let mut card = session();
    card.proof = None;
    let ended = owner(&card, ended_process(), ended_process());
    let mut earlier = ended.clone();
    earlier.boot = BootId::new("previous-boot");
    let running = owner(&card, running_process(), running_process());

    let mut retired = evidence(
        holders.path(),
        vec![(card.id, ended.clone()), (card.id, earlier.clone())],
    );
    retired.retired = Ok(vec![
        installed_retirement(ended.clone()),
        installed_retirement(earlier.clone()),
    ]);
    assert_eq!(retired.classify(&card), ABSENT_WITHOUT_RECEIPT);

    // A recorded retirement is required for every owner, in any boot.
    let mut unrecorded = evidence(
        holders.path(),
        vec![(card.id, ended.clone()), (card.id, earlier.clone())],
    );
    unrecorded.retired = Ok(vec![installed_retirement(ended.clone())]);
    assert_eq!(unrecorded.classify(&card), SavedExecution::Unproved);

    // A retirement record does not outweigh a process that remains.
    let mut alive = evidence(
        holders.path(),
        vec![(card.id, ended.clone()), (card.id, running.clone())],
    );
    alive.retired = Ok(vec![
        installed_retirement(ended.clone()),
        installed_retirement(running),
    ]);
    assert_eq!(alive.classify(&card), SavedExecution::Running);

    // No census owner is no evidence of what ran the pane.
    let mut unknown = evidence(holders.path(), Vec::new());
    unknown.retired = Ok(vec![installed_retirement(ended.clone())]);
    assert_eq!(unknown.classify(&card), SavedExecution::Unproved);

    // An unreadable retirement table proves nothing.
    let mut unreadable = evidence(holders.path(), vec![(card.id, ended.clone())]);
    unreadable.retired = Err("unreadable".into());
    assert_eq!(unreadable.classify(&card), SavedExecution::Unchecked);

    // Only a retained Claude pane has an owner roster; an incomplete proof
    // is not the absence of one.
    let mut codex = card.clone();
    codex.launch.provider = Provider::Codex;
    assert_eq!(
        LiveProcesses::new()
            .evidence(holders.path())
            .classify(&codex),
        SavedExecution::Ended,
        "a proofless Codex pane uses kernel evidence without a Claude census"
    );
    let mut incomplete = card.clone();
    incomplete.proof = Some(HostSessionProof {
        host_session_id: HostSessionId::new(""),
        boot_id: current_boot(),
        host_incarnation: HostIncarnation::new("actor"),
    });
    assert_eq!(retired.classify(&incomplete), SavedExecution::Unproved);
}

#[test]
fn a_codex_pane_relisted_under_a_newer_proof_names_that_live_conversation() {
    let root = inspection_tempdir();
    let saved = codex_card(root.path(), NativeContinuity::ReconnectOnly);
    let current = HostSessionProof {
        host_session_id: HostSessionId::new("current"),
        boot_id: current_boot(),
        host_incarnation: HostIncarnation::new("current"),
    };
    let mut live = saved.clone();
    live.proof = Some(current.clone());
    let inventory = [live.clone()];
    assert!(relisted_codex_conversation(
        &saved, &inventory, &current, false
    ));

    // The pane's own proof, an incomplete proof or a missing one is not
    // an older issued identity of a relisted conversation.
    assert!(!relisted_codex_conversation(
        &live, &inventory, &current, false
    ));
    let mut proofless = saved.clone();
    proofless.proof = None;
    assert!(!relisted_codex_conversation(
        &proofless, &inventory, &current, false
    ));

    // Every other issued field must be identical.
    for change in 0..4 {
        let mut other = live.clone();
        match change {
            0 => other.launch.session_id = Some(uuid::Uuid::new_v4().to_string()),
            1 => other.launch.recipe.working_directory = "/elsewhere".into(),
            2 => other.owned_codex_listener.as_mut().unwrap().allocator = current.clone(),
            _ => {
                other.terminal = Some(Box::new(
                    crate::terminal_ipc::TerminalDescriptor::relaunchable(
                        other.id,
                        other.launch.recipe.clone(),
                        None,
                    )
                    .session,
                ))
            }
        }
        assert!(
            !relisted_codex_conversation(&saved, &[other], &current, false),
            "change {change}"
        );
    }
    // Two listings are ambiguous, and a listing under another proof is
    // not the source's current work.
    assert!(!relisted_codex_conversation(
        &saved,
        &[live.clone(), live.clone()],
        &current,
        false
    ));
    let mut foreign = live.clone();
    foreign.proof.as_mut().unwrap().host_incarnation = HostIncarnation::new("foreign");
    assert!(!relisted_codex_conversation(
        &saved,
        &[foreign],
        &current,
        false
    ));
    // A retained Claude pane keeps its exact recovery contract.
    let claude = retained_card(current_boot());
    let mut relisted = claude.clone();
    relisted.proof = Some(current.clone());
    assert!(!relisted_codex_conversation(
        &claude,
        &[relisted],
        &current,
        false
    ));
}

#[test]
fn only_a_process_given_the_listener_to_serve_is_its_provider() {
    let socket = Path::new("/tmp/cagents-codex-x/control.sock");
    for provider in [
        &b"codex\0app-server\0--listen\0unix:///tmp/cagents-codex-x/control.sock\0"[..],
        b"codex\0app-server\0--listen=unix:///tmp/cagents-codex-x/control.sock\0",
    ] {
        assert!(serves_listener(socket, provider));
    }
    // Naming the directory, or even the socket, is not serving it.
    for other in [
        &b"ls\0/tmp/cagents-codex-x\0"[..],
        b"tail\0unix:///tmp/cagents-codex-x/control.sock\0",
        b"codex\0--listen\0unix:///tmp/cagents-codex-x/control.sock.old\0",
    ] {
        assert!(!serves_listener(socket, other));
    }
}

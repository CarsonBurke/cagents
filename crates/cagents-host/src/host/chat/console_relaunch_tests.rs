//! A fake old console exits on daemon EOF while a real retained actor keeps
//! its slow fixture provider running. The replacement never resends its turn.
#[cfg(target_os = "linux")]
pub(in crate::host) use super::console_relaunch::fail_after_for_test;
use super::*;
use crate::digest::sha256_hex;
use crate::{
    agent_execution::{Destination, HostedSession, Origin, Spec, State, Submit, Surface, Target},
    model::{CardId, CardKind, HostIncarnation, HostSessionId, LaunchRecipe, ProjectKind},
    workspace_model::{
        ModelEdit,
        views::{Pane, Scope},
    },
};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn daemon_eof_relaunches_only_the_console_and_keeps_its_running_turn() {
    run_case(None, false, WayOut::Restart);
}

#[test]
#[cfg(target_os = "linux")]
fn ready_rollback_restarts_only_the_source_console_and_keeps_its_running_turn() {
    run_case(None, true, WayOut::Restart);
}

#[test]
#[cfg(target_os = "linux")]
fn interrupted_rollback_recovers_the_exact_unpaired_console_from_its_journal() {
    run_case(Some("unpair"), true, WayOut::Restart);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn console_replacement_recovers_a_crash_after_unpair_ack() {
    run_case(Some("unpair"), false, WayOut::Restart);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn console_replacement_recovers_spawn_before_its_holder_receipt_is_saved() {
    run_case(Some("spawn"), false, WayOut::Restart);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn console_replacement_recovers_pair_ack_before_registry_commit() {
    run_case(Some("pair"), false, WayOut::Restart);
}

/// The daemon that finishes a replacement can be of another version than the
/// one that began it, and starts its own CLI.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn another_version_finishes_a_console_replacement_that_started_nothing() {
    run_case(Some("unpair"), false, WayOut::OtherVersion);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn another_version_replaces_the_console_a_replacement_started() {
    run_case(Some("spawn"), false, WayOut::OtherVersion);
}

/// Opening its pane is how a person brings a held agent back without
/// restarting anything.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn opening_the_pane_of_a_held_agent_reconnects_its_console() {
    run_case(Some("unpair"), false, WayOut::Reopen);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn opening_the_pane_of_a_held_agent_pairs_the_console_it_already_started() {
    run_case(Some("spawn"), false, WayOut::Reopen);
}

/// The console that exited with the old daemon is still listed when nothing
/// could replace it, as when the matched CLI is missing.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn opening_the_pane_of_a_held_agent_replaces_the_console_that_exited() {
    run_case(Some("close"), false, WayOut::Reopen);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn opening_the_pane_of_a_held_agent_on_a_linked_device_reconnects_its_console() {
    run_case(Some("close"), false, WayOut::ReopenLinked);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn closing_a_held_agent_ends_its_hold_when_nothing_replaced_its_console() {
    run_case(
        Some("close"),
        false,
        WayOut::Close {
            helper_died: false,
            console: Console::Attached,
        },
    );
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn closing_a_held_agent_ends_its_hold_and_its_provider() {
    run_case(
        Some("unpair"),
        false,
        WayOut::Close {
            helper_died: false,
            console: Console::Attached,
        },
    );
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn closing_a_held_agent_ends_the_console_it_never_paired() {
    run_case(
        Some("spawn"),
        false,
        WayOut::Close {
            helper_died: false,
            console: Console::Attached,
        },
    );
}

/// What its pane's Close submits once the person agreed to end the agent.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn closing_the_pane_of_a_held_agent_ends_its_hold_and_its_provider() {
    run_case(Some("unpair"), false, WayOut::ClosePane);
}

/// Its helper leaves no receipt when it is killed, so the Close settles what
/// is left of it, and with that the hold.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn closing_a_held_agent_whose_helper_died_ends_its_hold() {
    run_case(
        Some("unpair"),
        false,
        WayOut::Close {
            helper_died: true,
            console: Console::Attached,
        },
    );
}

/// The replacement a failed reconnection started outlives the helper it was
/// for, so the Close ends it too.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn closing_a_held_agent_whose_helper_died_ends_the_console_it_started() {
    run_case(
        Some("spawn"),
        false,
        WayOut::Close {
            helper_died: true,
            console: Console::Attached,
        },
    );
}

/// With no worker left here to ask, the relaunch record says that the console
/// closed.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn closing_an_agent_whose_helper_died_accepts_a_console_recorded_closed() {
    run_case(
        Some("unpair"),
        false,
        WayOut::Close {
            helper_died: true,
            console: Console::Unattached,
        },
    );
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn closing_an_agent_whose_helper_died_refuses_while_its_console_runs_unattached() {
    run_case(
        Some("spawn"),
        false,
        WayOut::Close {
            helper_died: true,
            console: Console::Unattached,
        },
    );
}

/// A killed console leaves no receipt, which must not strand a Close that has
/// already stopped the provider.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn closing_a_held_agent_accepts_a_console_that_was_killed() {
    run_case(
        Some("spawn"),
        false,
        WayOut::Close {
            helper_died: false,
            console: Console::Killed,
        },
    );
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn closing_a_held_agent_accepts_a_helper_and_console_that_were_killed() {
    run_case(
        Some("spawn"),
        false,
        WayOut::Close {
            helper_died: true,
            console: Console::Killed,
        },
    );
}

/// The daemon that starts next finds no worker and no receipt for a console
/// that was killed, only a helper whose provider still works.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_console_killed_before_the_daemon_changed_is_replaced() {
    run_case(None, false, WayOut::ReplaceKilled);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn closing_a_held_agent_accepts_a_console_killed_before_the_daemon_changed() {
    run_case(
        Some("close"),
        false,
        WayOut::Close {
            helper_died: false,
            console: Console::KilledEarlier,
        },
    );
}

/// Everything of the agent was killed with the daemon and the computer stayed
/// on, so nothing but the process table says that its console ended.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_run_killed_with_its_provider_and_console_goes_on_with_one_new_console() {
    run_case(None, false, WayOut::GoOn(Left::Nothing));
}

/// A console whose daemon is gone exits by itself, and its holder keeps how.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_run_whose_console_exited_with_the_daemon_goes_on_with_one_new_console() {
    run_case(None, false, WayOut::GoOn(Left::Exited));
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_console_that_outlived_its_provider_is_not_replaced_until_it_ends() {
    run_case(None, false, WayOut::GoOn(Left::Running));
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_terminal_agent_whose_provider_keeps_failing_can_be_prompted_again() {
    prompt_after_failures(Surface::Terminal);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_chat_agent_whose_provider_keeps_failing_can_be_prompted_again() {
    prompt_after_failures(Surface::Chat);
}

/// Its provider dies by itself in two turns, under a daemon that keeps running.
/// Each prompt after that opens the conversation again, with one new console
/// for an agent that has one.
fn prompt_after_failures(surface: Surface) {
    use super::super::agent_execution::{mailbox::Courier, process, registry};
    use crate::agent_execution::{Authority, Operation};

    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = fixture_root("new/cagents") else {
        return;
    };
    super::retained_actor_tests::install_provider(&root.join("bin/claude"));
    executable(&root.join("new/cagents"), CONSOLE_PROGRAM);
    fs::write(root.join("persist-history"), "").unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    fs::write(root.join("console-lock-path"), paths.lock.to_str().unwrap()).unwrap();
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("console-fixture"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new("only"),
    };
    let lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let mut model = super::super::model::Registry::at(&root.join("registry.sqlite3")).unwrap();
    model
        .apply(&ModelEdit::OpenProject {
            repository: root.join("project"),
            name: "Console fixture".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let mut state = HostState::new(proof);
    state.enable_holder_recovery();
    state.install_model(model);
    let host = Arc::new(HostLock::new(state));
    let notifications = notified(&host);
    let courier = Courier::start(&host).unwrap();
    let registry = registry(&host).unwrap();
    let consoles = usize::from(surface == Surface::Terminal);
    let new = Destination::New(Spec {
        provider: Provider::Claude,
        account: None,
        target: Target {
            repository: root.join("project"),
            directory: root.join("project"),
            placement: None,
        },
        surface,
        model: None,
        permission_mode: None,
        reasoning_effort: None,
    });
    let mut last: Option<crate::agent_execution::Run> = None;
    let mut ended_consoles: Vec<crate::daemon::holder_registry::Record> = Vec::new();
    for (turn, fails) in [(1, true), (2, true), (3, false)] {
        if fails {
            fs::write(root.join("stop-on-prompt"), "").unwrap();
        }
        let text = format!("Turn {turn}");
        let run = match &last {
            None => {
                let new = Submit {
                    name: None,
                    destination: new.clone(),
                    prompt: text.clone(),
                    idempotency_key: text,
                };
                super::super::agent_execution::submit(&host, &Authority::default(), new)
                    .unwrap()
                    .run
                    .id
            }
            Some(last) => submit_after(&host, last.agent, &text, last),
        };
        let ended = run_ended(&registry, &root, run);
        let agent = ended.agent;
        assert_eq!(ended.state == State::Succeeded, !fails, "{ended:?}");
        let lines = |name: &str| {
            fs::read_to_string(root.join(name)).map_or(0, |written| written.lines().count())
        };
        assert_eq!(
            (lines("prompts"), lines("launches")),
            (turn, turn),
            "{ended:?}"
        );
        wait(
            || lines("new-views") == turn * consoles,
            "the agent has not one console for each process",
        );
        let bound = registry.lock().unwrap().agent(agent).unwrap();
        assert_eq!(bound.console.is_some(), surface == Surface::Terminal);
        for holder in &ended_consoles {
            assert!(holder.root.exited(), "an old console still runs");
        }
        if let Some(console) = bound.console {
            assert_eq!(bound.session.unwrap().id(), console.id);
            let state = host.lock().unwrap();
            let handle = &state.terminals[&console.id].handle;
            ended_consoles.push(handle.holder_identity().unwrap().clone());
        }
        last = Some(ended);
    }
    drop(courier);
    process(
        &host,
        Authority::default(),
        Operation::Close(last.unwrap().agent),
    )
    .unwrap();
    drop((notifications, host, lease));
}

/// How an agent whose console could not reconnect stops being held.
#[derive(Clone, Copy, PartialEq)]
enum WayOut {
    Restart,
    /// As above, once another version of cagents is installed.
    OtherVersion,
    Reopen,
    /// From a window on another device, which asks this one to recover it.
    ReopenLinked,
    Close {
        helper_died: bool,
        console: Console,
    },
    /// From its pane rather than by its ID.
    ClosePane,
    /// Nothing stops it from reconnecting, though its console was killed.
    ReplaceKilled,
    /// Its provider was killed with the daemon, and its run goes on by itself.
    GoOn(Left),
}

/// What the daemon and the provider left of the console when they were killed.
#[derive(Clone, Copy, PartialEq)]
enum Left {
    Nothing,
    Exited,
    Running,
}

/// What a Close of a held agent finds of its console.
#[derive(Clone, Copy, PartialEq)]
enum Console {
    /// The worker the failed reconnection left in this daemon.
    Attached,
    /// That worker, after its holder and everything in it was killed.
    Killed,
    /// No worker in this daemon.
    Unattached,
    /// No worker either, as it was killed before this daemon started.
    KilledEarlier,
}

/// Only the agent whose console failed waits: the daemon is Ready, its
/// accepted run is still its provider's, and nothing else is refused.
fn assert_only_the_agent_is_held(
    host: &SharedHost,
    registry: &super::super::agent_execution::SharedRegistry,
    root: &Path,
    id: TerminalId,
    agent: crate::model::AgentId,
    run: crate::model::RunId,
) {
    use crate::terminal_ipc::StartupState;
    let request = super::super::client::process_request;
    assert_eq!(host.startup_state(), StartupState::Ready);
    {
        let state = host.lock().unwrap();
        assert!(state.startup_recovery().is_none());
        assert_eq!(state.held_agent(id).unwrap().agent, Some(agent));
        // It keeps its place, as its provider still runs.
        assert_eq!(super::capacity::usage(&state), 1);
        // The updater compares what this daemon records with what it lists.
        assert!(state.listed_terminals().all(|listed| listed != id));
    }
    let retained = retained_actor::retained_runs(host);
    registry
        .lock()
        .unwrap()
        .interrupt_unproven_agent_runs_except(2, &retained)
        .unwrap();
    assert_eq!(
        registry.lock().unwrap().agent_run(run).unwrap().state,
        State::Running,
        "a console failure must not interrupt the run its provider still owns"
    );

    // Its pane is still that agent's, or a window would offer no way to
    // reconnect it and closing the agent would leave the pane behind.
    {
        let registry = registry.lock().unwrap();
        let model = registry.model().unwrap();
        let held = registry.agent(agent).unwrap();
        let card = CardId::from_uuid(agent.as_uuid());
        let pane = model
            .views
            .iter()
            .flat_map(|view| &view.panes)
            .find(|pane| pane.id == card)
            .unwrap();
        assert!(
            crate::workspace_model::views::ManagedDisplayIndex::new(&model)
                .permits_projection(&held, pane),
            "the pane shows {:?}, but its agent records {:?}",
            pane.kind,
            held.console
        );
    }

    // Windows are told that only its console is disconnected and why, and not
    // that its conversation was cut off, which it was not.
    {
        use super::super::unfinished;
        let working = {
            let state = host.lock().unwrap();
            let held = state.held_agent(id).unwrap();
            assert_eq!(held.title.as_deref(), Some("Keep this title"));
            held.sources.last().unwrap().clone()
        };
        let (record, _writer) = unfinished::Handle::at(&root.join("chats.sqlite3")).unwrap();
        host.services().set_unfinished(Some(record.clone()));
        unfinished::activity(host, &working, crate::agent::ActivityState::Working);
        unfinished::restored(host);
        let told = record.chats(host);
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0].session, id);
        assert_eq!(told[0].title.as_deref(), Some("Keep this title"));
        assert_eq!(
            told[0].fact.kind,
            crate::chat::unfinished::CONSOLE_DISCONNECTED
        );
        assert!(told[0].fact.detail.is_some());
        assert!(!told[0].fact.unfinished);
        host.services().set_unfinished(None);
    }

    host.lock().unwrap().register_client(7);
    let shell = |id| {
        crate::terminal_ipc::TerminalDescriptor::relaunchable(
            id,
            LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: vec!["-c".into(), "exec sleep 1000".into()],
                working_directory: root.join("project"),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            None,
        )
        .session
    };
    let healthy = TerminalId::new();
    let spawn = |id| ClientRequest::Spawn {
        session: shell(id),
        options: Default::default(),
    };
    request(host, 7, spawn(healthy)).unwrap();
    request(
        host,
        7,
        ClientRequest::Input {
            terminal_id: healthy,
            bytes: b"typed".to_vec(),
        },
    )
    .unwrap();
    request(
        host,
        7,
        ClientRequest::ShutdownTerminal {
            terminal_id: healthy,
        },
    )
    .unwrap();

    // A window takes a listed terminal for its pane's, and would save the pane
    // as one that ended under this daemon.
    {
        use super::super::state::inventory;
        assert!(
            inventory::list(host, 7)
                .iter()
                .all(|row| row.session.id != id)
        );
        let (page, _) = inventory::next_page(host, 7, None, usize::MAX).unwrap();
        assert!(page.iter().all(|row| row.session.id != id));
    }

    // A window that reconnects resumes its panes by itself. It must not take
    // what is left of the console for one that merely exited.
    let (resumed, _) = super::super::client::prepare_resume(
        host,
        7,
        vec![crate::terminal_ipc::ResumeCursor {
            terminal_id: id,
            generation: 0,
            event_sequence: 0,
        }],
        &host.proof().clone(),
        1,
        crate::terminal_ipc::PROTOCOL_VERSION,
        None,
    )
    .unwrap();
    assert!(resumed.is_empty());

    // Opening its conversation is a way out, so only what needs the console
    // it lacks is refused.
    let conversation = {
        let state = host.lock().unwrap();
        let held = state.held_agent(id).unwrap();
        held.sources.last().unwrap().clone()
    };
    super::super::recovery_admission::admit(
        host,
        &ClientRequest::ChatAttach {
            session: conversation,
        },
    )
    .unwrap();
    let typed = ClientRequest::Input {
        terminal_id: id,
        bytes: b"typed".to_vec(),
    };
    let refused = super::super::recovery_admission::admit(host, &typed).unwrap_err();
    assert!(refused.message.contains("console could not reconnect"));

    // The console and its conversation share this ID, which its relaunch owns.
    let refused = request(host, 7, spawn(id)).unwrap_err();
    assert!(
        refused
            .message
            .contains(&format!("cagents agent close {agent}")),
        "{}",
        refused.message
    );
    assert!(!refused.retryable);
    let project = ModelEdit::CloseProject {
        repository: root.join("project"),
    };
    let refused =
        request(host, 7, ClientRequest::ApplyWorkspaceEdit { edit: project }).unwrap_err();
    assert!(refused.message.contains("console could not reconnect"));
}

pub(in crate::host) fn wait(mut ready: impl FnMut() -> bool, message: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ready() {
        assert!(Instant::now() < deadline, "{message}");
        thread::sleep(Duration::from_millis(10));
    }
}

pub(in crate::host) fn executable(path: &Path, source: &str) {
    fs::write(path, source).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

/// Starts what a retained run's outcome is announced through, without which it
/// is never settled.
pub(in crate::host) fn notified(host: &SharedHost) -> super::super::notifications::Broker {
    let notifications = super::super::notifications::Broker::start(
        host,
        crate::notifications::Application::Cagents,
    )
    .unwrap();
    host.services()
        .set_notifications(Some(notifications.handle()));
    notifications
}

pub(in crate::host) fn run_ended(
    registry: &super::super::agent_execution::SharedRegistry,
    root: &Path,
    run: crate::model::RunId,
) -> crate::agent_execution::Run {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let found = registry.lock().unwrap().agent_run(run).unwrap();
        if !matches!(
            found.state,
            State::Accepted | State::Running | State::Waiting
        ) {
            return found;
        }
        let read = |name| fs::read_to_string(root.join(name)).unwrap_or_default();
        assert!(
            Instant::now() < deadline,
            "the run never ended: {found:?}\nlaunches {}\nprompts {}\nviews {}\n{}",
            read("launches"),
            read("prompts"),
            read("new-views"),
            read("provider-trace.jsonl"),
        );
        thread::sleep(Duration::from_millis(10));
    }
}

/// Sends `agent` a prompt after its run `last`, as a person who saw how that
/// ended. One that can't start is still accepted, and its run says why.
pub(in crate::host) fn submit_after(
    host: &SharedHost,
    agent: crate::model::AgentId,
    text: &str,
    last: &crate::agent_execution::Run,
) -> crate::model::RunId {
    use crate::agent_execution::{Authority, Operation};
    let request = Submit {
        name: None,
        destination: Destination::Existing(agent),
        prompt: text.into(),
        idempotency_key: text.into(),
    };
    let operation = if last.state == State::Interrupted {
        Operation::ContinueInterrupted {
            request,
            interrupted: last.id,
        }
    } else {
        Operation::Prompt {
            request,
            interrupt: false,
        }
    };
    let answered = super::super::agent_execution::process(host, Authority::default(), operation);
    let sent = super::super::agent_execution::registry(host)
        .unwrap()
        .lock()
        .unwrap()
        .latest_agent_run(agent)
        .unwrap()
        .id;
    assert_ne!(sent, last.id, "{text} was not accepted: {answered:?}");
    sent
}

/// The next daemon carries on the run its provider was killed in, with one new
/// console, and only once the console it had has ended.
fn assert_the_killed_run_goes_on(
    host: &SharedHost,
    root: &Path,
    console: &crate::model::TerminalSession,
    accepted: &crate::agent_execution::Accepted,
    connection: Option<std::os::unix::net::UnixStream>,
    holder: &crate::daemon::holder_registry::Record,
) {
    use super::super::agent_execution::{mailbox::Courier, now, process, registry};
    use crate::agent_execution::{Authority, Operation};

    let agent = accepted.agent.id;
    let registry = registry(host).unwrap();
    let ended = |run| run_ended(&registry, root, run);
    // Whoever sends the next prompt has seen how the last run ended.
    let prompt =
        |text: &str, last: &crate::agent_execution::Run| submit_after(host, agent, text, last);
    let lines = |name: &str| {
        fs::read_to_string(root.join(name)).map_or(0, |written| written.lines().count())
    };

    fs::remove_file(root.join("lease-third-frame-gate")).unwrap();
    let retained = retained_actor::retained_runs(host);
    registry
        .lock()
        .unwrap()
        .interrupt_unproven_agent_runs_except(now(), &retained)
        .unwrap();
    let courier = Courier::start(host).unwrap();
    let mut prompts = 2;
    if let Some(connection) = connection {
        let mut run = accepted.run.id;
        for later in [None, Some("Go on beside it")] {
            if let Some(text) = later {
                run = prompt(text, &ended(run));
            }
            let refused = ended(run);
            let said = refused.result.diagnostic.unwrap_or_default();
            assert!(
                said.contains("This agent's console") && said.contains("nothing was started"),
                "{said}"
            );
        }
        assert!(holder.root.is_current(), "its console was ended");
        assert_eq!(
            registry.lock().unwrap().agent(agent).unwrap().console,
            Some(console.clone())
        );
        assert_eq!((lines("new-views"), lines("launches")), (0, 1));
        assert_eq!(lines("prompts"), 1);
        drop(connection);
        wait(|| holder.root.exited(), "the old console never exited");
        let again = ended(prompt("Go on without it", &ended(run)));
        assert_eq!(again.state, State::Succeeded, "{again:?}");
    } else {
        let carried_on = ended(accepted.run.id);
        assert_eq!(carried_on.state, State::Succeeded, "{carried_on:?}");
        let later = ended(prompt("One thing more", &carried_on));
        assert_eq!(later.state, State::Succeeded, "{later:?}");
        prompts += 1;
    }
    let bound = registry.lock().unwrap().agent(agent).unwrap();
    let opened = bound.console.expect("the agent has no console");
    assert_ne!(opened.id, console.id);
    assert_eq!(bound.session.unwrap().id(), opened.id);
    let model = registry.lock().unwrap().model().unwrap();
    let card = CardId::from_uuid(agent.as_uuid());
    let shown = model
        .views
        .iter()
        .flat_map(|view| &view.panes)
        .find(|pane| pane.id == card)
        .unwrap();
    assert!(
        matches!(&shown.kind, CardKind::Terminal(shown) if shown.id == opened.id),
        "{:?}",
        shown.kind
    );
    wait(|| lines("new-views") > 0, "the new console never started");
    assert_eq!((lines("new-views"), lines("launches")), (1, 2));
    assert_eq!(lines("prompts"), prompts);
    assert!(holder.root.exited(), "the old console still runs");
    drop(courier);
    process(host, Authority::default(), Operation::Close(agent)).unwrap();
}

pub(in crate::host) const CONSOLE_PROGRAM: &str = r#"#!/usr/bin/python3
import fcntl, json, os, pathlib, select, socket, sys
assert sys.argv[1:3]==['agent','console']
root=pathlib.Path(os.environ['HOME']).parent
owner=json.loads(os.environ['CAGENTS_CONSOLE_STARTUP_OWNER'])
if owner['host_incarnation'] == 'first':
    sock=socket.socket(socket.AF_UNIX)
    sock.connect(str(root/'old.sock'))
    while sock.recv(1): pass
    print('cagents: daemon connection closed', flush=True)
    sys.exit(1)
with (root/'new-views').open('a') as log: log.write(str(os.getpid())+'\n')
print('Console reconnected to the retained agent', flush=True)
lock=pathlib.Path((root/'console-lock-path').read_text())
while True:
    try:
        with lock.open() as lease:
            if json.load(lease)['proof'] != owner: sys.exit(1)
            try:
                fcntl.flock(lease, fcntl.LOCK_EX|fcntl.LOCK_NB)
            except BlockingIOError:
                pass
            else:
                fcntl.flock(lease, fcntl.LOCK_UN)
                sys.exit(1)
    except OSError:
        sys.exit(1)
    if select.select([sys.stdin],[],[],.02)[0] and not sys.stdin.buffer.read(1): break
"#;

/// The private installation of this test's own process, or `None` in the test
/// itself, which starts that process and checks that it passed.
pub(in crate::host) fn fixture_root(matched_cli_path: &str) -> Option<std::path::PathBuf> {
    const ROOT: &str = "CAGENTS_CONSOLE_RECOVERY_FIXTURE_ROOT";
    if std::env::var_os(ROOT).is_none() {
        let root = tempfile::Builder::new()
            .prefix("cvu")
            .tempdir_in("/var/tmp")
            .unwrap();
        for directory in [
            "home/.claude",
            "home/.codex",
            "run",
            "data",
            "config",
            "cache",
            "bin",
            "old",
            "new",
            "project",
        ] {
            fs::create_dir_all(root.path().join(directory)).unwrap();
        }
        let name = thread::current().name().unwrap().to_owned();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", &name, "--nocapture", "--test-threads=1"])
            .env_clear()
            .envs(crate::retained_fixture::owner_env())
            .env(
                "CAGENTS_TEST_RETAINED_ACTOR_HELPER",
                super::retained_actor_tests::retained_helper_executable(),
            )
            .env("CAGENTS_RETAINED_ACTOR_FIXTURE", "1")
            .env(ROOT, root.path())
            .env("HOME", root.path().join("home"))
            .env("CLAUDE_CONFIG_DIR", root.path().join("home/.claude"))
            .env("CODEX_HOME", root.path().join("home/.codex"))
            .env("XDG_RUNTIME_DIR", root.path().join("run"))
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", root.path().join("bin").display()),
            )
            .env(
                "CAGENTS_TEST_CONSOLE_CLI",
                root.path().join(matched_cli_path),
            );
        if let Some(authority) = std::env::var_os(crate::agent_execution::AUTHORITY_ENV) {
            command.env(crate::agent_execution::AUTHORITY_ENV, authority);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"));
        return None;
    }
    Some(std::path::PathBuf::from(std::env::var_os(ROOT).unwrap()))
}

/// Closing a turn asks the provider to stop and gives it 30 seconds to. This one
/// reads nothing while it is held at its third frame, so it would take them all.
fn let_the_provider_go_on(root: &Path) {
    fs::write(root.join("lease-third-frame-release"), b"continue").unwrap();
}

fn run_case(crash: Option<&'static str>, rollback: bool, way_out: WayOut) {
    use crate::upgrade::handoff::{Phase, Store};

    if crate::retained_fixture::run_isolated() {
        return;
    }
    let mut matched_cli_path = if rollback {
        "old/cagents"
    } else {
        "new/cagents"
    };
    let Some(root) = fixture_root(matched_cli_path) else {
        return;
    };
    super::retained_actor_tests::install_provider(&root.join("bin/claude"));
    executable(&root.join("old/cagents"), CONSOLE_PROGRAM);
    executable(&root.join("new/cagents"), CONSOLE_PROGRAM);
    fs::write(root.join("lease-third-frame-gate"), b"hold").unwrap();
    let goes_on = match way_out {
        WayOut::GoOn(left) => Some(left),
        _ => None,
    };
    if goes_on.is_some() {
        // The conversation it goes on with is read from Claude's own record.
        fs::write(root.join("persist-history"), "").unwrap();
    }
    let listener = crate::descriptor::bind(root.join("old.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    fs::write(root.join("console-lock-path"), paths.lock.to_str().unwrap()).unwrap();
    let proof = |name| HostSessionProof {
        host_session_id: HostSessionId::new("console-fixture"),
        boot_id: crate::daemon::read_boot_id().unwrap(),
        host_incarnation: HostIncarnation::new(name),
    };
    let first = proof("first");
    let mut lease = Some(crate::daemon::HostLease::acquire(&paths, &first).unwrap());
    let db = root.join("registry.sqlite3");
    let mut registry = super::super::model::Registry::at(&db).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: root.join("project"),
            name: "Console fixture".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let accepted = registry
        .submit_agent(
            &Origin::User,
            &Submit {
                name: Some("console-fixture".into()),
                destination: Destination::New(Spec {
                    provider: Provider::Claude,
                    account: Some(crate::account::Account::system(Provider::Claude).id()),
                    target: Target {
                        repository: root.join("project"),
                        directory: root.join("project"),
                        placement: None,
                    },
                    surface: Surface::Terminal,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                }),
                prompt: "One retained slow turn".into(),
                idempotency_key: "one-console-turn".into(),
            },
            1,
        )
        .unwrap();
    let mut state = HostState::new(first.clone());
    state.enable_holder_recovery();
    state.install_model(registry);
    let host = Arc::new(HostLock::new(state));
    let first_notifications = notified(&host);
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
    let actor = host.lock().unwrap().chats[&id].handle();
    let identity = actor.actor_identity().unwrap();
    let registry = super::super::agent_execution::registry(&host).unwrap();
    let issued = host.lock().unwrap().chats[&id].session();
    registry
        .lock()
        .unwrap()
        .bind_agent(accepted.agent.id, None, HostedSession::Chat(issued))
        .unwrap();
    let recipe = LaunchRecipe {
        program: root.join("old/cagents").display().to_string(),
        arguments: vec![
            "agent".into(),
            "console".into(),
            accepted.agent.id.to_string(),
        ],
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
    let mut connection = None;
    wait(
        || {
            connection = crate::descriptor::accept(&listener)
                .ok()
                .map(|(stream, _)| stream);
            connection.is_some()
        },
        "fake console never connected to its old daemon",
    );
    let mut paired = Handle::inspect_remote(&identity.record, first.clone())
        .unwrap()
        .source;
    paired.terminal = Some(Box::new(descriptor.session.clone()));
    actor
        .update_native_source(paired.clone(), Some(recipe), Some(pair.clone()))
        .unwrap();
    {
        let mut state = host.lock().unwrap();
        let record = state.chats.get_mut(&id).unwrap();
        record.set_session_for_test(paired);
        record.paired_terminal = Some(console.clone());
    }
    let agent_source = registry
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap()
        .session
        .unwrap();
    registry
        .lock()
        .unwrap()
        .bind_agent_console(accepted.agent.id, &agent_source, descriptor.session.clone())
        .unwrap();
    let scope = Scope::Channel(accepted.agent.channel().unwrap());
    let pane = Pane {
        id: CardId::from_uuid(accepted.agent.id.as_uuid()),
        title: "Working console".into(),
        user_title: Some("Keep this title".into()),
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.4,
        kind: CardKind::Terminal(descriptor.session.clone()),
        scope: None,
    };
    registry
        .lock()
        .unwrap()
        .apply(&ModelEdit::SeedView {
            scope: scope.clone(),
            panes: vec![pane.clone()],
            closed: vec![],
        })
        .unwrap();
    super::super::agent_execution::await_provider_ready(&actor).unwrap();
    actor
        .command_for_run(
            accepted.run.id,
            chat::Command::Prompt {
                text: "One retained slow turn".into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            },
        )
        .unwrap();
    wait(
        || {
            registry
                .lock()
                .unwrap()
                .agent_run(accepted.run.id)
                .unwrap()
                .state
                == State::Running
                && root.join("produced").exists()
                && (!(rollback || goes_on.is_some()) || actor.confirmed_session_id().is_some())
        },
        "the accepted fixture turn never started",
    );
    let inspection = Handle::inspect_remote(&identity.record, first.clone()).unwrap();
    let before = if rollback || goes_on.is_some() {
        let state = host.lock().unwrap();
        let live = super::super::update_recovery::live_chat_descriptors(&state);
        assert_eq!(live.len(), 1);
        let source = live.into_iter().next().unwrap();
        assert_eq!(source.id, id);
        assert!(source.launch.session_id.is_some());
        assert!(
            source == inspection.source || inspection.previous_sources.contains(&source),
            "the checkpoint source must be an alias recognized by the exact holder"
        );
        source
    } else {
        inspection.source
    };
    if rollback {
        let gate = host.lock().unwrap().control_gate.clone();
        let _control = gate.exclusive();
        let capability = host
            .lock()
            .unwrap()
            .shutdown_preflight(Instant::now())
            .unwrap()
            .capability;
        super::super::state::prepare_preserving_upgrade(&host, capability, false).unwrap();
        super::super::finish_chat_shutdown(&host).unwrap();
        let checkpoint = Store::discover().unwrap().load().unwrap().unwrap();
        assert_eq!(checkpoint.phase, Phase::Ready);
        assert_eq!(checkpoint.proof, first);
        assert_eq!(checkpoint.carried.len(), 1);
        assert_eq!(checkpoint.carried[0].source.id, id);
        assert_eq!(checkpoint.chats.len(), 1);
        assert_eq!(checkpoint.chats[0].source, before);
    } else {
        console.preserve_for_restart().unwrap();
        actor.preserve_for_restart().unwrap();
    }
    if let Some(left) = goes_on {
        {
            // The agent has learned its conversation, and which helper holds it.
            let mut registry = registry.lock().unwrap();
            let bound = registry.agent(accepted.agent.id).unwrap().session;
            registry
                .bind_agent(
                    accepted.agent.id,
                    bound.as_ref(),
                    HostedSession::Chat(before),
                )
                .unwrap();
        }
        let mut killed = vec![&identity.record.holder, &identity.record.root];
        if left == Left::Nothing {
            killed.extend([&pair.holder, &pair.root]);
        }
        for process in killed {
            super::retained_resolution_tests::stop_fixture_process(process);
            wait(|| !process.is_current(), "a killed process stayed alive");
        }
        let connection = connection.filter(|_| left == Left::Running);
        if connection.is_none() {
            wait(|| pair.root.exited(), "the old console never exited");
        }
        drop((console, actor, first_notifications, host, registry));
        drop(lease.take());
        let second = proof("second");
        let _lease = crate::daemon::HostLease::acquire(&paths, &second).unwrap();
        let mut state = HostState::new(second);
        state.enable_holder_recovery();
        state.install_model(super::super::model::Registry::at(&db).unwrap());
        let successor = Arc::new(HostLock::new(state));
        let _notifications = notified(&successor);
        super::super::state::restore_orphaned_holders(&successor).unwrap();
        assert_the_killed_run_goes_on(
            &successor,
            &root,
            &descriptor.session,
            &accepted,
            connection,
            &pair,
        );
        return;
    }
    if matches!(
        way_out,
        WayOut::ReplaceKilled
            | WayOut::Close {
                console: Console::KilledEarlier,
                ..
            }
    ) {
        for process in [&pair.holder, &pair.root] {
            super::retained_resolution_tests::stop_fixture_process(process);
            wait(|| !process.is_current(), "the killed console stayed alive");
        }
    }
    drop(connection);
    wait(
        || !pair.root.is_current(),
        "the old console did not fail on daemon EOF",
    );
    assert!(
        identity.record.root.is_current(),
        "console EOF must leave the provider alive"
    );
    drop((console, actor, first_notifications, host));
    drop(lease.take());
    let mut current = proof("second");
    lease = Some(crate::daemon::HostLease::acquire(&paths, &current).unwrap());
    let make_host = |proof: HostSessionProof| {
        let mut state = HostState::new(proof);
        state.enable_holder_recovery();
        state.install_model(super::super::model::Registry::at(&db).unwrap());
        let host = Arc::new(HostLock::new(state));
        let notifications = notified(&host);
        (host, notifications)
    };
    let (mut successor, mut notifications) = make_host(current.clone());
    if !rollback {
        super::super::state::restore_orphaned_holders(&successor).unwrap();
    }
    if let Some(point) = crash {
        super::console_relaunch::fail_after_for_test(point);
        let error = if rollback {
            let checkpoint = fs::read(Store::discover().unwrap().path).unwrap();
            let digest = sha256_hex(checkpoint);
            let restored = super::super::state::restore_upgrade_with_digest(
                &successor,
                Path::new("/proc"),
                Some(&digest),
            )
            .unwrap();
            assert_eq!(restored.unattached, vec![id]);
            // The first restore stopped before startup finalization. Leave its
            // Restoring checkpoint and the exact unpair intent for the retry.
            successor
                .lock()
                .unwrap()
                .held_agent(id)
                .unwrap()
                .reason
                .clone()
        } else {
            super::native_recovery::restore(&successor, 0, &before).unwrap_err()
        };
        assert!(
            error.contains("fixture crash"),
            "expected crash after {point}, got: {error}"
        );
        assert_only_the_agent_is_held(
            &successor,
            &registry,
            &root,
            id,
            accepted.agent.id,
            accepted.run.id,
        );
        assert!(identity.record.root.is_current());
        if rollback {
            let checkpoint = Store::discover().unwrap().load().unwrap().unwrap();
            assert_eq!(checkpoint.phase, Phase::Restoring);
            assert_eq!(checkpoint.proof, first);
            let intent = registry
                .lock()
                .unwrap()
                .console_relaunch(identity.instance)
                .unwrap()
                .unwrap();
            assert_eq!(intent.owner, identity.record);
            assert_eq!(intent.closed_holder, pair);
            assert!(intent.replacement_holder.is_none());
        }
    }
    if let (
        Some(crash),
        WayOut::Close {
            helper_died,
            console: found,
        },
    ) = (crash, way_out)
    {
        if helper_died {
            for process in [&identity.record.holder, &identity.record.root] {
                super::retained_resolution_tests::stop_fixture_process(process);
                wait(|| !process.is_current(), "the killed helper stayed alive");
            }
        }
        let console = successor
            .lock()
            .unwrap()
            .terminals
            .get(&id)
            .map(|record| record.handle.clone());
        let view = console
            .as_ref()
            .and_then(|console| console.holder_identity())
            .unwrap_or(&pair)
            .clone();
        assert_eq!(view != pair, crash == "spawn");
        match (found, console) {
            (Console::Killed, Some(console)) => {
                console.use_product_shutdown_budget_for_test();
                // The worker reaps its holder only once the root has exited too.
                for process in [&view.holder, &view.root] {
                    super::retained_resolution_tests::stop_fixture_process(process);
                    wait(|| process.exited(), "the killed console stayed alive");
                }
                wait(
                    || console.is_completed() || console.awaiting_natural_cleanup(),
                    "the console's worker never noticed that it was killed",
                );
            }
            (Console::Unattached, Some(console)) => {
                if !console.is_completed() {
                    console.preserve_for_restart().unwrap();
                }
                let retired = successor.lock().unwrap().retire_terminal(id);
                drop(retired);
            }
            _ => {}
        }
        if !helper_died {
            let_the_provider_go_on(&root);
        }
        let closed = super::super::agent_execution::process(
            &successor,
            crate::agent_execution::Authority::default(),
            crate::agent_execution::Operation::Close(accepted.agent.id),
        );
        if found == Console::Unattached && crash == "spawn" {
            assert!(view.root.is_current());
            let refused = closed.unwrap_err();
            assert!(
                refused.starts_with(super::LOST_EXECUTION_UNPROVED),
                "{refused}"
            );
            assert!(successor.lock().unwrap().held_agent(id).is_some());
            assert!(
                !registry
                    .lock()
                    .unwrap()
                    .agent(accepted.agent.id)
                    .unwrap()
                    .closed
            );
            super::retained_resolution_tests::stop_fixture_process(&view.holder);
            super::retained_resolution_tests::stop_fixture_process(&view.root);
            drop((notifications, successor, lease));
            return;
        }
        closed.unwrap();
        assert!(view.root.exited(), "its console is still running");
        assert!(!successor.lock().unwrap().terminals.contains_key(&id));
        assert!(successor.lock().unwrap().held_agent(id).is_none());
        assert_eq!(super::capacity::usage(&successor.lock().unwrap()), 0);
        assert!(!successor.lifecycle().holds_originals());
        wait(
            || !identity.record.root.is_current(),
            "closing the held agent left its provider running",
        );
        assert!(
            registry
                .lock()
                .unwrap()
                .agent(accepted.agent.id)
                .unwrap()
                .closed
        );
        drop((notifications, successor, lease));
        return;
    }
    if way_out == WayOut::ClosePane {
        let conversation = match registry
            .lock()
            .unwrap()
            .agent(accepted.agent.id)
            .unwrap()
            .session
        {
            Some(HostedSession::Chat(conversation)) => conversation,
            other => panic!("the agent has no conversation: {other:?}"),
        };
        // The provider stays held, so it never ends the turn it is asked to, and
        // only its forced stop lets this close.
        super::close_retained_from_pane(&successor, &conversation).unwrap();
        assert!(!successor.lock().unwrap().terminals.contains_key(&id));
        assert!(successor.lock().unwrap().held_agent(id).is_none());
        assert!(!successor.lifecycle().holds_originals());
        wait(
            || !identity.record.root.is_current(),
            "closing the held agent's pane left its provider running",
        );
        let registry = registry.lock().unwrap();
        assert!(registry.agent(accepted.agent.id).unwrap().closed);
        assert_ne!(
            registry.agent_run(accepted.run.id).unwrap().state,
            State::Running
        );
        drop(registry);
        drop((notifications, successor, lease));
        return;
    }
    let restarts = matches!(way_out, WayOut::Restart | WayOut::OtherVersion);
    if crash.is_some() && restarts {
        let previous_view = successor
            .lock()
            .unwrap()
            .terminals
            .get(&id)
            .filter(|record| record.handle.holder_identity() != Some(&pair))
            .and_then(|record| record.handle.holder_identity().cloned());
        if previous_view.is_some() {
            wait(
                || root.join("new-views").exists(),
                "the first replacement never entered its startup wait",
            );
        }
        if let Some(record) = successor.lock().unwrap().terminals.get(&id) {
            record.handle.preserve_for_restart().unwrap();
        }
        drop((notifications, successor));
        drop(lease.take());
        if let Some(view) = previous_view {
            wait(
                || !view.root.is_current(),
                "the pending console did not stop when its startup owner left",
            );
        }
        if way_out == WayOut::OtherVersion {
            matched_cli_path = "old/cagents";
            // SAFETY: this test has its process to itself, and no daemon of it
            // runs just now.
            unsafe { std::env::set_var("CAGENTS_TEST_CONSOLE_CLI", root.join(matched_cli_path)) };
            // The version that began it knew no such option.
            let changed = rusqlite::Connection::open(&db)
                .unwrap()
                .execute(
                    "UPDATE console_relaunches SET record=json_remove(record,'$.options.minimum_contrast') WHERE json_type(record,'$.options.minimum_contrast') IS NOT NULL",
                    [],
                )
                .unwrap();
            assert_eq!(changed, 1);
        }
        current = proof("third");
        lease = Some(crate::daemon::HostLease::acquire(&paths, &current).unwrap());
        (successor, notifications) = make_host(current.clone());
        if !rollback {
            super::super::state::restore_orphaned_holders(&successor).unwrap();
        }
    }
    if rollback {
        // The failed candidate never claimed Ready. Restore with the source build.
        super::super::update_recovery::restore_ordinary(&successor).unwrap();
        let store = Store::discover().unwrap();
        assert!(store.load().unwrap().is_none());
        let unattached = store.unattached().unwrap();
        assert!(unattached.is_empty(), "{unattached:?}");
        assert!(successor.lock().unwrap().startup_recovery().is_none());
    } else if way_out == WayOut::Reopen {
        super::super::client::process_request(
            &successor,
            7,
            ClientRequest::Attach {
                terminal_id: id,
                after_generation: 0,
                after_event_sequence: 0,
            },
        )
        .unwrap();
    } else if way_out == WayOut::ReopenLinked {
        use crate::terminal_ipc::named::{RecoverTerminal, TerminalRecoveryOpen};
        // Recovery checks that this daemon still serves its public socket.
        let _public = crate::descriptor::bind(&paths.socket).unwrap();
        let (stream, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let serving = Arc::clone(&successor);
        let server = thread::spawn(move || {
            super::super::client::serve_fixture_user(peer, 8, serving);
        });
        let mut client = crate::control::ControlClient::from_stream(stream).unwrap();
        let mut recover = |open| {
            client
                .recover_terminal_on_device(RecoverTerminal {
                    source: descriptor.session.clone(),
                    open,
                })
                .unwrap()
                .unwrap()
        };
        // Asking only what became of it starts nothing.
        assert!(recover(None).completed);
        assert!(successor.lock().unwrap().held_agent(id).is_some());
        let opened = recover(Some(Box::new(TerminalRecoveryOpen {
            explicit_retry: false,
            options: Default::default(),
            capture: None,
        })));
        assert!(!opened.completed && !opened.started_here);
        assert_eq!(opened.session.id, id);
        assert_eq!(
            opened.worker,
            successor.lock().unwrap().terminals[&id]
                .handle
                .execution_instance()
        );
        drop(client);
        server.join().unwrap();
    } else {
        let request = Handle::inspect_remote(&identity.record, current.clone())
            .unwrap()
            .source;
        super::native_recovery::restore(&successor, 0, &request).unwrap();
    }
    assert!(successor.lock().unwrap().held_agent(id).is_none());
    assert!(!successor.lifecycle().holds_originals());
    let retained = retained_actor::retained_runs(&successor);
    registry
        .lock()
        .unwrap()
        .interrupt_unproven_agent_runs_except(2, &retained)
        .unwrap();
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
        identity.record.root.is_current(),
        "the original provider process must survive replacement"
    );
    let state = successor.lock().unwrap();
    assert_eq!(super::capacity::usage(&state), 1);
    let replacement = &state.terminals[&id];
    let matched_cli = root.join(matched_cli_path);
    assert!(!replacement.handle.is_completed());
    assert_ne!(replacement.handle.holder_identity(), Some(&pair));
    assert_eq!(
        replacement.session.launch.program,
        matched_cli.display().to_string()
    );
    assert!(
        state
            .descriptor_with_lineage(0, id)
            .unwrap()
            .upgrade_sources
            .iter()
            .any(|source| {
                source.id == id
                    && source.launch == descriptor.session.launch
                    && source.continuity.live_proof().as_ref() == Some(&first)
            })
    );
    let new_actor = state.chats[&id].handle();
    assert_eq!(new_actor.actor_identity(), Some(identity.clone()));
    if rollback {
        let live = super::super::update_recovery::live_chat_descriptors(&state);
        assert_eq!(live.len(), 1);
        assert!(
            Store::discover()
                .unwrap()
                .recovered_chats()
                .unwrap()
                .proves(&before, &live[0], &current)
        );
    }
    drop(state);
    let model = registry.lock().unwrap().model().unwrap();
    let saved = &model
        .views
        .iter()
        .find(|view| view.scope == scope)
        .unwrap()
        .panes[0];
    assert_eq!(
        (
            saved.id,
            &saved.title,
            &saved.user_title,
            saved.width_fraction
        ),
        (pane.id, &pane.title, &pane.user_title, pane.width_fraction)
    );
    assert!(
        matches!(&saved.kind, CardKind::Terminal(view) if view.id == id && view.launch.program == matched_cli.display().to_string())
    );
    assert!(!registry.lock().unwrap().has_console_relaunch(id).unwrap());
    let expected_views = if matches!(crash, Some("spawn" | "pair")) && restarts {
        2
    } else {
        1
    };
    wait(
        || {
            fs::read_to_string(root.join("new-views"))
                .is_ok_and(|views| views.lines().count() >= expected_views)
        },
        "replacement view did not start",
    );
    assert_eq!(
        fs::read_to_string(root.join("new-views"))
            .unwrap()
            .lines()
            .count(),
        expected_views,
        "each view replacement needs exact closure of the previous startup owner's view"
    );
    let_the_provider_go_on(&root);
    wait(
        || {
            registry
                .lock()
                .unwrap()
                .agent_run(accepted.run.id)
                .unwrap()
                .state
                == State::Succeeded
        },
        "the same retained turn never completed",
    );
    assert_eq!(
        fs::read_to_string(root.join("prompts"))
            .unwrap()
            .lines()
            .count(),
        1,
        "console restoration must never replay a prompt"
    );
    assert_eq!(
        fs::read_to_string(root.join("launches"))
            .unwrap()
            .lines()
            .count(),
        1,
        "console restoration must never start another provider"
    );
    super::super::agent_execution::process(
        &successor,
        crate::agent_execution::Authority::default(),
        crate::agent_execution::Operation::Close(accepted.agent.id),
    )
    .unwrap();
    drop((new_actor, notifications, successor, lease));
}

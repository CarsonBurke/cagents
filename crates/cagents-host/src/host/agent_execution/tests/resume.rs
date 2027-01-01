//! Resuming a stopped conversation without a window: `cagents resume`, and
//! an agent's next prompt after a reboot.
use super::*;
use crate::{
    agent_execution::directory::Scope as Sessions,
    agent_execution::resume::{Resumed, Scope, StoppedSessions},
    host::agent_execution::resume::{AfterBoot, Asker, Pass},
    model::{BootId, CardKind},
};

/// Whether this test of this module ran in its own child process, which the
/// test then leaves to report.
fn in_child(test: &str) -> bool {
    isolated(&format!("host::agent_execution::tests::resume::{test}")).is_some()
}

/// The fixture's agent, run once and stopped with its daemon, then a new
/// daemon on `boot` over the same registry, as after a restart, and the
/// conversation its window saved.
fn stopped_agent(boot: BootId) -> (SharedHost, Accepted, String) {
    run_and_stop(boot, true)
}

/// The same, with the conversation saved in a pane when `shown`, or else in
/// the agent's own record, as for an agent no window ever showed.
fn run_and_stop(boot: BootId, shown: bool) -> (SharedHost, Accepted, String) {
    let (host, request, path) = fixture();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let conversation = if shown {
        show_in_a_channel(&host, &path, &accepted)
    } else {
        let (chat, confirmed) = confirmed_conversation(&host, &path, &accepted);
        let saved = HostedSession::Chat(session_of(&host, accepted.agent.id));
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .bind_agent(accepted.agent.id, Some(&saved), HostedSession::Chat(chat))
            .unwrap();
        confirmed
    };
    crate::host::finish_chat_shutdown(&host).unwrap();
    drop(host);
    (daemon_on(boot), accepted, conversation)
}

/// A new daemon on `boot` over the fixture's registry.
fn daemon_on(boot: BootId) -> SharedHost {
    let path = std::path::PathBuf::from(std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap())
        .join("registry.sqlite3");
    let mut state = HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new("restarted-resume-fixture"),
        boot_id: boot,
        host_incarnation: HostIncarnation::new("restarted-resume"),
    });
    state.install_model(Registry::at(&path).unwrap());
    Arc::new(crate::host::state::HostLock::new(state))
}

/// Shows the agent's conversation in a channel's pane, saved with the
/// conversation its provider confirmed, as the window showing it saves it.
pub(super) fn show_in_a_channel(host: &SharedHost, path: &Path, accepted: &Accepted) -> String {
    let (chat, confirmed) = confirmed_conversation(host, path, accepted);
    let project = path.parent().unwrap().join("project");
    pane_in_a_new_channel(
        host,
        &project,
        crate::model::CardId::from_uuid(accepted.agent.id.as_uuid()),
        chat,
    );
    confirmed
}

/// The agent's chat with the conversation its provider confirmed, whose
/// history Claude saved, and that conversation.
pub(in crate::host) fn confirmed_conversation(
    host: &SharedHost,
    path: &Path,
    accepted: &Accepted,
) -> (chat::Session, String) {
    let mut chat = session_of(host, accepted.agent.id);
    let confirmed = host.lock().unwrap().chats[&chat.id]
        .handle()
        .confirmed_session_id()
        .expect("the fixture provider confirmed its conversation");
    chat.launch.session_id = Some(confirmed.clone());
    save_confirmed_claude_history(path, &confirmed, "Read the owned fixture");
    (chat, confirmed)
}

/// Writes the conversation history Claude would have saved before exiting.
pub(in crate::host) fn save_confirmed_claude_history(path: &Path, confirmed: &str, prompt: &str) {
    let root = path.parent().unwrap();
    let project = root.join("project");
    let sanitized: String = project
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let history = root.join("home/.claude/projects").join(sanitized);
    std::fs::create_dir_all(&history).unwrap();
    std::fs::write(
        history.join(format!("{confirmed}.jsonl")),
        format!(
            "{}\n",
            serde_json::json!({"type":"user","uuid":"u1","sessionId":confirmed,
                "message":{"role":"user","content":prompt}})
        ),
    )
    .unwrap();
}

/// Shows `chat` in pane `card` of a new channel of `project`.
pub(super) fn pane_in_a_new_channel(
    host: &SharedHost,
    project: &Path,
    card: crate::model::CardId,
    chat: chat::Session,
) {
    show_pane(host, project, card, CardKind::Chat(chat));
}

/// Shows `kind` in pane `card` of a new channel of `project`.
fn show_pane(host: &SharedHost, project: &Path, card: crate::model::CardId, kind: CardKind) {
    use crate::{agent_execution::Placement, model::ChannelId, workspace_model::views::Pane};
    let channel = ChannelId::new();
    let registry = registry(host).unwrap();
    let mut model = registry.lock().unwrap();
    model
        .apply(&ModelEdit::CreateChannel {
            id: channel,
            repository: project.to_path_buf(),
            title: "Recovery".into(),
            title_source: Default::default(),
            checkout: None,
        })
        .unwrap();
    model
        .apply(&ModelEdit::SeedView {
            scope: Placement::Channel(channel),
            closed: vec![],
            panes: vec![Pane {
                id: card,
                title: "Agent".into(),
                user_title: None,
                agent_title: None,
                pending_terminal_start: false,
                width_fraction: 1.0,
                kind,
                scope: Some(project.to_path_buf()),
            }],
        })
        .unwrap();
}

pub(super) fn session_of(host: &SharedHost, agent: AgentId) -> chat::Session {
    match registry(host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(agent)
        .unwrap()
        .session
    {
        Some(HostedSession::Chat(session)) => session,
        other => panic!("the agent has no conversation: {other:?}"),
    }
}

fn stopped_in(host: &SharedHost, scope: Scope) -> StoppedSessions {
    match process(host, Authority::default(), Operation::Stopped(scope)).unwrap() {
        Reply::Stopped(stopped) => stopped,
        other => panic!("{other:?}"),
    }
}

fn resume(host: &SharedHost, handle: String) -> Result<Resumed, String> {
    process(host, Authority::default(), Operation::Resume(handle)).map(|reply| match reply {
        Reply::Resumed(resumed) => resumed,
        other => panic!("{other:?}"),
    })
}

/// The chat each pane in the workspace shows.
pub(super) fn panes(host: &SharedHost) -> Vec<chat::Session> {
    registry(host)
        .unwrap()
        .lock()
        .unwrap()
        .model()
        .unwrap()
        .views
        .into_iter()
        .flat_map(|view| view.panes)
        .filter_map(|pane| match pane.kind {
            CardKind::Chat(session) => Some(session),
            _ => None,
        })
        .collect()
}

/// After a restart on the same boot, the person resumes the stopped agent by
/// name. It reopens in place on this daemon's proof, keeps its agent, and its
/// pane shows the running process, so a window that opens later does not
/// start it a second time. Resuming again starts nothing.
#[test]
fn the_person_resumes_a_stopped_agent_in_place_and_its_pane_and_agent_follow() {
    if in_child("the_person_resumes_a_stopped_agent_in_place_and_its_pane_and_agent_follow") {
        return;
    }
    let (host, accepted, conversation) = stopped_agent(crate::daemon::read_boot_id().unwrap());
    let before = session_of(&host, accepted.agent.id);
    let found = stopped_in(&host, Scope::Sessions(Sessions::All));
    assert_eq!(found.in_app_only, 0, "{found:?}");
    let listed = found.sessions;
    assert_eq!(
        listed.iter().map(|stopped| stopped.id).collect::<Vec<_>>(),
        [before.id],
        "{listed:?}"
    );
    assert_eq!(listed[0].agent, Some(accepted.agent.id));

    // A prompt cannot tell whether the earlier process still writes the
    // conversation, so it sends nothing and names the command.
    let refused = submit(
        &host,
        &Authority::default(),
        Submit {
            name: None,
            destination: Destination::Existing(accepted.agent.id),
            prompt: "Before resuming".into(),
            idempotency_key: "before-resume".into(),
        },
    )
    .unwrap();
    let refused = settled(&host, refused.run.id);
    assert_eq!(refused.state, State::Failed, "{refused:?}");
    let reason = refused.result.diagnostic.unwrap_or_default();
    assert!(
        reason.contains(&format!("cagents resume {}", before.id)),
        "{reason}"
    );
    assert_eq!(
        stopped_in(&host, Scope::Sessions(Sessions::All))
            .sessions
            .len(),
        1
    );

    // Too short a handle names nothing.
    assert!(resume(&host, before.id.to_string()[..3].into()).is_err());
    let resumed = resume(&host, accepted.agent.id.to_string()[..8].into()).unwrap();
    assert_eq!(resumed.stopped, before.id);
    assert_eq!(
        resumed.session, before.id,
        "a conversation reopens in place"
    );
    assert!(
        !resumed.already_running && resumed.note.is_none(),
        "{resumed:?}"
    );
    assert_eq!(resumed.agent, Some(accepted.agent.id));
    let proof = host.lock().unwrap().proof().clone();
    let after = session_of(&host, accepted.agent.id);
    assert_eq!(
        after.proof.as_ref(),
        Some(&proof),
        "the agent follows the new process"
    );
    assert_eq!(after.launch.session_id, Some(conversation.clone()));
    assert!(
        host.lock()
            .unwrap()
            .chats
            .get(&before.id)
            .is_some_and(|record| !record.handle().is_completed())
    );
    let pane = panes(&host)
        .into_iter()
        .find(|pane| pane.id == before.id)
        .unwrap();
    assert_eq!(
        pane.proof.as_ref(),
        Some(&proof),
        "the pane names the process that runs"
    );
    assert_eq!(pane.launch.session_id, Some(conversation.clone()));
    assert!(
        stopped_in(&host, Scope::Sessions(Sessions::All))
            .sessions
            .is_empty()
    );

    let again = resume(&host, before.id.to_string()).unwrap();
    assert!(again.already_running, "{again:?}");

    // The agent takes a prompt again.
    let next = submit(
        &host,
        &Authority::default(),
        Submit {
            name: None,
            destination: Destination::Existing(accepted.agent.id),
            prompt: "Carry on".into(),
            idempotency_key: "after-resume".into(),
        },
    )
    .unwrap();
    assert_eq!(settled(&host, next.run.id).state, State::Succeeded);
}

/// A session the person starts in `mode`, once its first run has settled.
fn session_in_mode(host: &SharedHost, mode: &str) -> Authority {
    let project = std::path::PathBuf::from(std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap())
        .join("project");
    let started = submit(
        host,
        &Authority::default(),
        Submit {
            name: None,
            destination: Destination::New(Spec {
                provider: Provider::Claude,
                account: None,
                target: Target {
                    repository: project.clone(),
                    directory: project,
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: Some(mode.into()),
                reasoning_effort: None,
            }),
            prompt: "Read the owned fixture".into(),
            idempotency_key: format!("in-{mode}"),
        },
    )
    .unwrap();
    assert_eq!(settled(host, started.run.id).state, State::Succeeded);
    agent_authority(host, started.agent.id)
}

/// An agent with Full approvals resumes what it didn't start, as the person
/// does, and leaves it with its owner. One whose approvals are limited, and a
/// linked computer's session whatever its approvals, resume only their own.
#[test]
fn a_full_agent_resumes_another_owners_agent_and_leaves_it_theirs() {
    if in_child("a_full_agent_resumes_another_owners_agent_and_leaves_it_theirs") {
        return;
    }
    let (host, accepted, conversation) = stopped_agent(crate::daemon::read_boot_id().unwrap());
    let before = session_of(&host, accepted.agent.id);
    let full = session_in_mode(&host, "bypassPermissions");
    let limited = session_in_mode(&host, "default");
    let token = host.lock().unwrap().peers.issue(
        91,
        uuid::Uuid::new_v4(),
        crate::agent_execution::Lineage(crate::model::TerminalId::new()),
        crate::agent_execution::permission::Ceiling::confirmed(
            Provider::Claude,
            Some("bypassPermissions"),
        ),
    );
    let resume_as = |authority: &Authority| {
        process(
            &host,
            authority.clone(),
            Operation::Resume(before.id.to_string()),
        )
    };
    let lists = |authority: &Authority| match process(
        &host,
        authority.clone(),
        Operation::Stopped(Scope::Sessions(Sessions::All)),
    ) {
        Ok(Reply::Stopped(stopped)) => stopped
            .sessions
            .iter()
            .any(|stopped| stopped.id == before.id),
        Ok(other) => panic!("{other:?}"),
        Err(_) => false,
    };
    for refused in [&limited, &Authority::session(token)] {
        assert!(!lists(refused));
        let error = resume_as(refused).unwrap_err();
        assert!(error.contains("not yours to resume"), "{error}");
    }
    assert!(!host.lock().unwrap().chats.contains_key(&before.id));

    assert!(lists(&full));
    // What counts is what its approvals are as the provider starts.
    let asker = Asker::of(&host, &full, super::super::origin(&host, &full).unwrap());
    let full_session = super::super::caller(&host, &full).unwrap().1.unwrap();
    let handle = host.chat_presentation().handle(full_session).unwrap();
    let choose = |mode: &str, full: bool| {
        handle
            .command(Command::SetPermissionMode { mode: mode.into() })
            .unwrap();
        eventually(
            || (handle.permission_mode().as_deref() == Some("bypassPermissions")) == full,
            "the session's mode never changed",
        );
    };
    choose("manual", false);
    let agent = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap();
    assert!(asker.may_resume(Some(&agent)), "it was read before");
    let error = asker
        .begin(&host, &full, before.id, Some(&agent))
        .err()
        .expect("lowered approvals resume nothing");
    assert!(error.contains("not yours to resume"), "{error}");
    let error = resume_as(&full).unwrap_err();
    assert!(error.contains("not yours to resume"), "{error}");
    choose("bypassPermissions", true);

    // The daemon's log names the agent and what came of it, once each.
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap());
    let logged = |outcome: &str| {
        let log = root.join(format!("resume-{outcome}.log"));
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(Arc::new(std::fs::File::create(&log).unwrap()))
            .finish();
        let reply = tracing::subscriber::with_default(subscriber, || resume_as(&full));
        let log = std::fs::read_to_string(log).unwrap();
        let acts = log
            .lines()
            .filter(|line| line.contains("request=\"resume_session\""))
            .collect::<Vec<_>>();
        if outcome == "none" {
            assert!(acts.is_empty(), "{log}");
        } else {
            let [act] = acts[..] else {
                panic!("one act: {log}");
            };
            assert!(act.contains("agent_lineage="), "{act}");
            assert!(act.contains(&before.id.to_string()), "{act}");
            assert!(act.contains(&format!("outcome=\"{outcome}\"")), "{act}");
        }
        reply
    };
    let (project, away) = (root.join("project"), root.join("project-away"));
    std::fs::rename(&project, &away).unwrap();
    let failed = logged("refused");
    std::fs::rename(&away, &project).unwrap();
    failed.unwrap_err();
    let Reply::Resumed(resumed) = logged("done").unwrap() else {
        panic!("resume reply");
    };
    let Reply::Resumed(again) = logged("none").unwrap() else {
        panic!("resume reply");
    };
    assert!(again.already_running);
    assert_eq!(resumed.session, before.id, "it reopens in place");
    assert!(!resumed.already_running);
    assert_eq!(resumed.agent, Some(accepted.agent.id));
    let after = session_of(&host, accepted.agent.id);
    assert_eq!(after.launch.session_id, Some(conversation));
    {
        let registry = registry(&host).unwrap();
        let registry = registry.lock().unwrap();
        assert_eq!(
            registry.agent(accepted.agent.id).unwrap().origin,
            Origin::User
        );
        assert!(!registry.agent_is_interactive(accepted.agent.id).unwrap());
    }
    // Its owner goes on with it, and nobody else does.
    let next = |authority: &Authority, key: &str| {
        submit(
            &host,
            authority,
            Submit {
                name: None,
                destination: Destination::Existing(accepted.agent.id),
                prompt: "Carry on".into(),
                idempotency_key: key.into(),
            },
        )
    };
    assert!(next(&full, "from-another").is_err());
    let next = next(&Authority::default(), "from-its-owner").unwrap();
    assert_eq!(settled(&host, next.run.id).state, State::Succeeded);
}

/// A prompt for an agent whose conversation an earlier boot ran reopens it by
/// itself, whichever provider runs it: that boot's processes are all gone.
#[test]
fn a_prompt_reopens_a_conversation_an_earlier_boot_ran() {
    if in_child("a_prompt_reopens_a_conversation_an_earlier_boot_ran") {
        return;
    }
    let (host, accepted, conversation) = stopped_agent(BootId::new("a-later-boot"));
    let before = session_of(&host, accepted.agent.id);
    let next = submit(
        &host,
        &Authority::default(),
        Submit {
            name: None,
            destination: Destination::Existing(accepted.agent.id),
            prompt: "Carry on after the reboot".into(),
            idempotency_key: "after-reboot".into(),
        },
    )
    .unwrap();
    let run = settled(&host, next.run.id);
    assert_eq!(run.state, State::Succeeded, "{run:?}");
    let after = session_of(&host, accepted.agent.id);
    assert_eq!(after.id, before.id);
    assert_eq!(after.launch.session_id, Some(conversation.clone()));
    assert_eq!(after.proof.as_ref(), Some(host.lock().unwrap().proof()));
}

/// Neither the daemon nor the person, by command or from its pane, starts the
/// provider of an agent that a later version marked.
#[test]
fn an_agent_that_needs_a_newer_version_is_not_reopened() {
    if in_child("an_agent_that_needs_a_newer_version_is_not_reopened") {
        return;
    }
    let (host, accepted, _) = stopped_agent(BootId::new("a-later-boot"));
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap());
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .hold_for_newer(&accepted.agent.id.to_string());
    let shown = panes(&host);

    let error = reopen_ended(&host, &accepted.agent).unwrap_err();
    assert!(error.contains(holds::NEEDS_NEWER), "{error}");
    let error = resume(&host, accepted.agent.id.to_string()).unwrap_err();
    assert!(error.contains(holds::NEEDS_NEWER), "{error}");
    let mut session = shown[0].clone();
    session.proof = Some(host.lock().unwrap().proof().clone());
    let refused = crate::host::chat::process(
        &host,
        17,
        ClientRequest::ChatStart {
            session,
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap_err();
    assert_eq!(refused.message, holds::NEEDS_NEWER);
    assert!(!refused.retryable);

    assert!(host.lock().unwrap().chats.is_empty());
    assert_eq!(panes(&host), shown);
    let spawns = std::fs::read_to_string(root.join("spawns")).unwrap();
    assert_eq!(spawns.lines().count(), 1, "only its first run started one");
}

/// A message from cagents itself reopens the agent, and the person stops it by `stop`
/// before its provider can take the message: the courier gives it to nobody
/// afterwards, not even once the person has the agent carry on.
fn stopped_while_it_starts_for_cagents(stop: impl FnOnce(&SharedHost, AgentId)) {
    let (host, accepted, _) = stopped_agent(BootId::new("a-later-boot"));
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap());
    let agent = accepted.agent.id;
    let _chats = records_chats(&host, &root);
    hold_provider_initialization(&root);
    let message = cagents_says(&host, agent);
    let courier = mailbox::Courier::start(&host).unwrap();
    let gate = agent_gate(&host, agent);
    let starting = || {
        gate.lock()
            .unwrap()
            .as_ref()
            .filter(|claim| claim.admission.is_some())
            .map(|claim| claim.run)
    };
    eventually(
        || starting().is_some(),
        "the message never reopened the agent",
    );
    let run = starting().unwrap();

    stop(&host, agent);
    assert_withdrawn(&host, run);
    courier.wake_and_wait_for_scan();
    std::fs::write(root.join("initialize-release"), "").unwrap();
    eventually(|| gate.lock().unwrap().is_none(), "dispatch never settled");
    courier.wake_and_wait_for_scan();
    assert_eq!(prompts(&root), 1, "the provider never got it");
    assert_stays_stopped(&host, agent, message);

    let session = session_of(&host, agent);
    let id = session.id;
    crate::host::chat::process(&host, 7, ClientRequest::ChatAttach { session }).unwrap();
    idle(&host, id);
    crate::host::chat::process(&host, 7, send(id, "Carry on")).unwrap();
    eventually(|| prompts(&root) == 2, "the person's prompt never went");
    idle(&host, id);
    courier.wake_and_wait_for_scan();
    assert_eq!(prompts(&root), 2, "only the person's prompt went");
}

#[test]
fn stopping_an_agent_from_its_chat_while_it_starts_for_cagents_stands() {
    if in_child("stopping_an_agent_from_its_chat_while_it_starts_for_cagents_stands") {
        return;
    }
    stopped_while_it_starts_for_cagents(|host, agent| {
        let session = session_of(host, agent);
        let chat_id = session.id;
        crate::host::chat::process(host, 17, ClientRequest::ChatAttach { session }).unwrap();
        let stopped = crate::host::chat::process(
            host,
            17,
            ClientRequest::ChatCommand {
                chat_id,
                command: Command::Interrupt,
            },
        );
        assert!(
            matches!(stopped, Ok(ServerResponse::Accepted)),
            "{stopped:?}"
        );
    });
}

#[test]
fn interrupting_an_agent_while_it_starts_for_cagents_stands() {
    if in_child("interrupting_an_agent_while_it_starts_for_cagents_stands") {
        return;
    }
    stopped_while_it_starts_for_cagents(|host, agent| {
        process(
            host,
            Authority::default(),
            Operation::Control {
                agent,
                command: Control::Interrupt {
                    including_subagents: false,
                },
            },
        )
        .unwrap();
    });
}

/// Resuming names exactly one stopped conversation, and says what to do when
/// it cannot.
#[test]
fn resume_refuses_what_it_cannot_name_exactly() {
    if in_child("resume_refuses_what_it_cannot_name_exactly") {
        return;
    }
    let (host, _, _) = stopped_agent(crate::daemon::read_boot_id().unwrap());
    let error = resume(&host, "ffffffff".into()).unwrap_err();
    assert!(error.contains("No session or agent matches"), "{error}");
    let error = resume(&host, "ab".into()).unwrap_err();
    assert!(error.contains("at least 4 characters"), "{error}");
}

/// A closed agent leaves nothing to resume, and the refusal begins with the
/// words by which Candidates knows to start a new chat for a comment.
#[test]
fn a_closed_agent_has_no_conversation_to_resume() {
    if in_child("a_closed_agent_has_no_conversation_to_resume") {
        return;
    }
    let (host, accepted, _) = run_and_stop(crate::daemon::read_boot_id().unwrap(), false);
    let session = session_of(&host, accepted.agent.id);
    process(
        &host,
        Authority::default(),
        Operation::Close(accepted.agent.id),
    )
    .unwrap();
    for handle in [session.id.to_string(), accepted.agent.id.to_string()] {
        let error = resume(&host, handle).unwrap_err();
        assert!(
            error.starts_with(crate::agent_execution::NO_CONVERSATION),
            "{error}"
        );
    }
}

/// A terminal that no longer runs, as after a restart, isn't closed while a
/// pane shows it: a comment for its agent must not go to a new chat beside it.
#[test]
fn a_stopped_terminal_in_a_pane_is_not_called_closed() {
    use crate::model::{CardId, LaunchRecipe, TerminalContinuity, TerminalSession};
    if in_child("a_stopped_terminal_in_a_pane_is_not_called_closed") {
        return;
    }
    let (host, _, _) = run_and_stop(crate::daemon::read_boot_id().unwrap(), false);
    let project = std::path::PathBuf::from(std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap())
        .join("project");
    let recipe = LaunchRecipe {
        unset_environment: Default::default(),
        program: "claude".into(),
        arguments: Vec::new(),
        working_directory: project.clone(),
        environment: Default::default(),
    };
    let terminal = TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: recipe.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
    };
    let id = terminal.id;
    show_pane(&host, &project, CardId::new(), CardKind::Terminal(terminal));
    let error = resume(&host, id.to_string()).unwrap_err();
    assert!(error.contains("is still open"), "{error}");
    let error = resume(&host, TerminalId::new().to_string()).unwrap_err();
    assert!(
        error.starts_with(crate::agent_execution::NO_CONVERSATION),
        "{error}"
    );
}

/// An ID that was given out for a session since replaced, and that nothing
/// lists any more, still names its conversation.
#[test]
fn resume_finds_a_conversation_by_an_earlier_sessions_id() {
    if in_child("resume_finds_a_conversation_by_an_earlier_sessions_id") {
        return;
    }
    let (host, accepted, _) = stopped_agent(crate::daemon::read_boot_id().unwrap());
    let current = session_of(&host, accepted.agent.id).id;
    let earlier = crate::model::TerminalId::new();
    drop(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .succeed(earlier, current, None, |_| false)
            .unwrap(),
    );
    let resumed = resume(&host, earlier.to_string()).unwrap();
    assert_eq!(resumed.stopped, current, "{resumed:?}");
}

/// A successor of the agent's conversation that a pane prepared but never
/// started: prepared again on resume, as the pane does, rather than started
/// in place.
fn unstarted_successor(of: &chat::Session) -> chat::Session {
    let mut successor = of.clone();
    successor.id = crate::model::TerminalId::new();
    successor.proof = None;
    successor.terminal = None;
    successor.native_continuity = chat::NativeContinuity::ReconnectOnly;
    assert!(chat::is_unstarted_resume_successor(&successor));
    successor
}

/// An agent named by its ID resumes its own session even when its lineage
/// holds another stopped conversation. A successor of that conversation that
/// never started is prepared again, as its pane's Resume does, so while the
/// agent's process runs the conversation, resuming the successor starts no
/// second writer.
#[test]
fn resume_starts_no_second_writer_for_a_successor_that_never_started() {
    if in_child("resume_starts_no_second_writer_for_a_successor_that_never_started") {
        return;
    }
    let (host, accepted, conversation) = stopped_agent(crate::daemon::read_boot_id().unwrap());
    let project = std::path::PathBuf::from(std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap())
        .join("project");
    let mut before = session_of(&host, accepted.agent.id);
    before.launch.session_id = Some(conversation.clone());
    // One of the lineage, and one no lineage records.
    let in_lineage = unstarted_successor(&before);
    let registry = registry(&host).unwrap();
    drop(
        registry
            .lock()
            .unwrap()
            .succeed(in_lineage.id, before.id, None, |_| false)
            .unwrap(),
    );
    let elsewhere = unstarted_successor(&before);
    for successor in [&in_lineage, &elsewhere] {
        pane_in_a_new_channel(
            &host,
            &project,
            crate::model::CardId::new(),
            successor.clone(),
        );
    }

    let resumed = resume(&host, accepted.agent.id.to_string()[..8].into()).unwrap();
    assert_eq!(resumed.stopped, before.id, "{resumed:?}");
    assert_eq!(resumed.session, before.id);
    assert!(
        host.lock()
            .unwrap()
            .chats
            .get(&before.id)
            .is_some_and(|record| !record.handle().is_completed())
    );

    let refused = resume(&host, elsewhere.id.to_string()).unwrap_err();
    assert!(
        refused.contains("may still be writing to this conversation"),
        "{refused}"
    );
    assert_eq!(
        host.lock().unwrap().chats.len(),
        1,
        "nothing else runs the conversation"
    );
}

/// An agent whose run had succeeded, but whose command still ran when the
/// computer stopped, is listed with what it lost, until its conversation works again.
#[test]
fn a_stopped_agent_says_which_command_was_cut_off() {
    if in_child("a_stopped_agent_says_which_command_was_cut_off") {
        return;
    }
    let (host, accepted, _) = run_and_stop(BootId::new("a-later-boot"), false);
    let session = session_of(&host, accepted.agent.id);
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap());
    let why = || {
        let found = stopped_in(&host, Scope::Sessions(Sessions::All)).sessions;
        assert_eq!(found.len(), 1);
        found[0].failure.clone()
    };
    let _writer = records_chats(&host, &root);
    assert_eq!(why(), None, "nothing was running");
    crate::host::unfinished::commands(&host, &session, &["Run host tests".into()]);
    assert_eq!(why(), None, "the command still runs");
    crate::host::unfinished::restored(&host);
    assert_eq!(
        why().as_deref(),
        Some("cut off; 1 command was still running: Run host tests")
    );
    let lost = |authority: &Authority| -> Vec<_> {
        super::super::losses(&host, authority)
            .unwrap()
            .into_iter()
            .map(|lost| (lost.agent, lost.why))
            .collect()
    };
    let person = Authority::default();
    let known = vec![(accepted.agent.id, why().unwrap())];
    assert_eq!(lost(&person), known);
    // It says how a provider ended that failed the last run, and of no other.
    let exit = || {
        super::super::losses(&host, &person).unwrap()[0]
            .exit
            .clone()
    };
    assert_eq!(exit(), None);
    let ends = |state: State, diagnostic: Option<String>| {
        let registry = registry(&host).unwrap();
        let registry = registry.lock().unwrap();
        let mut run = registry.agent_run(accepted.run.id).unwrap();
        run.state = state;
        run.result.diagnostic = diagnostic;
        registry
            .fixture_connection()
            .execute(
                "UPDATE agent_runs SET state=?1, record=?2 WHERE id=?3",
                [
                    state.key().to_owned(),
                    serde_json::to_string(&run).unwrap(),
                    run.id.to_string(),
                ],
            )
            .unwrap();
    };
    let crash = crate::agent_execution::ProviderExit::Status(3).diagnostic();
    ends(State::Failed, Some(crash));
    assert_eq!(exit().as_deref(), Some("exit 3"));
    ends(State::Succeeded, None);
    assert_eq!(exit(), None);
    // The person reads it of an agent another one started too, as they read
    // its status; an agent reads only that of its own.
    let project = root.join("project");
    let other = submit(
        &host,
        &person,
        Submit {
            name: None,
            destination: Destination::New(Spec {
                provider: Provider::Claude,
                account: None,
                target: Target {
                    repository: project.clone(),
                    directory: project,
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            }),
            prompt: "Read the owned fixture".into(),
            idempotency_key: "other".into(),
        },
    )
    .unwrap();
    assert_eq!(settled(&host, other.run.id).state, State::Succeeded);
    let asking = session_of(&host, other.agent.id).id;
    let agent = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(asking)
        .unwrap();
    assert!(lost(&agent).is_empty());
    let origin = serde_json::to_string(&super::super::origin(&host, &agent).unwrap()).unwrap();
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .fixture_connection()
        .execute(
            "UPDATE agents SET origin=?1, record=json_set(record,'$.origin',json(?1)) WHERE id=?2",
            [origin, accepted.agent.id.to_string()],
        )
        .unwrap();
    assert_eq!(lost(&person), known);
    assert_eq!(lost(&agent), known);
    // Another session that reopened the conversation has not made it good.
    let unfinished = host.services().unfinished().unwrap();
    let mut reopened = session.clone();
    reopened.id = crate::model::TerminalId::new();
    assert_eq!(unfinished.lost(&reopened).as_ref(), Some(&known[0].1));
    crate::host::unfinished::activity(&host, &reopened, crate::agent::ActivityState::Working);
    assert_eq!(unfinished.lost(&reopened), None);
    assert!(lost(&person).is_empty());
}

/// A later release can leave a run in a state this one has no word for. Its
/// agent keeps no other out of a list, and isn't told of as one that stopped.
#[test]
fn a_run_in_an_unknown_state_fails_no_list() {
    if in_child("a_run_in_an_unknown_state_fails_no_list") {
        return;
    }
    let (host, accepted, _) = run_and_stop(BootId::new("a-later-boot"), false);
    let session = session_of(&host, accepted.agent.id);
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap());
    let _writer = records_chats(&host, &root);
    crate::host::unfinished::commands(&host, &session, &["Run host tests".into()]);
    crate::host::unfinished::restored(&host);
    let person = Authority::default();
    let other = submit(
        &host,
        &person,
        Submit {
            name: None,
            destination: Destination::New(accepted.agent.spec.clone()),
            prompt: "Read the owned fixture".into(),
            idempotency_key: "other".into(),
        },
    )
    .unwrap();
    assert_eq!(settled(&host, other.run.id).state, State::Succeeded);
    let listed = || -> Vec<_> {
        let Reply::Listed(agents) = process(&host, person.clone(), Operation::List).unwrap() else {
            panic!("list reply")
        };
        agents.into_iter().map(|summary| summary.agent.id).collect()
    };
    let lost = || super::super::losses(&host, &person).unwrap().len();
    assert_eq!(listed(), [other.agent.id, accepted.agent.id]);
    assert_eq!(lost(), 1);
    let changed = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .fixture_connection()
        .execute(
            "UPDATE agent_runs SET state = 'later', record = json_set(record, '$.state', 'Later')
             WHERE id = ?1",
            [accepted.run.id.to_string()],
        );
    assert_eq!(changed.unwrap(), 1);
    assert_eq!(listed(), [other.agent.id]);
    assert_eq!(lost(), 0);
}

/// An agent no pane shows is listed in the scope it was placed in, and only
/// while its session is the one its lineage last continued.
#[test]
fn an_agent_no_pane_shows_is_listed_in_its_own_scope_while_it_is_latest() {
    if in_child("an_agent_no_pane_shows_is_listed_in_its_own_scope_while_it_is_latest") {
        return;
    }
    let (host, accepted, _) = run_and_stop(crate::daemon::read_boot_id().unwrap(), false);
    let session = session_of(&host, accepted.agent.id);
    let project = std::path::PathBuf::from(std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap())
        .join("project");
    let ids = |scope| {
        stopped_in(&host, scope)
            .sessions
            .iter()
            .map(|stopped| stopped.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(Scope::Sessions(Sessions::All)), [session.id]);
    assert_eq!(
        ids(Scope::Sessions(Sessions::Project(project.clone()))),
        [session.id]
    );
    let agent = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap();
    if let crate::agent_execution::Placement::Channel(channel) = agent.placement {
        assert_eq!(ids(Scope::Channel(Some(channel))), [session.id]);
    }
    // Another channel of the project is not where it was placed.
    let elsewhere = crate::model::ChannelId::new();
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .apply(&ModelEdit::CreateChannel {
            id: elsewhere,
            repository: project,
            title: "Elsewhere".into(),
            title_source: Default::default(),
            checkout: None,
        })
        .unwrap();
    assert!(ids(Scope::Channel(Some(elsewhere))).is_empty());

    drop(
        // A successor its agent did not take over continued the conversation
        // since, so reopening the agent's session would be stale.
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .succeed(crate::model::TerminalId::new(), session.id, None, |_| false)
            .unwrap(),
    );
    assert!(ids(Scope::Sessions(Sessions::All)).is_empty());
}

/// A message to a stopped session names the command that resumes it to a
/// sender that may run it, and otherwise says the person can.
#[test]
fn a_message_to_a_stopped_session_names_resume_only_to_who_may_run_it() {
    use crate::agent_execution::mailbox::{Outgoing, To};
    if in_child("a_message_to_a_stopped_session_names_resume_only_to_who_may_run_it") {
        return;
    }
    let (host, accepted, conversation) = stopped_agent(crate::daemon::read_boot_id().unwrap());
    let project = std::path::PathBuf::from(std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap())
        .join("project");
    // A chat only its pane holds, which no agent owns.
    let mut paned = session_of(&host, accepted.agent.id);
    paned.id = crate::model::TerminalId::new();
    paned.launch.session_id = Some(conversation);
    pane_in_a_new_channel(&host, &project, crate::model::CardId::new(), paned.clone());
    let send = |authority: Authority| {
        process(
            &host,
            authority,
            Operation::SendMessage(Outgoing {
                to: To::Session(paned.id.to_string()),
                body: "Are you there?".into(),
                wait_ms: None,
            }),
        )
        .unwrap_err()
    };
    let person = send(Authority::default());
    assert!(
        person.contains(&format!(
            "Resume its conversation first with `cagents resume {}`",
            paned.id
        )),
        "{person}"
    );

    // A session that did not start it may not resume it.
    let sender = submit(
        &host,
        &Authority::default(),
        Submit {
            name: None,
            destination: Destination::New(Spec {
                provider: Provider::Claude,
                account: None,
                target: Target {
                    repository: project.clone(),
                    directory: project.clone(),
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            }),
            prompt: "Read the owned fixture".into(),
            idempotency_key: "sender".into(),
        },
    )
    .unwrap();
    assert_eq!(settled(&host, sender.run.id).state, State::Succeeded);
    let sending = session_of(&host, sender.agent.id).id;
    let authority = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(sending)
        .unwrap();
    let agent = send(authority);
    assert!(
        agent.contains(&format!(
            "The person can resume its conversation with `cagents resume {}`",
            paned.id
        )),
        "{agent}"
    );
    assert!(!agent.contains("Resume its conversation first"), "{agent}");

    // One with Full approvals may, and is told how.
    let full = send(session_in_mode(&host, "bypassPermissions"));
    assert!(
        full.contains(&format!(
            "Resume its conversation first with `cagents resume {}`",
            paned.id
        )),
        "{full}"
    );
}

/// Whether the person asked for sessions to resume when this computer starts.
fn opt_in(resume: bool) {
    let path = crate::instance::settings_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let settings = crate::settings::AppSettings {
        resume_sessions_after_reboot: resume,
        ..Default::default()
    };
    crate::settings::save(path, &settings).unwrap();
}

/// The daemon's own resume as it runs once the daemon serves.
fn after_boot(host: &SharedHost) -> AfterBoot {
    crate::host::agent_execution::resume::resume_once_per_boot(&Arc::downgrade(host))
}

fn ran(outcome: AfterBoot) -> Pass {
    match outcome {
        AfterBoot::Ran(pass) => pass,
        other => panic!("the resume did not run: {other:?}"),
    }
}

#[test]
fn ready_restore_leaves_an_unopened_idle_agent_for_its_next_prompt() {
    if in_child("ready_restore_leaves_an_unopened_idle_agent_for_its_next_prompt") {
        return;
    }
    use crate::upgrade::handoff::{Chat, Checkpoint, Phase, Store};

    let (host, request, path) = fixture();
    let person = Authority::default();
    let accepted = submit(&host, &person, request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let (confirmed, conversation) = confirmed_conversation(&host, &path, &accepted);
    let source = session_of(&host, accepted.agent.id);
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .bind_agent(
            accepted.agent.id,
            Some(&HostedSession::Chat(source.clone())),
            HostedSession::Chat(confirmed.clone()),
        )
        .unwrap();
    let (proof, handle) = {
        let state = host.lock().unwrap();
        (state.proof().clone(), state.chats[&source.id].handle())
    };
    // The accepted update has an exact conversation and its provider has
    // stopped. Leave the agent bound as it was when the daemon prepared it.
    assert!(!source.native_continuity.retains_provider());
    let mut launch = confirmed.launch;
    chat::protocol::align_resume_identity(&mut launch).unwrap();
    let store = Store::discover().unwrap();
    let mut checkpoint = Checkpoint::new(
        proof.clone(),
        vec![],
        vec![],
        vec![Chat {
            source: source.clone(),
            previous_sources: vec![],
            launch,
        }],
    );
    handle.close().unwrap();
    checkpoint.phase = Phase::Ready;
    store.save(&checkpoint).unwrap();
    drop(host);

    let root = path.parent().unwrap();
    let processes = root.join("proc");
    std::fs::create_dir(&processes).unwrap();
    let replacement = daemon_on(proof.boot_id.clone());
    let restored =
        crate::host::state::restore_upgrade_with_digest(&replacement, &processes, None).unwrap();
    assert!(restored.unattached.is_empty());
    assert!(!replacement.lock().unwrap().chats.contains_key(&source.id));
    assert_eq!(
        std::fs::read_to_string(root.join("spawns"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    let model = registry(&replacement).unwrap();
    assert!(
        model
            .lock()
            .unwrap()
            .agent_process_ended(accepted.agent.id)
            .unwrap()
    );
    assert!(store.load().unwrap().is_none());
    drop(model);
    drop(replacement);

    // The process proof survives another daemon restart, without needing the
    // original Ready checkpoint or an in-memory parked attachment.
    let replacement = daemon_on(proof.boot_id);
    let (next, receipt) = prompt(
        &replacement,
        &person,
        Submit {
            name: None,
            destination: Destination::Existing(accepted.agent.id),
            prompt: "Continue the deferred conversation".into(),
            idempotency_key: "after-deferred-startup".into(),
        },
        false,
    )
    .unwrap();
    assert_eq!(receipt, Start::Sent { resumed: true });
    assert_eq!(settled(&replacement, next.run.id).state, State::Succeeded);
    let (reopened, identity) = confirmed_conversation(&replacement, &path, &next);
    assert_eq!(reopened.id, source.id);
    assert_eq!(identity, conversation);
    assert_eq!(
        std::fs::read_to_string(root.join("spawns"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    assert_eq!(
        std::fs::read_to_string(root.join("prompts"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    crate::host::finish_chat_shutdown(&replacement).unwrap();
}

/// The boot whose resume ran to the end, as the daemon recorded it.
fn handled_boot() -> Option<String> {
    let path = crate::instance::project_dirs()
        .unwrap()
        .data_local_dir()
        .join("resumed-boot");
    std::fs::read_to_string(path)
        .ok()
        .map(|boot| boot.trim().to_owned())
}

fn stopped_ids(host: &SharedHost) -> Vec<crate::model::TerminalId> {
    stopped_in(host, Scope::Sessions(Sessions::All))
        .sessions
        .iter()
        .map(|stopped| stopped.id)
        .collect()
}

/// Timed as one ordinary boot pass over a saved inventory. Missing worktrees
/// keep provider launch time out of the measurement.
#[test]
fn boot_pass_checks_a_large_saved_inventory() {
    if in_child("boot_pass_checks_a_large_saved_inventory") {
        return;
    }
    use crate::{agent_execution::Placement, model::CardId, workspace_model::views::Pane};

    const SESSIONS: usize = 96;
    opt_in(true);
    let (host, _, path) = fixture();
    let project = path.parent().unwrap().join("project");
    let mut earlier = host.lock().unwrap().proof().clone();
    earlier.boot_id = BootId::new("earlier-boot");
    let account = crate::account::Account::system(Provider::Claude);
    let panes = (0..SESSIONS)
        .map(|index| {
            let mut session = chat::fresh_session(
                Provider::Claude,
                TerminalId::new(),
                project.join(format!("removed-{index}")),
                &account,
            )
            .unwrap();
            session.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
            session.proof = Some(earlier.clone());
            Pane {
                id: CardId::new(),
                title: format!("Stopped session {index}"),
                user_title: None,
                agent_title: None,
                pending_terminal_start: false,
                width_fraction: 1.0,
                kind: CardKind::Chat(session),
                scope: Some(project.clone()),
            }
        })
        .collect();
    registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .apply(&ModelEdit::SeedView {
            scope: Placement::Worktree {
                repository: project.clone(),
                path: project,
            },
            closed: Vec::new(),
            panes,
        })
        .unwrap();

    let listings = super::super::directory::full_listing_count();
    let started = Instant::now();
    let pass = ran(after_boot(&host));
    eprintln!(
        "Boot pass over {SESSIONS} saved sessions took {:?}",
        started.elapsed()
    );
    assert!(
        !pass.interrupted && pass.left.is_empty() && pass.resumed.is_empty(),
        "{pass:?}"
    );
    assert_eq!(super::super::directory::full_listing_count() - listings, 1);
    assert_eq!(pass.failed.len(), SESSIONS);
    assert!(
        pass.failed
            .iter()
            .all(|(_, reason)| reason.contains("working directory"))
    );
    assert!(host.lock().unwrap().chats.is_empty());
}

/// The first daemon after a reboot reopens, by itself, what the earlier boot
/// ran, as `cagents resume --all` would; the agent follows, and the boot is
/// recorded as resumed.
#[test]
fn after_a_reboot_the_daemon_resumes_what_an_earlier_boot_ran() {
    if in_child("after_a_reboot_the_daemon_resumes_what_an_earlier_boot_ran") {
        return;
    }
    opt_in(true);
    let (host, accepted, conversation) = stopped_agent(BootId::new("a-later-boot"));
    let before = session_of(&host, accepted.agent.id);
    let pass = ran(after_boot(&host));
    assert!(pass.failed.is_empty() && pass.left.is_empty(), "{pass:?}");
    assert!(!pass.interrupted);
    assert_eq!(
        pass.resumed
            .iter()
            .map(|resumed| resumed.stopped)
            .collect::<Vec<_>>(),
        [before.id]
    );
    let after = session_of(&host, accepted.agent.id);
    assert_eq!(after.launch.session_id, Some(conversation));
    assert_eq!(after.proof.as_ref(), Some(host.lock().unwrap().proof()));
    assert!(stopped_ids(&host).is_empty());
    assert_eq!(handled_boot().as_deref(), Some("a-later-boot"));
}

#[test]
fn boot_resumes_a_pane_whose_agent_is_outside_the_open_agent_list() {
    if in_child("boot_resumes_a_pane_whose_agent_is_outside_the_open_agent_list") {
        return;
    }
    opt_in(true);
    let (host, accepted, conversation) = stopped_agent(BootId::new("a-later-boot"));
    let before = session_of(&host, accepted.agent.id);
    let store = registry(&host).unwrap();
    let path = store.lock().unwrap().path().to_owned();
    // Seed newer open agents without starting any more providers.
    let inserted = rusqlite::Connection::open(path)
        .unwrap()
        .execute(
            "WITH RECURSIVE numbers(n) AS (
                VALUES(1) UNION ALL SELECT n + 1 FROM numbers WHERE n < 1024
             ), newer(id) AS (
                SELECT printf('00000000-0000-4000-8000-%012x', n) FROM numbers
             )
             INSERT INTO agents(id, origin, record, closed)
             SELECT newer.id, agents.origin,
                    json_set(agents.record, '$.id', newer.id, '$.session', NULL, '$.name', NULL), 0
             FROM agents CROSS JOIN newer WHERE agents.id = ?1",
            [accepted.agent.id.to_string()],
        )
        .unwrap();
    assert_eq!(inserted, 1024);
    assert!(
        store
            .lock()
            .unwrap()
            .agents(None)
            .unwrap()
            .iter()
            .all(|agent| agent.id != accepted.agent.id)
    );

    let pass = ran(after_boot(&host));
    assert!(pass.failed.is_empty(), "{pass:?}");
    assert_eq!(pass.resumed.len(), 1, "{pass:?}");
    assert_eq!(pass.resumed[0].stopped, before.id);
    assert_eq!(pass.resumed[0].agent, Some(accepted.agent.id));
    assert_eq!(
        session_of(&host, accepted.agent.id).launch.session_id,
        Some(conversation)
    );
}

/// An agent started from a shell, which no pane shows, resumes too.
#[test]
fn after_a_reboot_an_agent_no_pane_shows_resumes_too() {
    if in_child("after_a_reboot_an_agent_no_pane_shows_resumes_too") {
        return;
    }
    opt_in(true);
    let (host, accepted, _) = run_and_stop(BootId::new("a-later-boot"), false);
    assert!(panes(&host).is_empty());
    let before = session_of(&host, accepted.agent.id);
    let pass = ran(after_boot(&host));
    assert!(pass.failed.is_empty() && pass.left.is_empty(), "{pass:?}");
    assert_eq!(
        pass.resumed
            .iter()
            .map(|resumed| (resumed.stopped, resumed.agent))
            .collect::<Vec<_>>(),
        [(before.id, Some(accepted.agent.id))]
    );
    let after = session_of(&host, accepted.agent.id);
    assert_eq!(after.proof.as_ref(), Some(host.lock().unwrap().proof()));
}

#[test]
fn boot_does_not_resume_an_archived_automation_chat() {
    if in_child("boot_does_not_resume_an_archived_automation_chat") {
        return;
    }
    assert_boot_leaves_automation_chat_stopped(false);
}

#[test]
fn boot_does_not_resume_a_chat_the_scheduler_can_archive() {
    if in_child("boot_does_not_resume_a_chat_the_scheduler_can_archive") {
        return;
    }
    assert_boot_leaves_automation_chat_stopped(true);
}

fn assert_boot_leaves_automation_chat_stopped(workspace_visible: bool) {
    opt_in(true);
    let (host, accepted, _) = run_and_stop(BootId::new("a-later-boot"), false);
    let before = session_of(&host, accepted.agent.id);
    let store = registry(&host).unwrap();
    let path = store.lock().unwrap().path().to_owned();
    let origin = serde_json::to_string(&Origin::Automation {
        id: uuid::Uuid::new_v4(),
    })
    .unwrap();
    // Both a visible untouched run and an archived run retain the exact
    // stopped session. The scheduler can archive the first during boot.
    rusqlite::Connection::open(path)
        .unwrap()
        .execute(
            "UPDATE agents SET workspace_visible=?3, origin=?2,
                 record=json_set(record,'$.origin',json(?2)) WHERE id=?1",
            rusqlite::params![accepted.agent.id.to_string(), origin, workspace_visible],
        )
        .unwrap();

    let pass = ran(after_boot(&host));
    assert!(
        pass.resumed.is_empty() && pass.failed.is_empty() && pass.left.is_empty(),
        "{pass:?}"
    );
    assert!(!pass.interrupted);
    assert!(host.lock().unwrap().chats.is_empty());
    assert_eq!(session_of(&host, accepted.agent.id), before);
    assert_eq!(stopped_ids(&host).is_empty(), !workspace_visible);
}

/// An agent in a terminal whose computer restarted: what it ran in, its
/// console, and the daemon of the next boot.
#[cfg(target_os = "linux")]
struct EndedConsole {
    root: std::path::PathBuf,
    agent: AgentId,
    session: crate::chat::Session,
    console: crate::model::TerminalSession,
    host: SharedHost,
}

#[cfg(target_os = "linux")]
fn console_ended_with_the_computer(in_a_pane: bool) -> EndedConsole {
    use crate::{model::CardId, workspace_model::views::Pane};

    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap().to_path_buf();
    install_console(&root);
    let Destination::New(spec) = &mut request.destination else {
        unreachable!();
    };
    spec.surface = Surface::Terminal;
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let (session, _) = confirmed_conversation(&host, &path, &accepted);
    assert!(session.terminal.is_none());
    let agent_id = accepted.agent.id;
    let pane_id = CardId::from_uuid(agent_id.as_uuid());
    let store = registry(&host).unwrap();
    let console = {
        let mut store = store.lock().unwrap();
        let agent = store.agent(agent_id).unwrap();
        let console = agent.console.unwrap();
        store
            .bind_agent(
                agent_id,
                agent.session.as_ref(),
                HostedSession::Chat(session.clone()),
            )
            .unwrap();
        if in_a_pane {
            store
                .apply(&ModelEdit::SeedView {
                    scope: agent.placement,
                    closed: Vec::new(),
                    panes: vec![Pane {
                        id: pane_id,
                        title: "Saved agent console".into(),
                        user_title: None,
                        agent_title: None,
                        pending_terminal_start: false,
                        width_fraction: 1.0,
                        kind: CardKind::Terminal(console.clone()),
                        scope: None,
                    }],
                })
                .unwrap();
        }
        console
    };
    let terminal = host.lock().unwrap().terminals[&console.id].handle.clone();
    terminal.shutdown().unwrap();
    drop(terminal);
    crate::host::finish_chat_shutdown(&host).unwrap();
    drop(host);

    EndedConsole {
        root,
        agent: agent_id,
        session,
        console,
        host: daemon_on(BootId::new("console-recovery-after-boot")),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn an_agent_whose_console_ended_with_the_computer_reopens_with_another() {
    if isolated_with_console_cli(
        "host::agent_execution::tests::resume::an_agent_whose_console_ended_with_the_computer_reopens_with_another",
    )
    .is_some()
    {
        return;
    }
    let EndedConsole {
        root,
        agent: agent_id,
        session,
        console,
        host,
    } = console_ended_with_the_computer(true);
    let pane_id = crate::model::CardId::from_uuid(agent_id.as_uuid());
    opt_in(true);
    let pass = ran(after_boot(&host));
    assert!(pass.resumed.is_empty() && pass.failed.is_empty());
    assert!(
        stopped_in(&host, Scope::Sessions(Sessions::All))
            .sessions
            .is_empty()
    );
    {
        let state = host.lock().unwrap();
        assert!(state.chats.is_empty() && state.terminals.is_empty());
    }

    let store = registry(&host).unwrap();
    let error = crate::host::agent_execution::resume::resume(
        &host,
        &Authority::default(),
        &agent_id.to_string(),
    )
    .unwrap_err();
    assert!(error.contains("Send the agent a prompt"), "{error}");

    let accepted = submit(
        &host,
        &Authority::default(),
        Submit {
            name: None,
            destination: Destination::Existing(agent_id),
            prompt: "Go on with a console".into(),
            idempotency_key: "after-console-reboot".into(),
        },
    )
    .unwrap();
    let ended = settled(&host, accepted.run.id);
    assert_eq!(ended.state, State::Succeeded, "{ended:?}");
    assert_eq!(
        std::fs::read_to_string(root.join("spawns")).unwrap(),
        "spawn\nspawn\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("prompts")).unwrap(),
        "prompt\nprompt\n"
    );
    let store = store.lock().unwrap();
    let bound = store.agent(agent_id).unwrap();
    let Some(HostedSession::Chat(reopened)) = &bound.session else {
        panic!("the agent has a conversation: {bound:?}");
    };
    assert_ne!(reopened.proof, session.proof);
    let opened = bound.console.unwrap();
    assert_ne!(opened, console, "the console is another one");
    assert_eq!(
        store.pane_view(pane_id).unwrap().unwrap().panes[0].kind,
        CardKind::Terminal(opened.clone())
    );
    let state = host.lock().unwrap();
    assert_eq!(state.chats.len(), 1);
    assert_eq!(state.terminals.len(), 1);
    assert!(!state.terminals[&opened.id].handle.is_completed());
}

/// Nothing runs in a console after a restart, so the agent's pane shows its
/// conversation instead, which can be read and resumed there (#5096).
#[cfg(target_os = "linux")]
#[test]
fn after_a_reboot_the_pane_of_an_agent_in_a_terminal_shows_its_conversation() {
    if isolated_with_console_cli(
        "host::agent_execution::tests::resume::after_a_reboot_the_pane_of_an_agent_in_a_terminal_shows_its_conversation",
    )
    .is_some()
    {
        return;
    }
    let ended = console_ended_with_the_computer(true);
    let host = &ended.host;
    let shown = || {
        let store = registry(host).unwrap();
        let store = store.lock().unwrap();
        let pane = crate::model::CardId::from_uuid(ended.agent.as_uuid());
        assert_eq!(store.agent(ended.agent).unwrap().console, None);
        store.pane_view(pane).unwrap().unwrap().panes[0]
            .kind
            .clone()
    };

    // An automation's run keeps its terminal, which holds its saved output.
    let store = registry(host).unwrap();
    let path = store.lock().unwrap().path().to_owned();
    let started_by = |origin: Origin| {
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE agents SET origin=?2,
                     record=json_set(record,'$.origin',json(?2)) WHERE id=?1",
                rusqlite::params![
                    ended.agent.to_string(),
                    serde_json::to_string(&origin).unwrap()
                ],
            )
            .unwrap();
    };
    let console = || store.lock().unwrap().agent(ended.agent).unwrap().console;
    started_by(Origin::Automation {
        id: uuid::Uuid::new_v4(),
    });
    crate::host::agent_execution::resume_after_boot(Arc::downgrade(host));
    assert!(console().is_some_and(|kept| kept.id == ended.console.id));
    started_by(Origin::User);
    // As a daemon that stopped it before the computer did recorded.
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE agents SET record=json_set(record,'$.process_end',session_id) WHERE id=?1",
            [ended.agent.to_string()],
        )
        .unwrap();

    // Twice, as a daemon restarted within the boot does it again.
    for _ in 0..2 {
        crate::host::agent_execution::resume_after_boot(Arc::downgrade(host));
        let CardKind::Chat(chat) = shown() else {
            panic!("the pane shows the conversation");
        };
        assert_eq!(chat.id, ended.session.id);
        assert_eq!(chat.launch.session_id, ended.session.launch.session_id);
        assert_eq!(chat.terminal, None);
        assert!(host.lock().unwrap().chats.is_empty(), "nothing started");
    }
    let stopped = || {
        let store = store.lock().unwrap();
        store.agent_process_ended(ended.agent).unwrap()
    };
    assert!(stopped(), "its stop is still recorded");

    crate::host::agent_execution::resume::resume(
        host,
        &Authority::default(),
        &ended.agent.to_string(),
    )
    .unwrap();
    assert!(!stopped());
    assert_eq!(
        std::fs::read_to_string(ended.root.join("spawns")).unwrap(),
        "spawn\nspawn\n"
    );
}

/// A window finds an agent in a terminal by its console until a pane shows it.
#[cfg(target_os = "linux")]
#[test]
fn after_a_reboot_an_agent_no_pane_shows_keeps_its_console() {
    if isolated_with_console_cli(
        "host::agent_execution::tests::resume::after_a_reboot_an_agent_no_pane_shows_keeps_its_console",
    )
    .is_some()
    {
        return;
    }
    let ended = console_ended_with_the_computer(false);
    crate::host::agent_execution::resume_after_boot(Arc::downgrade(&ended.host));
    let store = registry(&ended.host).unwrap();
    let agent = store.lock().unwrap().agent(ended.agent).unwrap();
    assert!(
        agent
            .console
            .is_some_and(|kept| kept.id == ended.console.id)
    );
}

/// With the setting on, a conversation whose terminal ended with the computer
/// goes on in its pane, as one that had none does.
#[cfg(target_os = "linux")]
#[test]
fn after_a_reboot_an_agent_whose_terminal_ended_resumes_when_asked_to() {
    if isolated_with_console_cli(
        "host::agent_execution::tests::resume::after_a_reboot_an_agent_whose_terminal_ended_resumes_when_asked_to",
    )
    .is_some()
    {
        return;
    }
    let ended = console_ended_with_the_computer(true);
    opt_in(true);
    crate::host::agent_execution::resume_after_boot(Arc::downgrade(&ended.host));
    let resumed = session_of(&ended.host, ended.agent);
    assert_eq!(
        resumed.proof.as_ref(),
        Some(ended.host.lock().unwrap().proof())
    );
    assert_eq!(
        std::fs::read_to_string(ended.root.join("spawns")).unwrap(),
        "spawn\nspawn\n"
    );
    let store = registry(&ended.host).unwrap();
    let pane = crate::model::CardId::from_uuid(ended.agent.as_uuid());
    let view = store.lock().unwrap().pane_view(pane).unwrap().unwrap();
    assert!(matches!(&view.panes[0].kind, CardKind::Chat(chat) if chat.id == resumed.id));
}

/// The first daemon of a boot cannot tell whether a conversation this boot
/// ran still has a writer, so it leaves it for the person.
#[test]
fn a_conversation_this_boot_ran_is_not_resumed_by_itself() {
    if in_child("a_conversation_this_boot_ran_is_not_resumed_by_itself") {
        return;
    }
    opt_in(true);
    let (host, accepted, _) = stopped_agent(crate::daemon::read_boot_id().unwrap());
    let before = session_of(&host, accepted.agent.id);
    let pass = ran(after_boot(&host));
    assert!(
        pass.resumed.is_empty() && pass.failed.is_empty() && pass.left.is_empty(),
        "{pass:?}"
    );
    assert_eq!(stopped_ids(&host), [before.id]);
}

#[test]
fn a_history_reader_is_listed_and_upgraded_to_a_provider() {
    if in_child("a_history_reader_is_listed_and_upgraded_to_a_provider") {
        return;
    }
    use crate::terminal_ipc::{ClientRequest, ServerResponse};

    let (host, _, path) = fixture();
    let root = path.parent().unwrap();
    let project = root.join("project");
    let cwd = project.join("removed");
    let mut saved = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        cwd.clone(),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    let conversation = uuid::Uuid::new_v4().to_string();
    saved.launch.session_id = Some(conversation.clone());
    let live_proof = host.lock().unwrap().proof().clone();
    let mut old_proof = live_proof.clone();
    old_proof.boot_id = BootId::new("earlier-boot");
    saved.proof = Some(old_proof);
    let sanitized: String = cwd
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let history = root.join("home/.claude/projects").join(sanitized);
    std::fs::create_dir_all(&history).unwrap();
    std::fs::write(
        history.join(format!("{conversation}.jsonl")),
        format!(
            "{}\n",
            serde_json::json!({
                "type": "user", "uuid": "u1", "sessionId": conversation,
                "message": { "role": "user", "content": "Saved question" }
            })
        ),
    )
    .unwrap();
    pane_in_a_new_channel(&host, &project, crate::model::CardId::new(), saved.clone());

    let mut requested = saved.clone();
    requested.proof = Some(live_proof.clone());
    let response =
        crate::host::chat::process(&host, 7, ClientRequest::ChatAttach { session: requested })
            .unwrap();
    assert!(matches!(response, ServerResponse::ChatAttached { .. }));
    let reader = host.lock().unwrap().chats[&saved.id].handle();
    assert!(reader.is_read_only_history());
    assert!(!reader.is_completed(), "the reader itself is still open");
    assert_eq!(stopped_ids(&host), [saved.id]);
    let error = resume(&host, saved.id.to_string()).unwrap_err();
    assert!(
        error.contains("working directory") && error.contains("missing"),
        "{error}"
    );
    assert!(!root.join("spawns").exists());
    assert!(
        host.lock().unwrap().chats[&saved.id]
            .handle()
            .same_attachment(&reader)
    );
    // The daemon ends only once nothing holds the reader that it replaces.
    drop(reader);

    std::fs::create_dir(&cwd).unwrap();
    opt_in(true);
    let pass = ran(after_boot(&host));
    assert!(pass.failed.is_empty() && pass.left.is_empty(), "{pass:?}");
    assert_eq!(pass.resumed.len(), 1, "{pass:?}");
    assert_eq!(pass.resumed[0].session, saved.id);
    assert!(!pass.resumed[0].already_running);
    let current = host.lock().unwrap().chats[&saved.id].current_session();
    assert_eq!(
        current.launch.session_id.as_deref(),
        Some(conversation.as_str())
    );
    assert!(host.lock().unwrap().chats[&saved.id].provider_running());
    assert_eq!(panes(&host).pop().unwrap().proof, Some(live_proof));
    assert!(resume(&host, saved.id.to_string()).unwrap().already_running);
    assert_eq!(
        std::fs::read_to_string(root.join("spawns"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    assert!(!root.join("prompts").exists());
    crate::host::finish_chat_shutdown(&host).unwrap();
}

/// Legacy chat conversion kept the descriptor of the retired provider CLI.
#[test]
fn an_earlier_boots_converted_claude_chat_reopens_only_its_native_writer() {
    if in_child("an_earlier_boots_converted_claude_chat_reopens_only_its_native_writer") {
        return;
    }
    opt_in(true);
    let (host, request, path) = fixture();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let (mut chat, _) = confirmed_conversation(&host, &path, &accepted);
    let recipe = chat.launch.recipe.clone();
    chat.terminal = Some(Box::new(
        crate::terminal_ipc::TerminalDescriptor::relaunchable(chat.id, recipe, None).session,
    ));
    pane_in_a_new_channel(
        &host,
        &path.parent().unwrap().join("project"),
        crate::model::CardId::from_uuid(accepted.agent.id.as_uuid()),
        chat.clone(),
    );
    crate::host::finish_chat_shutdown(&host).unwrap();
    drop(host);

    let host = daemon_on(crate::daemon::read_boot_id().unwrap());
    let pass = ran(after_boot(&host));
    assert!(
        pass.resumed.is_empty() && pass.failed.is_empty() && pass.left.is_empty(),
        "{pass:?}"
    );
    assert_eq!(stopped_ids(&host), [chat.id]);
    drop(host);

    let host = daemon_on(BootId::new("a-later-boot"));
    let pass = ran(after_boot(&host));
    assert!(pass.failed.is_empty() && pass.left.is_empty(), "{pass:?}");
    assert_eq!(pass.resumed.len(), 1, "{pass:?}");
    assert_eq!(pass.resumed[0].session, chat.id);
    assert!(host.lock().unwrap().terminals.is_empty());
    assert!(panes(&host)[0].terminal.is_none());
    assert_eq!(
        std::fs::read_to_string(path.with_file_name("prompts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    crate::host::finish_chat_shutdown(&host).unwrap();
}

/// Once a boot's resume ran, here with the setting off, a daemon restarted
/// within that boot resumes nothing by itself, even what an earlier boot ran
/// and the setting now asks for. The next boot's first daemon does.
#[test]
fn a_daemon_restarted_within_one_boot_resumes_nothing_by_itself() {
    if in_child("a_daemon_restarted_within_one_boot_resumes_nothing_by_itself") {
        return;
    }
    opt_in(false);
    let (host, accepted, _) = stopped_agent(BootId::new("a-later-boot"));
    let before = session_of(&host, accepted.agent.id);
    assert!(matches!(after_boot(&host), AfterBoot::Off));
    assert_eq!(handled_boot().as_deref(), Some("a-later-boot"));
    assert_eq!(stopped_ids(&host), [before.id]);

    // Turned on within the boot, then the daemon restarts.
    opt_in(true);
    drop(host);
    let host = daemon_on(BootId::new("a-later-boot"));
    assert!(matches!(after_boot(&host), AfterBoot::AlreadyRan));
    assert_eq!(stopped_ids(&host), [before.id]);

    drop(host);
    let host = daemon_on(BootId::new("the-boot-after"));
    let pass = ran(after_boot(&host));
    assert_eq!(
        pass.resumed
            .iter()
            .map(|resumed| resumed.stopped)
            .collect::<Vec<_>>(),
        [before.id]
    );
    assert_eq!(handled_boot().as_deref(), Some("the-boot-after"));
}

/// A daemon that stops taking new work, as for an update or a shutdown,
/// interrupts the resume without announcing anything, and leaves it for the
/// next daemon of the boot.
#[test]
fn an_interrupted_resume_is_left_for_the_next_daemon_of_the_boot() {
    if in_child("an_interrupted_resume_is_left_for_the_next_daemon_of_the_boot") {
        return;
    }
    opt_in(true);
    let (host, accepted, _) = stopped_agent(BootId::new("a-later-boot"));
    let before = session_of(&host, accepted.agent.id);
    host.lock().unwrap().set_shutting_down(true);
    let pass = ran(after_boot(&host));
    assert!(pass.interrupted, "{pass:?}");
    assert!(
        pass.resumed.is_empty() && pass.failed.is_empty(),
        "{pass:?}"
    );
    assert_eq!(handled_boot(), None);
    host.lock().unwrap().set_shutting_down(false);
    assert_eq!(stopped_ids(&host), [before.id]);

    drop(host);
    let host = daemon_on(BootId::new("a-later-boot"));
    let pass = ran(after_boot(&host));
    assert_eq!(
        pass.resumed
            .iter()
            .map(|resumed| resumed.stopped)
            .collect::<Vec<_>>(),
        [before.id]
    );
    assert_eq!(handled_boot().as_deref(), Some("a-later-boot"));
}

/// A session whose provider cannot start is reported with why, stays
/// listed by `cagents resume`, and the resume still runs to the end.
#[test]
fn a_session_that_cannot_resume_is_reported_and_the_boot_still_counts_as_resumed() {
    if in_child("a_session_that_cannot_resume_is_reported_and_the_boot_still_counts_as_resumed") {
        return;
    }
    opt_in(true);
    let (host, accepted, _) = stopped_agent(BootId::new("a-later-boot"));
    let before = session_of(&host, accepted.agent.id);
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap());
    std::fs::remove_file(root.join("bin/claude")).unwrap();
    let pass = ran(after_boot(&host));
    assert!(pass.resumed.is_empty() && !pass.interrupted, "{pass:?}");
    assert_eq!(
        pass.failed
            .iter()
            .map(|(stopped, _)| stopped.id)
            .collect::<Vec<_>>(),
        [before.id]
    );
    assert!(!pass.failed[0].1.is_empty());
    assert_eq!(handled_boot().as_deref(), Some("a-later-boot"));
    assert_eq!(stopped_ids(&host), [before.id]);
}

#[test]
fn delayed_boot_provider_failure_keeps_the_recovery_action() {
    if in_child("delayed_boot_provider_failure_keeps_the_recovery_action") {
        return;
    }
    use crate::{
        notifications::{Application, Kind},
        terminal_ipc::ClientRequest,
    };
    use std::{sync::mpsc, thread};

    opt_in(true);
    let (host, accepted, _) = stopped_agent(BootId::new("a-later-boot"));
    let before = session_of(&host, accepted.agent.id);
    let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap());
    let program = root.join("bin/claude");
    std::fs::write(
        &program,
        r#"#!/bin/sh
set -eu
IFS= read -r initialize
attempts=0
while [ ! -f "$HOME/../fail-startup" ]; do
    attempts=$((attempts + 1))
    [ "$attempts" -lt 250 ] || exit 4
    sleep 0.1
done
exit 3
"#,
    )
    .unwrap();
    // Adoption runs after publication. Break the reporting lookup for the
    // accepted worker while leaving the actual launch and proof intact.
    let fault = rusqlite::Connection::open(root.join("registry.sqlite3")).unwrap();
    fault
        .execute_batch(
            "CREATE TABLE boot_binding_fixture (id TEXT PRIMARY KEY, record TEXT NOT NULL);
             CREATE TRIGGER corrupt_boot_binding AFTER UPDATE OF session_id ON agents
             BEGIN
                 INSERT INTO boot_binding_fixture VALUES (NEW.id, NEW.record);
                 UPDATE agents SET record = '{}' WHERE id = NEW.id;
             END;",
        )
        .unwrap();
    let notifications =
        crate::host::notifications::Broker::start(&host, Application::Cagents).unwrap();
    let notices = notifications.handle();
    notices.reload(Some(crate::notifications::Preferences {
        message_previews: true,
        ..Default::default()
    }));
    host.services().set_notifications(Some(notices.clone()));

    let (send, settled) = mpsc::channel();
    let boot_host = host.clone();
    let boot = thread::spawn(move || {
        send.send(ran(after_boot(&boot_host))).unwrap();
    });
    let (gate, session) =
        crate::test_timing::wait_for("the starting provider to be published", || {
            let state = host.lock().unwrap();
            state
                .chats
                .get(&before.id)
                .map(|record| (state.control_gate.clone(), record.current_session()))
        });
    crate::test_timing::eventually("the boot binding lookup to fail", || {
        fault
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM boot_binding_fixture)",
                [],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
    });
    let attach =
        crate::host::chat::process(&host, 7, ClientRequest::ChatAttach { session }).unwrap_err();
    assert!(
        attach.message.starts_with(crate::chat::OWNERSHIP_CHANGING),
        "{attach:?}"
    );
    // Hold the fake provider past the old synchronous settling budget. The
    // daemon should admit an exclusive checkpoint and still be awaiting it.
    let premature = settled.recv_timeout(Duration::from_millis(5_500));
    let recorded_while_pending = handled_boot();
    let control = gate.try_exclusive();
    let admitted = control.is_some();
    fault
        .execute_batch(
            "DROP TRIGGER corrupt_boot_binding;
             UPDATE agents SET record = (SELECT record FROM boot_binding_fixture WHERE id = agents.id)
             WHERE id IN (SELECT id FROM boot_binding_fixture);
             DROP TABLE boot_binding_fixture;",
        )
        .unwrap();
    drop(control);
    std::fs::write(root.join("fail-startup"), "").unwrap();
    assert!(
        matches!(premature, Err(mpsc::RecvTimeoutError::Timeout)),
        "{premature:?}"
    );
    assert_eq!(recorded_while_pending, None);
    assert!(admitted, "waiting for readiness held shared control");

    let pass = settled.recv_timeout(Duration::from_secs(10)).unwrap();
    boot.join().unwrap();
    assert!(pass.resumed.is_empty() && !pass.interrupted, "{pass:?}");
    let [(stopped, reason)] = &pass.failed[..] else {
        panic!("expected the delayed startup failure: {pass:?}");
    };
    assert_eq!(stopped.id, before.id);
    assert_eq!(reason, "Claude Code quit unexpectedly with code 3");
    assert_eq!(handled_boot().as_deref(), Some("a-later-boot"));
    let notice = crate::test_timing::wait_for("the boot recovery notice", || {
        notices.snapshot().notices.into_iter().find(|notice| {
            notice.event.evidence.kind == Kind::NotResumed
                && notice.event.source_session() == Some(before.id)
        })
    });
    let content = notice.event.content.unwrap();
    let short = crate::agent_execution::mailbox::short(before.id);
    assert!(
        content
            .preview
            .ends_with(&format!("Then run `cagents resume {short}`."))
    );
    crate::test_timing::eventually("the failed provider to be listed as stopped", || {
        stopped_ids(&host) == [before.id]
    });
    install_claude(&program);
    let recovered = resume(&host, short).unwrap();
    assert_eq!(recovered.session, before.id);
    assert!(
        !recovered.starting && !recovered.already_running,
        "{recovered:?}"
    );
    crate::host::finish_chat_shutdown(&host).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn boot_retained_resume_waits_for_live_provider_confirmation() {
    retained_boot_start(false);
}

#[cfg(target_os = "linux")]
#[test]
fn boot_retained_resume_reports_delayed_failure_and_retires_the_owner() {
    retained_boot_start(true);
}

#[cfg(target_os = "linux")]
fn retained_boot_start(fail: bool) {
    use crate::{
        notifications::{Application, Kind},
        terminal_ipc::ClientRequest,
    };
    use std::{sync::mpsc, thread};

    if super::retained_automation::isolated_retained() {
        return;
    }
    opt_in(true);
    let (host, _, path) = fixture();
    let root = path.parent().unwrap();
    let cwd = root.join("project");
    let proof = host.lock().unwrap().proof().clone();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let notifications =
        crate::host::notifications::Broker::start(&host, Application::Cagents).unwrap();
    let notices = notifications.handle();
    notices.reload(Some(crate::notifications::Preferences {
        message_previews: true,
        ..Default::default()
    }));
    host.services().set_notifications(Some(notices.clone()));

    let mut saved = chat::fresh_session(
        Provider::Claude,
        TerminalId::new(),
        cwd.clone(),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    let conversation = uuid::Uuid::new_v4().to_string();
    saved.launch.session_id = Some(conversation.clone());
    saved.proof = Some(crate::model::HostSessionProof {
        boot_id: BootId::new("earlier-boot"),
        ..proof.clone()
    });
    let project_key: String = cwd
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let history = root.join("home/.claude/projects").join(project_key);
    std::fs::create_dir_all(&history).unwrap();
    let row = serde_json::json!({
        "type": "user", "uuid": "u1", "sessionId": conversation,
        "message": { "role": "user", "content": "Saved question" }
    });
    std::fs::write(
        history.join(format!("{conversation}.jsonl")),
        format!("{row}\n"),
    )
    .unwrap();
    pane_in_a_new_channel(&host, &cwd, crate::model::CardId::new(), saved.clone());

    std::fs::write(root.join("bin/claude"), r#"#!/bin/sh
set -eu
session=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --resume) shift; session=$1 ;;
        --resume=*) session=${1#*=} ;;
    esac
    shift
done
[ -n "$session" ]
IFS= read -r initialize
result="$HOME/../finish-initialization"
attempts=0
while [ ! -f "$result" ]; do
    attempts=$((attempts + 1))
    [ "$attempts" -lt 250 ] || exit 4
    sleep 0.1
done
[ "$(cat "$result")" = ready ] || exit 3
id=${initialize#*'"request_id":"'}
id=${id%%'"'*}
printf '{"type":"system","subtype":"init","session_id":"%s"}\n' "$session"
printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$id"
while IFS= read -r frame; do :; done
"#).unwrap();

    let (send, result) = mpsc::channel();
    let boot_host = host.clone();
    let boot = thread::spawn(move || {
        send.send(ran(after_boot(&boot_host))).unwrap();
    });
    let (gate, session) =
        crate::test_timing::wait_for("the retained worker to be published", || {
            let state = host.lock().unwrap();
            state
                .chats
                .values()
                .find(|record| record.handle().actor_identity().is_some())
                .map(|record| (state.control_gate.clone(), record.current_session()))
        });
    // The launch fence defers new starts. A worker already published must
    // still settle, even if the update is later canceled.
    let update = if fail {
        Some(crate::instance::UiUpdateGuard::acquire().unwrap())
    } else {
        let attach = crate::host::chat::process(&host, 7, ClientRequest::ChatAttach { session })
            .unwrap_err();
        assert!(
            attach.message.starts_with(crate::chat::OWNERSHIP_CHANGING),
            "{attach:?}"
        );
        None
    };
    let premature = result.recv_timeout(Duration::from_millis(5_500));
    let admitted = gate.try_exclusive().is_some();
    let recorded_while_pending = handled_boot();
    let outcome = root.join("finish-initialization.partial");
    std::fs::write(&outcome, if fail { "fail" } else { "ready" }).unwrap();
    std::fs::rename(outcome, root.join("finish-initialization")).unwrap();
    assert!(
        matches!(premature, Err(mpsc::RecvTimeoutError::Timeout)),
        "{premature:?}"
    );
    assert!(admitted, "retained readiness held shared control");
    assert_eq!(recorded_while_pending, None);
    let pass = result.recv_timeout(crate::test_timing::EVENTUALLY).unwrap();
    boot.join().unwrap();
    assert_eq!(handled_boot().as_deref(), Some(proof.boot_id.as_str()));
    drop(update);
    assert!(!pass.interrupted, "{pass:?}");
    {
        let state = host.lock().unwrap();
        assert!(state.native_actor_startups.is_empty());
        assert!(state.chat_spawning.is_empty());
    }
    if fail {
        assert!(pass.resumed.is_empty(), "{pass:?}");
        let [(stopped, reason)] = &pass.failed[..] else {
            panic!("expected a retained startup failure: {pass:?}");
        };
        assert_eq!(stopped.id, saved.id);
        assert!(reason.contains("code 3"), "{reason}");
        assert_eq!(stopped_ids(&host), [saved.id]);
        let notice = crate::test_timing::wait_for("the retained boot recovery notice", || {
            notices.snapshot().notices.into_iter().find(|notice| {
                notice.event.evidence.kind == Kind::NotResumed
                    && notice.event.source_session() == Some(saved.id)
            })
        });
        let short = crate::agent_execution::mailbox::short(saved.id);
        assert!(
            notice
                .event
                .content
                .unwrap()
                .preview
                .ends_with(&format!("Then run `cagents resume {short}`."))
        );
    } else {
        assert!(pass.failed.is_empty(), "{pass:?}");
        let [resumed] = &pass.resumed[..] else {
            panic!("expected the retained conversation to resume: {pass:?}");
        };
        assert_eq!(resumed.stopped, saved.id);
        assert!(!resumed.starting);
        let handle = host.lock().unwrap().chats[&resumed.session].handle();
        assert!(handle.is_ready());
        assert_eq!(
            handle.confirmed_session_id().as_deref(),
            Some(conversation.as_str())
        );
    }
    crate::host::finish_chat_shutdown(&host).unwrap();
}

/// A window that opens while the daemon resumes restores its panes from what
/// they saved before the reboot. Whether it reopens one in place or prepares
/// a successor, the daemon starts no second writer of a conversation it
/// already runs.
#[test]
fn a_window_restoring_its_panes_during_the_resume_starts_no_second_writer() {
    if in_child("a_window_restoring_its_panes_during_the_resume_starts_no_second_writer") {
        return;
    }
    use crate::terminal_ipc::{ClientRequest, ServerResponse};
    const WINDOW: u64 = 7;
    opt_in(true);
    let (host, _, conversation) = stopped_agent(BootId::new("a-later-boot"));
    let saved = panes(&host).pop().unwrap();
    assert_eq!(ran(after_boot(&host)).resumed.len(), 1);

    let start = |session: chat::Session| {
        crate::host::chat::process(
            &host,
            WINDOW,
            ClientRequest::ChatStart {
                session,
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            },
        )
    };
    assert!(start(saved.clone()).is_err(), "the pane's own restore");
    if let Ok(ServerResponse::ChatResumePrepared { session: prepared }) = crate::host::chat::process(
        &host,
        WINDOW,
        ClientRequest::ChatPrepareResume {
            source: saved.clone(),
        },
    ) && prepared.id != saved.id
    {
        assert!(start(prepared).is_err(), "a successor the window prepared");
    }
    let state = host.lock().unwrap();
    let writers: Vec<_> = state
        .chats
        .values()
        .filter(|record| record.handle().owns_work() || !record.handle().is_completed())
        .filter(|record| record.handle().session_id().as_deref() == Some(conversation.as_str()))
        .map(|record| record.session().id)
        .collect();
    assert_eq!(writers, [saved.id], "one process runs the conversation");
}

/// A pane a window reopened before the resume reached it is left to that
/// window: the resume starts nothing more and reports no failure.
#[test]
fn a_pane_a_window_reopened_first_is_left_to_it() {
    if in_child("a_pane_a_window_reopened_first_is_left_to_it") {
        return;
    }
    use crate::terminal_ipc::ClientRequest;
    const WINDOW: u64 = 7;
    opt_in(true);
    let (host, _, conversation) = stopped_agent(BootId::new("a-later-boot"));
    let mut saved = panes(&host).pop().unwrap();
    // As the window's restore starts it, on the live daemon's proof.
    saved.proof = Some(host.lock().unwrap().proof().clone());
    crate::host::chat::process(
        &host,
        WINDOW,
        ClientRequest::ChatStart {
            session: saved.clone(),
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap();
    let pass = ran(after_boot(&host));
    // Neither resumed by the pass nor reported as its failure.
    assert!(
        pass.resumed.is_empty() && pass.failed.is_empty() && pass.left.is_empty(),
        "{pass:?}"
    );
    let state = host.lock().unwrap();
    let writers = state
        .chats
        .values()
        .filter(|record| record.handle().session_id().as_deref() == Some(conversation.as_str()))
        .collect::<Vec<_>>();
    // The one writer is the window's.
    assert_eq!(writers.len(), 1);
    assert!(
        writers[0].stream().subscribers.contains_key(&WINDOW),
        "{:?}",
        writers[0].stream().subscribers.keys().collect::<Vec<_>>()
    );
}

fn send(id: crate::model::TerminalId, text: &str) -> ClientRequest {
    ClientRequest::ChatCommand {
        chat_id: id,
        command: Command::Prompt {
            text: text.into(),
            mode: PromptMode::Send,
            attachments: Vec::new(),
        },
    }
}

/// Waits until chat `id` is ready for another prompt.
fn idle(host: &SharedHost, id: crate::model::TerminalId) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let handle = host.lock().unwrap().chats[&id].handle();
        if handle
            .snapshot(None)
            .is_some_and(|snapshot| snapshot.ready && !snapshot.busy)
        {
            return;
        }
        assert!(Instant::now() < deadline, "the chat never became idle");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// When a daemon is lost without stopping its providers, the next daemon in
/// the same boot restarts a pane's conversation in place. Its agent follows
/// the restarted process, so the window that restarted it can keep working
/// with the agent rather than being told the agent's session is gone.
#[test]
fn a_pane_restarted_after_its_daemon_was_lost_keeps_working_with_its_agent() {
    if in_child("a_pane_restarted_after_its_daemon_was_lost_keeps_working_with_its_agent") {
        return;
    }
    let (host, request, path) = fixture();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    show_in_a_channel(&host, &path, &accepted);
    let pane = panes(&host).into_iter().next().unwrap();
    // The daemon ends without recording that its provider stopped.
    let handle = host.lock().unwrap().chats[&pane.id].handle();
    handle.close().unwrap();
    std::mem::forget(host);

    let host = daemon_on(crate::daemon::read_boot_id().unwrap());
    let mut start = pane.clone();
    start.proof = Some(host.lock().unwrap().proof().clone());
    crate::host::chat::process(
        &host,
        17,
        ClientRequest::ChatStart {
            session: start,
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap();
    let running = host.lock().unwrap().chats[&pane.id].session();
    assert!(crate::agent_execution::same_chat_process(
        &session_of(&host, accepted.agent.id),
        &running
    ));
    idle(&host, pane.id);
    crate::host::chat::process(&host, 17, send(pane.id, "Carry on")).unwrap();
}

/// A window that showed a conversation goes on with it when the daemon reopens
/// it for the agent's next prompt. One that isn't connected to it is told so
/// plainly and to reconnect, and nothing is sent on its behalf.
#[test]
fn a_window_stays_connected_through_a_reopen_and_others_are_told_to_connect() {
    if in_child("a_window_stays_connected_through_a_reopen_and_others_are_told_to_connect") {
        return;
    }
    let (host, request, path) = fixture();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    show_in_a_channel(&host, &path, &accepted);
    let session = session_of(&host, accepted.agent.id);
    crate::host::chat::process(
        &host,
        17,
        ClientRequest::ChatAttach {
            session: session.clone(),
        },
    )
    .unwrap();
    idle(&host, session.id);
    let handle = host.lock().unwrap().chats[&session.id].handle();
    // The provider may still publish after its turn, such as its usage; a
    // stop refused for that changed generation is retried at the new one.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !handle
        .try_stop_if_idle(
            handle.resident_generation(),
            crate::daemon::owned_children::DetachedWork::Spare,
        )
        .unwrap()
    {
        assert!(
            Instant::now() < deadline,
            "the chat never stopped while idle"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    while !host.lock().unwrap().chats[&session.id]
        .handle()
        .is_completed()
    {
        assert!(Instant::now() < deadline, "the chat never stopped");
        std::thread::sleep(Duration::from_millis(20));
    }
    // The agent's next prompt reopens its conversation in place.
    let next = submit(
        &host,
        &Authority::default(),
        Submit {
            name: None,
            destination: Destination::Existing(accepted.agent.id),
            prompt: "Again".into(),
            idempotency_key: "again".into(),
        },
    )
    .unwrap();
    assert_eq!(settled(&host, next.run.id).state, State::Succeeded);
    idle(&host, session.id);

    let refused =
        crate::host::chat::process(&host, 18, send(session.id, "From elsewhere")).unwrap_err();
    assert_eq!(
        refused.message,
        crate::chat::failure::delivery::DETACHED_REQUEST
    );
    let outcome = crate::chat::failure::DeliveryOutcome::parse(&refused.message).unwrap();
    assert!(!outcome.unknown && outcome.notice);
    crate::host::chat::process(&host, 17, send(session.id, "From the window")).unwrap();
}

/// Opens a browser pane for `lineage` in the view showing its session, as
/// `cagents browser open` records one, and returns it.
fn open_agent_page(
    host: &SharedHost,
    session: crate::model::TerminalId,
) -> crate::model::BrowserId {
    use crate::{
        browser_agent::BrowserControl,
        host::model::{Registry, browser_owners::Opening},
        model::{BrowserId, BrowserRestoreFidelity, BrowserSession, CardId},
        workspace_model::views::{Change, Pane},
    };
    let registry = registry(host).unwrap();
    let mut registry = registry.lock().unwrap();
    let view = registry
        .model()
        .unwrap()
        .views
        .into_iter()
        .find(|view| {
            view.panes
                .iter()
                .any(|pane| matches!(&pane.kind, CardKind::Chat(chat) if chat.id == session))
        })
        .unwrap();
    let (browser, id, operation) = (BrowserId::new(), CardId::new(), uuid::Uuid::new_v4());
    let url: url::Url = "https://example.com/".parse().unwrap();
    let edit = ModelEdit::ChangeView {
        scope: view.scope.clone(),
        expected_revision: view.revision,
        operation,
        change: Change::Insert {
            pane: Pane {
                id,
                title: "example.com".into(),
                user_title: None,
                agent_title: None,
                pending_terminal_start: false,
                width_fraction: 0.5,
                kind: CardKind::Browser(BrowserSession {
                    id: browser,
                    history: vec![url.clone()],
                    current_url: url,
                    history_index: 0,
                    scroll_x: 0.0,
                    scroll_y: 0.0,
                    fidelity: BrowserRestoreFidelity::UrlOnly,
                }),
                scope: None,
            },
            before: None,
        },
    };
    let lineage = registry
        .session_lineage(session)
        .unwrap()
        .unwrap_or(crate::agent_execution::Lineage(session));
    registry
        .apply_delta_guarded(&edit, None, None, |_, db| {
            Registry::guard_browser_open(
                db,
                &Opening {
                    browser,
                    pane: id,
                    lineage,
                    name: "Agent",
                    control: BrowserControl::Agent,
                    operation,
                    opener: None,
                },
            )
        })
        .unwrap();
    browser
}

fn browser_control(
    host: &SharedHost,
    browser: crate::model::BrowserId,
) -> crate::browser_agent::BrowserControl {
    registry(host)
        .unwrap()
        .lock()
        .unwrap()
        .browser_owner(browser)
        .unwrap()
        .unwrap()
        .agent
        .control
}

/// A browser pane a stopped agent opened stays its agent's through the
/// person's resume in place: no session of its lineage ever ends.
#[test]
fn a_resumed_agent_keeps_its_browser_panes() {
    if in_child("a_resumed_agent_keeps_its_browser_panes") {
        return;
    }
    use crate::browser_agent::BrowserControl;
    let (host, accepted, _) = stopped_agent(crate::daemon::read_boot_id().unwrap());
    let before = session_of(&host, accepted.agent.id);
    let page = open_agent_page(&host, before.id);
    let resumed = resume(&host, accepted.agent.id.to_string()).unwrap();
    assert_eq!(resumed.session, before.id, "{resumed:?}");
    assert_eq!(browser_control(&host, page), BrowserControl::Agent);
}

/// A window that reopens a conversation an earlier boot ran prepares a
/// successor under a new ID, which takes the agent over when it starts.
/// The agent's browser panes stay its own throughout: the successor joins
/// the lineage before the pane or the agent moves to it.
#[test]
fn a_window_resuming_an_agent_under_a_new_id_keeps_its_browser_panes() {
    if in_child("a_window_resuming_an_agent_under_a_new_id_keeps_its_browser_panes") {
        return;
    }
    use crate::{
        browser_agent::BrowserControl,
        terminal_ipc::{ClientRequest, ServerResponse},
    };
    const WINDOW: u64 = 7;
    let (host, accepted, _) = stopped_agent(BootId::new("a-later-boot"));
    // The conversation as its pane saved it.
    let saved = panes(&host).pop().unwrap();
    assert_eq!(saved.id, session_of(&host, accepted.agent.id).id);
    let page = open_agent_page(&host, saved.id);
    let mut prepared = match crate::host::chat::process(
        &host,
        WINDOW,
        ClientRequest::ChatPrepareResume {
            source: saved.clone(),
        },
    ) {
        Ok(ServerResponse::ChatResumePrepared { session }) => session,
        other => panic!("the window prepares a resume: {other:?}"),
    };
    assert_ne!(prepared.id, saved.id, "a successor under a new ID");
    assert_eq!(browser_control(&host, page), BrowserControl::Agent);
    prepared.proof = Some(host.lock().unwrap().proof().clone());
    crate::host::chat::process(
        &host,
        WINDOW,
        ClientRequest::ChatStart {
            session: prepared.clone(),
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap();
    assert_eq!(
        session_of(&host, accepted.agent.id).id,
        prepared.id,
        "the successor took the agent over"
    );
    assert_eq!(browser_control(&host, page), BrowserControl::Agent);
}

/// A headless agent whose provider crashed with a failure stays hosted to
/// report its exit, so `cagents resume --list` and `resume --all` must still
/// offer it while leaving live running agents out, and resuming it must
/// reopen its conversation cleanly.
#[test]
fn a_crashed_headless_agent_stays_listed_and_resumes_while_live_agents_do_not() {
    if in_child("a_crashed_headless_agent_stays_listed_and_resumes_while_live_agents_do_not") {
        return;
    }
    let (host, mut request, path) = fixture();
    let project = path.parent().unwrap().join("project");

    request.name = Some("crashed".into());
    request.idempotency_key = "crashed-headless".into();
    let crashed = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, crashed.run.id).state, State::Succeeded);
    let crashed_session = session_of(&host, crashed.agent.id).id;
    let confirmed = host.lock().unwrap().chats[&crashed_session]
        .handle()
        .confirmed_session_id()
        .expect("the fixture provider confirmed its conversation");
    save_confirmed_claude_history(&path, &confirmed, "Read the owned fixture");

    request.name = Some("live".into());
    request.idempotency_key = "live-headless".into();
    let live = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, live.run.id).state, State::Succeeded);
    let live_session = session_of(&host, live.agent.id).id;

    // Neither live running agent appears in `resume --list`.
    assert!(
        stopped_in(&host, Scope::Sessions(Sessions::All))
            .sessions
            .is_empty()
    );

    // Crash the first headless agent with exit code 3; its hosted record stays
    // in `host.chats` owning the failure while its provider is no longer running.
    let crashed_handle = host.lock().unwrap().chats[&crashed_session].handle();
    let exiting = submit(
        &host,
        &Authority::default(),
        Submit {
            name: None,
            destination: Destination::Existing(crashed.agent.id),
            prompt: "EXIT_NOW".into(),
            idempotency_key: "crash-exit-3".into(),
        },
    )
    .unwrap();
    let _ = settled(&host, exiting.run.id);
    crate::test_timing::eventually("the crashed provider to exit with failure", || {
        crashed_handle.is_completed() && crashed_handle.failure().is_some()
    });
    assert!(crashed_handle.owns_work());
    // The daemon ends only once nothing holds the chat that resuming replaces.
    drop(crashed_handle);
    assert!(
        !host.lock().unwrap().chats[&crashed_session].provider_running(),
        "the crashed provider must no longer be running"
    );

    // `resume --list` (both `--all` and project scope) offers the crashed
    // headless agent with its failure and leaves the live agent out.
    for scope in [
        Scope::Sessions(Sessions::All),
        Scope::Sessions(Sessions::Project(project)),
    ] {
        let found = stopped_in(&host, scope);
        assert_eq!(found.in_app_only, 0, "{found:?}");
        assert_eq!(
            found.sessions.iter().map(|s| s.id).collect::<Vec<_>>(),
            [crashed_session],
            "{found:?}"
        );
        assert_eq!(found.sessions[0].agent, Some(crashed.agent.id));
        assert!(
            found.sessions[0]
                .title
                .as_deref()
                .is_some_and(|title| title.contains("crashed")),
            "{:?}",
            found.sessions[0]
        );
        assert!(
            found.sessions[0]
                .failure
                .as_deref()
                .is_some_and(|failure| failure.contains("code 3")),
            "{:?}",
            found.sessions[0]
        );
    }

    // Resuming the crashed agent succeeds, clears it from `resume --list`,
    // and keeps the live agent running and unlisted.
    let resumed = resume(&host, crashed_session.to_string()).unwrap();
    assert_eq!(resumed.stopped, crashed_session);
    assert_eq!(resumed.session, crashed_session);
    assert!(!resumed.already_running, "{resumed:?}");
    assert!(resumed.note.is_none(), "{resumed:?}");
    assert_eq!(resumed.agent, Some(crashed.agent.id));
    assert!(
        host.lock().unwrap().chats[&crashed_session].provider_running(),
        "the resumed provider must be running"
    );
    assert!(
        host.lock().unwrap().chats[&live_session].provider_running(),
        "the untouched live provider must still be running"
    );
    assert!(
        stopped_in(&host, Scope::Sessions(Sessions::All))
            .sessions
            .is_empty()
    );

    crate::host::finish_chat_shutdown(&host).unwrap();
}

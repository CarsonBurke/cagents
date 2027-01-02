//! Reading another session's conversation from its provider's saved history.
use super::*;
use crate::agent_execution::{
    Lineage, Placement,
    directory::{Directory, Members, Scope, Surface as DirectorySurface},
    transcript::{
        Content, MAX_PAGE_BYTES, Page, Query,
        search::{Found, Pattern, Sender, Wanted},
    },
};
use crate::model::{ChannelId, TerminalId};
use serde_json::json;
use std::io::Write;

fn query(session: &str, before: Option<&str>, limit: u16) -> Query {
    Query {
        session: session.into(),
        before: before.map(Into::into),
        limit,
        tools: false,
        full: false,
    }
}

fn read(host: &SharedHost, authority: &Authority, query: Query) -> Result<Page, String> {
    match process(host, authority.clone(), Operation::Transcript(query))? {
        Reply::Transcript(page) => Ok(page),
        reply => panic!("unexpected reply {reply:?}"),
    }
}

fn find(host: &SharedHost, wanted: &Wanted) -> Result<Found, String> {
    super::super::locate_transcript(host, &Authority::default(), &wanted.session)?
        .find(host, wanted)
}

fn members(
    host: &SharedHost,
    authority: &Authority,
    channel: Option<ChannelId>,
) -> Result<Members, String> {
    match process(host, authority.clone(), Operation::Members(channel))? {
        Reply::Members(members) => Ok(members),
        reply => panic!("unexpected reply {reply:?}"),
    }
}

fn directory(host: &SharedHost, authority: &Authority, scope: Scope) -> Result<Directory, String> {
    match process(host, authority.clone(), Operation::Directory(scope))? {
        Reply::Directory(directory) => Ok(directory),
        reply => panic!("unexpected reply {reply:?}"),
    }
}

#[test]
fn an_acp_transcript_pages_through_a_saved_pane_without_starting_its_provider() {
    use crate::{
        model::{CardId, CardKind, LaunchRecipe},
        workspace_model::views::Pane,
    };
    if isolated("host::agent_execution::tests::transcript::an_acp_transcript_pages_through_a_saved_pane_without_starting_its_provider").is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap();
    let project = root.join("project");
    let model = registry(&host).unwrap();
    let channel = ChannelId::new();
    model
        .lock()
        .unwrap()
        .apply(&ModelEdit::CreateChannel {
            id: channel,
            repository: project.clone(),
            title: "Saved chats".into(),
            title_source: Default::default(),
            checkout: None,
        })
        .unwrap();

    let mut panes = Vec::new();
    for (provider, conversation) in [
        (
            Provider::Antigravity,
            "8595ec1a-1020-4b26-9397-7856916f1120",
        ),
        (Provider::Muse, "a9f7e05e-00d9-494b-9703-2e90003e1170"),
    ] {
        let named_home = root.join("selected-home");
        let data_home = root.join("selected-data");
        let recipe = LaunchRecipe {
            program: root
                .join("no-provider-executable")
                .to_string_lossy()
                .into_owned(),
            working_directory: project.clone(),
            arguments: if provider == Provider::Antigravity {
                vec![
                    "--gemini_dir".into(),
                    named_home.to_string_lossy().into_owned(),
                ]
            } else {
                Vec::new()
            },
            environment: [(
                "XDG_DATA_HOME".into(),
                data_home.to_string_lossy().into_owned(),
            )]
            .into(),
            unset_environment: ["HOME".into()].into(),
        };
        let (path, rows) = match provider {
            Provider::Antigravity => (
                named_home.join(format!(
                    "antigravity-cli/brain/{conversation}/.system_generated/logs/transcript.jsonl"
                )),
                [
                    json!({"step_index": 2, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE", "content": "<USER_REQUEST>Inspect the fixture</USER_REQUEST>\n<ADDITIONAL_METADATA>private</ADDITIONAL_METADATA>"}),
                    json!({"step_index": 3, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "content": "The fixture is ready."}),
                ],
            ),
            Provider::Muse => {
                let event = |sequence, event| {
                    json!({
                        "schema_version":1, "sequence": sequence, "recorded_at": 1750000000000000_u64 + sequence,
                        "stream": {"kind":"session", "id": conversation},
                        "record_type":"event", "durability":"durable",
                        "payload_type":"runtime.session", "payload_schema_version":1,
                        "payload":{"kind":"run", "run_id":"fixture-run", "event":event}
                    })
                };
                (
                    data_home.join(format!(
                        "muse/sessions/2026/12/02/{conversation}/session.jsonl"
                    )),
                    [
                        event(1, json!({"kind":"started", "prompt":"Inspect the fixture"})),
                        event(
                            2,
                            json!({"kind":"assistant_message_committed", "message_id":"answer", "phase":"final_answer", "text":"The fixture is ready."}),
                        ),
                    ],
                )
            }
            _ => unreachable!(),
        };
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut log = std::fs::File::create(path).unwrap();
        for row in rows {
            writeln!(log, "{row}").unwrap();
        }
        write!(log, "{{\"still_writing\":").unwrap();
        let session = crate::chat::Session {
            id: TerminalId::new(),
            launch: crate::chat::Launch {
                provider,
                recipe,
                session_id: Some(conversation.into()),
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        panes.push(Pane {
            id: CardId::new(),
            title: provider.label().into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            kind: CardKind::Chat(session),
            scope: Some(project.clone()),
        });
    }
    model
        .lock()
        .unwrap()
        .apply(&ModelEdit::SeedView {
            scope: Placement::Channel(channel),
            closed: vec![],
            panes: panes.clone(),
        })
        .unwrap();

    for pane in panes {
        let CardKind::Chat(chat) = pane.kind else {
            unreachable!()
        };
        let session = chat.id.to_string();
        let authority = Authority::default();
        let last = read(&host, &authority, query(&session, None, 1)).unwrap();
        assert_eq!(last.session.session.provider, Some(chat.launch.provider));
        assert!(last.session.exited);
        assert!(last.session.active_at.is_some());
        assert!(
            matches!(&last.entries[..], [entry] if matches!(&entry.content, Content::Assistant { text, .. } if text.text == "The fixture is ready."))
        );

        // Both messages name the fixture, and one of them is the person's.
        let mut wanted = Wanted {
            session: session.clone(),
            find: Some(Pattern {
                text: "FIXTURE( is|$)".into(),
                regex: true,
            }),
            limit: 20,
            bytes: MAX_PAGE_BYTES,
            ..Wanted::default()
        };
        let found = find(&host, &wanted).unwrap();
        assert_eq!(found.page.session, last.session);
        assert_eq!(found.page.entries.len(), 2);
        assert_eq!(found.page.entries[1].id, last.entries[0].id);
        assert!(found.marks.iter().all(|mark| mark.matched));
        assert_eq!((found.page.earlier, found.later), (None, None));
        wanted.from = Some(Sender::Person);
        assert_eq!(find(&host, &wanted).unwrap().page.entries.len(), 1);
        wanted.find.as_mut().unwrap().regex = false;
        assert!(find(&host, &wanted).unwrap().page.entries.is_empty());
        wanted.find = Some(Pattern {
            text: "(".into(),
            regex: true,
        });
        let refused = find(&host, &wanted).unwrap_err();
        assert!(refused.starts_with("Cannot search for"), "{refused}");

        // An ID given out for a session that nothing lists any more reads it too.
        let earlier = TerminalId::new();
        drop(
            model
                .lock()
                .unwrap()
                .succeed(earlier, chat.id, None, |_| false)
                .unwrap(),
        );
        let same = read(&host, &authority, query(&earlier.to_string(), None, 1)).unwrap();
        assert_eq!(same.entries, last.entries);

        let conversation = chat.launch.session_id.unwrap();
        let cursor = crate::agent_execution::transcript::cursor(last.earlier.as_deref().unwrap());
        let prior = read(&host, &authority, query(&conversation, Some(&cursor), 1)).unwrap();
        assert!(
            matches!(&prior.entries[..], [entry] if matches!(&entry.content, Content::User(text) if text.text == "Inspect the fixture"))
        );
        assert!(prior.earlier.is_none());
    }
    assert!(host.lock().unwrap().chats.is_empty());
}

/// Writes the conversation Claude would have saved for the fixture project:
/// a prompt, a run of tool calls, an answer, a compaction and a second prompt.
fn save_claude_transcript(host: &SharedHost, session: TerminalId, root: &Path) {
    // The conversation cagents chose for the provider, which it confirmed.
    let conversation = host.lock().unwrap().chats[&session]
        .handle()
        .confirmed_session_id()
        .expect("the fixture provider confirmed its conversation");
    let project = root.join("project");
    let sanitized: String = project
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let directory = root.join("home/.claude/projects").join(sanitized);
    std::fs::create_dir_all(&directory).unwrap();
    let rows = [
        json!({"type":"user","uuid":"u1","sessionId":conversation,
            "message":{"role":"user","content":"Find why the login test is flaky"}}),
        json!({"type":"assistant","uuid":"t1","parentUuid":"u1","sessionId":conversation,
            "message":{"id":"m1","role":"assistant","content":[
                {"type":"tool_use","id":"bash-1","name":"Bash","input":{"command":"cargo test login"}},
                {"type":"tool_use","id":"edit-1","name":"Edit","input":{"file_path":"/repo/src/auth.rs","old_string":"a","new_string":"b"}}]}}),
        json!({"type":"user","uuid":"r1","parentUuid":"t1","sessionId":conversation,
            "message":{"role":"user","content":[
                {"type":"tool_result","tool_use_id":"bash-1","content":"test failed","is_error":true},
                {"type":"tool_result","tool_use_id":"edit-1","content":"ok"}]}}),
        json!({"type":"assistant","uuid":"a1","parentUuid":"r1","sessionId":conversation,
            "message":{"id":"m2","role":"assistant","content":[{"type":"text","text":"The cookie expires during the retry."}]}}),
        json!({"type":"user","uuid":"c1","parentUuid":"a1","sessionId":conversation,"isCompactSummary":true,
            "message":{"role":"user","content":"Summary: the login test was fixed by extending the cookie."}}),
        json!({"type":"user","uuid":"u2","parentUuid":"c1","sessionId":conversation,
            "message":{"role":"user","content":"Now open a PR"}}),
    ];
    let mut file = std::fs::File::create(directory.join(format!("{conversation}.jsonl"))).unwrap();
    for row in rows {
        writeln!(file, "{row}").unwrap();
    }
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn transcript_reads_the_saved_provider_of_a_stopped_managed_console() {
    if super::retained_automation::isolated_retained_with_console() {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    let proof = host.lock().unwrap().proof().clone();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let notifications = crate::host::notifications::Broker::start(
        &host,
        crate::notifications::Application::Cagents,
    )
    .unwrap();
    host.services()
        .set_notifications(Some(notifications.handle()));
    host.lock().unwrap().enable_holder_recovery();
    let cli = root.join("console/cagents");
    std::fs::write(&cli, "#!/bin/sh\nexec cat >/dev/null\n").unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!();
    };
    spec.surface = Surface::Terminal;
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    let completed = settled(&host, accepted.run.id);
    assert_eq!(completed.state, State::Succeeded, "{:?}", completed.result);
    let id = accepted.agent.id;
    let saved = registry(&host).unwrap().lock().unwrap().agent(id).unwrap();
    let console = saved.console.as_ref().unwrap().id;
    save_claude_transcript(&host, console, root);
    let actor = host.lock().unwrap().chats[&console].handle();
    let confirmed = actor.confirmed_session_id().unwrap();
    assert!(actor.actor_identity().is_some());
    crate::host::finish_chat_shutdown(&host).unwrap();
    assert!(!actor.owns_work());
    drop(host);

    let mut state = HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new("after-transcript-reboot"),
        boot_id: crate::model::BootId::new("after-transcript-reboot"),
        host_incarnation: HostIncarnation::new("after-transcript-reboot"),
    });
    state.install_model(Registry::at(&path).unwrap());
    let host = Arc::new(crate::host::state::HostLock::new(state));
    let registry = registry(&host).unwrap();
    let (original, lineage, sequence) = {
        let store = registry.lock().unwrap();
        (
            store.agent(id).unwrap(),
            store
                .session_lineage(console)
                .unwrap()
                .unwrap_or(Lineage(console)),
            store.execution_sequence().unwrap(),
        )
    };
    assert!(!original.closed);
    assert_eq!(original.console.as_ref().unwrap().id, console);
    assert!(
        matches!(&original.session, Some(HostedSession::Chat(session))
            if session.launch.session_id.as_deref() == Some(confirmed.as_str()))
    );
    let handle = id.to_string();
    let page = read(&host, &Authority::default(), query(&handle, None, 10)).unwrap();
    assert!(page.session.exited);
    assert_eq!(page.session.session.surface, DirectorySurface::Terminal);
    assert_eq!(page.session.session.id, console);
    assert_eq!(page.session.session.lineage, lineage);
    assert_eq!(page.session.session.delegation.unwrap().agent, id);
    assert!(
        matches!(&page.entries[0].content, Content::User(text) if text.text == "Find why the login test is flaky")
    );
    assert!(
        matches!(&page.entries.last().unwrap().content, Content::User(text) if text.text == "Now open a PR")
    );
    let abbreviated = read(&host, &Authority::default(), query(&handle[..8], None, 10)).unwrap();
    assert_eq!(abbreviated.entries, page.entries);
    let session_handle = page.session.session.id.to_string();
    assert_ne!(session_handle, handle);
    for alias in [
        session_handle.as_str(),
        &session_handle[..8],
        confirmed.as_str(),
        &confirmed[..8],
    ] {
        let by_session = read(&host, &Authority::default(), query(alias, None, 10)).unwrap();
        assert_eq!(by_session.session.session.id, console);
        assert_eq!(by_session.entries, page.entries);
    }
    let recent = read(&host, &Authority::default(), query(&handle[..8], None, 1)).unwrap();
    let earlier = read(
        &host,
        &Authority::default(),
        query(&handle[..8], Some(recent.earlier.as_deref().unwrap()), 10),
    )
    .unwrap();
    let mut paged = earlier.entries;
    paged.extend(recent.entries);
    assert_eq!(paged, page.entries);

    let unregistered = Authority::session(uuid::Uuid::new_v4().to_string());
    for alias in [&handle, &session_handle, &confirmed] {
        let denied = read(&host, &unregistered, query(alias, None, 10)).unwrap_err();
        assert!(denied.contains("No session"), "{denied}");
    }

    let store = registry.lock().unwrap();
    assert_eq!(store.agent(id).unwrap(), original);
    assert_eq!(store.execution_sequence().unwrap(), sequence);
    assert_eq!(store.lineage_succession(lineage).unwrap(), vec![console]);
    drop(store);
    let state = host.lock().unwrap();
    assert!(state.chats.is_empty() && state.terminals.is_empty());
    assert_eq!(
        std::fs::read_to_string(root.join("spawns")).unwrap(),
        "spawn\n"
    );
}

#[test]
fn transcript_reads_a_sessions_saved_conversation_compactly_and_pages_back() {
    if isolated("host::agent_execution::tests::transcript::transcript_reads_a_sessions_saved_conversation_compactly_and_pages_back").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let session = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap()
        .session
        .unwrap()
        .id();
    let handle = session.to_string();
    // The provider's file is absent until it saves one.
    let missing = read(&host, &Authority::default(), query(&handle, None, 10)).unwrap_err();
    assert!(missing.contains("Claude history"), "{missing}");
    save_claude_transcript(&host, session, root);

    let page = read(&host, &Authority::default(), query(&handle[..8], None, 10)).unwrap();
    assert_eq!(page.session.session.id, session);
    assert!(!page.session.exited);
    assert_eq!(page.earlier, None, "the whole conversation fits");
    let kinds: Vec<_> = page
        .entries
        .iter()
        .map(|entry| match &entry.content {
            Content::User(text) => format!("user {}", text.text),
            Content::Assistant { text, .. } => format!("assistant {}", text.text),
            Content::Tools(run) => format!(
                "tools {} failed {} edited {:?}",
                run.calls
                    .iter()
                    .map(|call| format!("{}x{}", call.name, call.count))
                    .collect::<Vec<_>>()
                    .join(","),
                run.failed,
                run.edited
            ),
            Content::Delivery { summary, body, .. } => format!("notice {summary}: {}", body.text),
            Content::Tool(tool) => format!("tool {}", tool.name),
        })
        .collect();
    assert_eq!(kinds.len(), 5, "{kinds:#?}");
    assert_eq!(kinds[0], "user Find why the login test is flaky");
    assert!(kinds[1].starts_with("tools "), "{kinds:#?}");
    assert!(kinds[1].contains("failed 1"), "{kinds:#?}");
    assert!(kinds[1].contains("auth.rs"), "{kinds:#?}");
    assert_eq!(kinds[2], "assistant The cookie expires during the retry.");
    assert!(
        kinds[3].starts_with("notice ") && kinds[3].contains("extending the cookie"),
        "the compaction summary is kept: {kinds:#?}"
    );
    assert_eq!(kinds[4], "user Now open a PR");

    // A page of one message names the cursor for the page before it, which
    // ends exactly where this one began.
    let last = read(&host, &Authority::default(), query(&handle, None, 1)).unwrap();
    assert_eq!(last.entries.len(), 2, "{:#?}", last.entries);
    assert!(
        matches!(&last.entries[1].content, Content::User(text) if text.text == "Now open a PR")
    );
    let cursor = last.earlier.clone().expect("earlier messages remain");
    let before = read(
        &host,
        &Authority::default(),
        query(&handle, Some(&cursor), 1),
    )
    .unwrap();
    assert!(
        matches!(&before.entries.last().unwrap().content, Content::Assistant { text, .. } if text.text.starts_with("The cookie")),
        "{:#?}",
        before.entries
    );
    assert!(before.earlier.is_some());
    let unknown = read(
        &host,
        &Authority::default(),
        query(&handle, Some("no-such-entry"), 1),
    )
    .unwrap_err();
    assert!(
        unknown.contains("no-such-entry") || unknown.contains("cursor"),
        "{unknown}"
    );

    // Addressing follows `cagents send`, and refuses what it cannot name.
    for (handle, expected) in [
        ("abc", "at least 4"),
        ("ffffffff", "No session"),
        ("parent", "no parent"),
    ] {
        let error = read(&host, &Authority::default(), query(handle, None, 1)).unwrap_err();
        assert!(error.contains(expected), "{handle}: {error}");
    }
    let refused = read(&host, &Authority::default(), query(&handle, None, 0)).unwrap_err();
    assert!(refused.contains("between 1 and"), "{refused}");

    // An agent reads as the user would: its own authority grants no more.
    let authority = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .retained_agent_authority(session)
        .unwrap();
    let mine = read(&host, &authority, query(&handle, None, 10)).unwrap();
    assert_eq!(mine.entries, page.entries);
}

/// Reading is all a peer gets: a status it is refused names the transcript,
/// and nothing it reads there lets it prompt, answer, stop or close the agent.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn an_agent_reads_a_peer_it_cannot_control() {
    if isolated("host::agent_execution::tests::transcript::an_agent_reads_a_peer_it_cannot_control")
        .is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let [caller, peer] = ["caller", "peer"].map(|key| {
        let mut request = request.clone();
        request.idempotency_key = key.into();
        let accepted = submit(&host, &Authority::default(), request).unwrap();
        assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
        accepted
    });
    let id = peer.agent.id;
    let session = registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .agent(id)
        .unwrap()
        .session
        .unwrap()
        .id();
    save_claude_transcript(&host, session, root);
    let authority = agent_authority(&host, caller.agent.id);

    for operation in [Operation::Status(id), Operation::Run(peer.run.id)] {
        let refused = process(&host, authority.clone(), operation).unwrap_err();
        assert!(refused.contains("does not own"), "{refused}");
        assert!(
            refused.contains(&format!("cagents transcript {id}")),
            "{refused}"
        );
    }
    let page = read(&host, &authority, query(&id.to_string(), None, 1)).unwrap();
    assert_eq!(page.session.session.id, session);
    // The compaction notice before the last message comes along.
    assert!(
        matches!(&page.entries.last().unwrap().content, Content::User(text) if text.text == "Now open a PR")
    );

    let mut follow_up = request;
    follow_up.destination = Destination::Existing(id);
    follow_up.idempotency_key = "follow-up".into();
    let prompted = submit(&host, &authority, follow_up)
        .unwrap_err()
        .to_string();
    let controlled = [
        Control::Interrupt {
            including_subagents: false,
        },
        Control::Answer {
            request_id: "approval".into(),
            action: "allow".into(),
            answers: Vec::new(),
        },
    ]
    .map(|command| {
        let operation = Operation::Control { agent: id, command };
        process(&host, authority.clone(), operation).unwrap_err()
    });
    let closed = close(&host, &authority, id).unwrap_err();
    for refused in controlled.into_iter().chain([prompted, closed]) {
        assert!(refused.contains("does not own"), "{refused}");
    }
    let registry = registry(&host).unwrap();
    let registry = registry.lock().unwrap();
    assert!(!registry.agent(id).unwrap().closed);
    assert_eq!(registry.latest_agent_run(id).unwrap().id, peer.run.id);
}

#[test]
fn channel_directory_lists_members_with_activity_including_an_exited_chat() {
    use crate::{
        model::{CardId, CardKind},
        workspace_model::views::Pane,
    };
    if isolated("host::agent_execution::tests::transcript::channel_directory_lists_members_with_activity_including_an_exited_chat").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let project = root.join("project");
    let accepted = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let channel = ChannelId::new();
    let other = ChannelId::new();
    let (session, authority) = {
        let owned = registry(&host).unwrap();
        let mut model = owned.lock().unwrap();
        let session = model.agent(accepted.agent.id).unwrap().session.unwrap();
        let crate::agent_execution::HostedSession::Chat(chat) = session.clone() else {
            panic!("chat caller")
        };
        model
            .apply(&ModelEdit::CreateChannel {
                id: channel,
                repository: project.clone(),
                title: "Login".into(),
                title_source: Default::default(),
                checkout: None,
            })
            .unwrap();
        model
            .apply(&ModelEdit::CreateChannel {
                id: other,
                repository: project.clone(),
                title: "Other".into(),
                title_source: Default::default(),
                checkout: None,
            })
            .unwrap();
        model
            .apply(&ModelEdit::SeedView {
                scope: Placement::Channel(channel),
                closed: vec![],
                panes: vec![Pane {
                    id: CardId::from_uuid(accepted.agent.id.as_uuid()),
                    title: "Caller".into(),
                    user_title: None,
                    agent_title: None,
                    pending_terminal_start: false,
                    width_fraction: 1.0,
                    kind: CardKind::Chat(chat),
                    scope: Some(project.clone()),
                }],
            })
            .unwrap();
        (
            session.id(),
            model.retained_agent_authority(session.id()).unwrap(),
        )
    };

    save_claude_transcript(&host, session, root);

    // A caller outside every channel must name one.
    let unplaced = members(&host, &Authority::default(), None).unwrap_err();
    assert!(unplaced.contains("--channel"), "{unplaced}");
    let unknown = members(&host, &Authority::default(), Some(ChannelId::new())).unwrap_err();
    assert!(unknown.contains("No channel"), "{unknown}");

    let mine = members(&host, &authority, None).unwrap();
    assert_eq!(mine.channel, channel);
    let me = mine.caller.as_ref().unwrap();
    assert_eq!(me.session.id, session);
    assert!(me.active_at.is_some(), "the saved conversation's time");
    // Another channel lists only its own members, never the caller.
    let elsewhere = members(&host, &authority, Some(other)).unwrap();
    assert_eq!(elsewhere.channel, other);
    assert_eq!(elsewhere.caller, None);
    assert!(elsewhere.sessions.is_empty(), "{elsewhere:?}");
    let named = members(&host, &Authority::default(), Some(channel)).unwrap();
    assert_eq!(
        named
            .sessions
            .iter()
            .map(|member| member.session.id)
            .collect::<Vec<_>>(),
        vec![session]
    );
    // The name a person gave its channel is its first chat's own, as its tab
    // shows it, whoever asks and however widely.
    assert_eq!(named.sessions[0].session.title.as_deref(), Some("Login"));
    let wider = directory(&host, &authority, Scope::All).unwrap();
    assert_eq!(
        wider.caller.as_ref().unwrap().title.as_deref(),
        Some("Login")
    );
    assert_eq!(
        directory(&host, &Authority::default(), Scope::All)
            .unwrap()
            .sessions
            .iter()
            .find(|entry| entry.id == session)
            .and_then(|entry| entry.title.as_deref()),
        Some("Login")
    );

    // A provider that exits, as at a usage limit, stays listed and readable
    // until its card is closed.
    let handle = host.lock().unwrap().chats[&session].handle();
    let mut exit = request;
    exit.destination = Destination::Existing(accepted.agent.id);
    exit.idempotency_key = "exit".into();
    exit.prompt = "EXIT_NOW".into();
    let exiting = submit(&host, &Authority::default(), exit).unwrap();
    settled(&host, exiting.run.id);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !handle.is_completed() {
        assert!(Instant::now() < deadline, "the provider never exited");
        std::thread::sleep(Duration::from_millis(10));
    }
    let after = members(&host, &Authority::default(), Some(channel)).unwrap();
    let exited = after
        .sessions
        .iter()
        .find(|member| member.session.id == session)
        .expect("an exited chat stays in its channel's listing");
    assert!(exited.exited, "{exited:?}");
    let page = read(
        &host,
        &Authority::default(),
        query(&session.to_string(), None, 2),
    )
    .unwrap();
    assert!(page.session.exited);
    assert!(
        matches!(&page.entries.last().unwrap().content, Content::User(text) if text.text == "Now open a PR")
    );
    // The ordinary project listing still shows only live sessions.
    let live = directory(&host, &Authority::default(), Scope::All).unwrap();
    assert!(live.sessions.iter().all(|entry| entry.id != session));
}

/// After a restart, a channel's panes are saved but no window has reopened
/// their chats, so the daemon hosts none of them. They are still the
/// channel's members, and each conversation reads from the provider's own
/// history, named by the session or by the provider's conversation ID.
#[test]
fn a_saved_pane_that_is_not_hosted_is_listed_and_its_conversation_read() {
    use crate::{
        agent::standing::Standing,
        agent_execution::topology::member_needs_attention,
        host::model::{KeptSettings, LimitWait, WaitsFor},
        model::{CardId, CardKind},
        workspace_model::views::{Change, Pane},
    };
    if isolated("host::agent_execution::tests::transcript::a_saved_pane_that_is_not_hosted_is_listed_and_its_conversation_read").is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let project = root.join("project");
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let channel = ChannelId::new();
    let pane = CardId::new();
    let session = {
        let owned = registry(&host).unwrap();
        let mut model = owned.lock().unwrap();
        let crate::agent_execution::HostedSession::Chat(mut chat) =
            model.agent(accepted.agent.id).unwrap().session.unwrap()
        else {
            panic!("chat agent")
        };
        model
            .apply(&ModelEdit::CreateChannel {
                id: channel,
                repository: project.clone(),
                title: "Login".into(),
                // Nobody named the channel, so it names no chat in it.
                title_source: crate::model::ChannelTitleSource::Prompt,
                checkout: None,
            })
            .unwrap();
        // The pane saved the conversation its provider confirmed.
        chat.launch.session_id = host.lock().unwrap().chats[&chat.id]
            .handle()
            .confirmed_session_id();
        model
            .apply(&ModelEdit::SeedView {
                scope: Placement::Channel(channel),
                closed: vec![],
                panes: vec![Pane {
                    id: pane,
                    title: "Find the flaky login test".into(),
                    user_title: None,
                    agent_title: None,
                    pending_terminal_start: false,
                    width_fraction: 1.0,
                    kind: CardKind::Chat(chat.clone()),
                    scope: Some(project.clone()),
                }],
            })
            .unwrap();
        chat
    };
    save_claude_transcript(&host, session.id, root);
    // The daemon restarted: nothing reopened the saved pane's chat.
    let hosted = host.lock().unwrap().chats.remove(&session.id).unwrap();
    let _ = hosted.handle().close();

    let listed = members(&host, &Authority::default(), Some(channel)).unwrap();
    let member = listed
        .sessions
        .iter()
        .find(|member| member.session.id == session.id)
        .expect("a saved pane stays its channel's member");
    assert!(member.exited, "its provider is not running: {member:?}");
    // An agent's chat goes by its conversation's title, which its pane saved,
    // over the words of its task.
    assert_eq!(
        member.session.title.as_deref(),
        Some("Find the flaky login test")
    );
    assert_eq!(member.session.channel, Some(channel));
    assert!(member.active_at.is_some(), "the saved conversation's time");
    assert_eq!(member.state_label(), Some("exited"));

    // One that waits for usage says so, with no provider to ask. Until the
    // accounts were looked at it may be about to go on.
    let until = now() + 3_600_000;
    for (waits_for, says, resets_at) in [
        (None, "exited", None),
        (
            Some(WaitsFor {
                own: true,
                account: None,
                until_ms: Some(until),
                seen_ms: now(),
                closed: Vec::new(),
            }),
            "limited",
            i64::try_from(until.div_ceil(1000)).ok(),
        ),
    ] {
        {
            let owned = registry(&host).unwrap();
            let mut model = owned.lock().unwrap();
            let lineage = model.session_lineage(session.id).unwrap();
            let mut wait = LimitWait::new(
                lineage.unwrap_or(Lineage(session.id)),
                session.clone(),
                None,
                now(),
                None,
                KeptSettings::default(),
                None,
            );
            wait.waits_for = waits_for;
            model.follow_limit_stop(wait).unwrap();
        }
        let standing = standings(&host)
            .into_iter()
            .find_map(|(chat, standing)| (chat == session.id).then_some(standing));
        assert_eq!(standing, (says == "limited").then_some(Standing::Limited));
        let listed = members(&host, &Authority::default(), Some(channel)).unwrap();
        let mut member = listed
            .sessions
            .into_iter()
            .find(|member| member.session.id == session.id)
            .unwrap();
        member.standing = standing;
        assert!(member.exited);
        assert!(!member_needs_attention(&member), "it asks nothing");
        assert_eq!(member.state_label(), Some(says));
        assert_eq!(member.limit.and_then(|limit| limit.resets_at), resets_at);
    }

    let conversation = session.launch.session_id.clone().unwrap();
    for handle in [session.id.to_string(), conversation[..8].to_owned()] {
        let page = read(&host, &Authority::default(), query(&handle, None, 10)).unwrap();
        assert_eq!(page.session.session.id, session.id, "{handle}");
        assert!(page.session.exited);
        assert!(
            matches!(&page.entries.last().unwrap().content, Content::User(text) if text.text == "Now open a PR"),
            "{handle}: {:#?}",
            page.entries
        );
    }
    // The ordinary project listing still shows only running sessions.
    let live = directory(&host, &Authority::default(), Scope::All).unwrap();
    assert!(live.sessions.iter().all(|entry| entry.id != session.id));

    // What an older window called the pane before it knew its agent's name is
    // no title, so the words of its task name it.
    {
        let owned = registry(&host).unwrap();
        let mut model = owned.lock().unwrap();
        let scope = Placement::Channel(channel);
        let before = model.saved_pane(pane).unwrap().unwrap();
        let expected_revision = model.view_revision(&scope).unwrap();
        model
            .apply(&ModelEdit::ChangeView {
                scope,
                expected_revision,
                operation: uuid::Uuid::new_v4(),
                change: Change::Update {
                    pane: Pane {
                        title: "Agent".into(),
                        ..before.clone()
                    },
                    before,
                },
            })
            .unwrap();
        assert_eq!(model.saved_pane(pane).unwrap().unwrap().title, "Agent");
    }
    let listed = members(&host, &Authority::default(), Some(channel)).unwrap();
    assert_eq!(
        listed
            .sessions
            .iter()
            .find(|member| member.session.id == session.id)
            .and_then(|member| member.session.title.as_deref()),
        Some("Read the owned fixture")
    );

    // Closed, it is in no listing, though something still records that it
    // waits for usage.
    {
        let owned = registry(&host).unwrap();
        let mut model = owned.lock().unwrap();
        let scope = Placement::Channel(channel);
        let expected_revision = model.view_revision(&scope).unwrap();
        model
            .apply(&ModelEdit::ChangeView {
                scope,
                expected_revision,
                operation: uuid::Uuid::new_v4(),
                change: Change::Remove { id: pane },
            })
            .unwrap();
        assert!(model.limit_wait_of(session.id).unwrap().is_some());
    }
    assert!(standings(&host).iter().any(|(chat, _)| *chat == session.id));
    let listed = members(&host, &Authority::default(), Some(channel)).unwrap();
    assert!(
        listed
            .sessions
            .iter()
            .all(|member| member.session.id != session.id)
    );
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn undisplayed_retained_agent_saves_confirmed_identity_before_restart() {
    retained_identity_case(false, Confirmation::WhileServing, ProviderHome::Original);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn confirmed_identity_retries_after_census_publication_failure() {
    retained_identity_case(true, Confirmation::WhileServing, ProviderHome::Original);
}

/// #2849: a drain that published no identity (none was confirmed yet) must
/// not settle a run whose outcome it reads after the provider confirmed one.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn identity_confirmed_after_drain_publication_still_gates_the_run_outcome() {
    retained_identity_case(
        true,
        Confirmation::DuringOutcomeDrain,
        ProviderHome::Original,
    );
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn shutdown_saves_identity_confirmed_after_background_broker_stops() {
    retained_identity_case(
        false,
        Confirmation::AfterBrokerStops,
        ProviderHome::Original,
    );
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn shutdown_saves_confirmed_identity_after_provider_home_is_removed() {
    retained_identity_case(false, Confirmation::AfterBrokerStops, ProviderHome::Removed);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn shutdown_saves_confirmed_identity_after_provider_home_is_replaced() {
    retained_identity_case(
        false,
        Confirmation::AfterBrokerStops,
        ProviderHome::Replaced,
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProviderHome {
    Original,
    Removed,
    Replaced,
}

/// When the provider confirms its conversation relative to the daemon's
/// outcome broker.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Confirmation {
    /// While the broker serves the actor normally.
    WhileServing,
    /// While a broker drain is held after its identity publication found no
    /// confirmed conversation, and before it reads the actor's outcomes.
    DuringOutcomeDrain,
    /// After graceful shutdown stopped the broker.
    AfterBrokerStops,
}

fn retained_identity_case(fail_census: bool, confirmation: Confirmation, home: ProviderHome) {
    if super::retained_automation::isolated_retained() {
        return;
    }
    fn wait(mut condition: impl FnMut() -> bool, reason: &str) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !condition() {
            assert!(Instant::now() < deadline, "{reason}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let (host, mut request, path) = fixture();
    request.prompt = "HOLD_CLEANUP_BUSY".into();
    let root = path.parent().unwrap();
    let proof = host.lock().unwrap().proof().clone();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let notifications = crate::host::notifications::Broker::start(
        &host,
        crate::notifications::Application::Cagents,
    )
    .unwrap();
    host.services()
        .set_notifications(Some(notifications.handle()));
    let db = rusqlite::Connection::open(&path).unwrap();
    let accepted = submit(&host, &Authority::default(), request).unwrap();
    let store = registry(&host).unwrap();
    wait(
        || {
            store
                .lock()
                .unwrap()
                .agent(accepted.agent.id)
                .unwrap()
                .session
                .is_some()
        },
        "agent never bound its provider",
    );
    let session = store
        .lock()
        .unwrap()
        .agent(accepted.agent.id)
        .unwrap()
        .session
        .unwrap();
    let id = session.id();
    let handle = host.lock().unwrap().chats[&id].handle();
    let identity = handle
        .actor_identity()
        .expect("real retained Claude helper");
    assert!(
        host.lock().unwrap().chats[&id]
            .stream()
            .subscribers
            .iter()
            .all(|(client, visible)| *client == EXECUTION_CLIENT && !visible),
        "no window displayed this chat"
    );
    wait(
        || root.join("cleanup-busy").exists(),
        "provider never reached its confirmation fence",
    );
    assert!(handle.confirmed_session_id().is_none());
    let HostedSession::Chat(unconfirmed) = &session else {
        panic!("managed native conversation");
    };
    assert!(unconfirmed.launch.session_id.is_none());
    let pane_id = crate::model::CardId::from_uuid(accepted.agent.id.as_uuid());
    // Model an existing saved pane without displaying or attaching its chat.
    // The fixture only publishes the initial, still-unconfirmed descriptor.
    store
        .lock()
        .unwrap()
        .apply(&ModelEdit::SeedView {
            scope: accepted.agent.placement.clone(),
            closed: vec![],
            panes: vec![crate::workspace_model::views::Pane {
                id: pane_id,
                title: "Unshown managed conversation".into(),
                user_title: None,
                agent_title: None,
                pending_terminal_start: false,
                width_fraction: 1.0,
                kind: crate::model::CardKind::Chat(unconfirmed.clone()),
                scope: None,
            }],
        })
        .unwrap();
    let saved_pane = || {
        let (descriptor, provider_session): (String, Option<String>) = db
            .query_row(
                "SELECT descriptor, provider_session FROM panes WHERE id=?1",
                [pane_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let crate::model::CardKind::Chat(pane) = serde_json::from_str(&descriptor).unwrap() else {
            panic!("saved chat pane");
        };
        (pane, provider_session)
    };
    let (before, provider_session) = saved_pane();
    assert!(before.launch.session_id.is_none());
    assert!(provider_session.is_none());
    if fail_census {
        // Install the fault after ordinary model edits validate the published
        // schema, and before the provider can publish its confirmed identity.
        db.execute_batch("CREATE TRIGGER reject_confirmed_census BEFORE UPDATE ON native_actor_ownerships WHEN json_extract(NEW.ownership, '$.source.launch.session_id') IS NOT NULL BEGIN SELECT RAISE(ABORT, 'fixture census publication failure'); END;").unwrap();
    }
    let shutdown_before_confirmation = confirmation == Confirmation::AfterBrokerStops;
    let fence = (confirmation == Confirmation::DuringOutcomeDrain).then(|| {
        let fence = crate::host::chat::retained_actor::drain_fence::arm(id);
        crate::host::chat::retained_actor::wake(&host, id);
        fence.wait_reached(Duration::from_secs(15));
        // The provider is still held before its result, so the drain's
        // identity publication found nothing to publish.
        assert!(handle.confirmed_session_id().is_none());
        fence
    });
    if shutdown_before_confirmation {
        let (terminals, _) = host.lock().unwrap().graceful_shutdown();
        assert!(terminals.is_empty());
        wait(
            || !crate::host::chat::retained_actor::broker_running(&host),
            "background broker did not stop before confirmation",
        );
        assert!(host.lock().unwrap().shutting_down());
        if home != ProviderHome::Original {
            std::fs::rename(root.join("home/.claude"), root.join("home/original-claude")).unwrap();
            if home == ProviderHome::Replaced {
                std::fs::create_dir(root.join("home/.claude")).unwrap();
            }
        }
    }
    std::fs::write(root.join("cleanup-release"), "").unwrap();
    wait(
        || handle.confirmed_session_id().is_some(),
        "provider never confirmed its conversation",
    );
    let confirmed = handle.confirmed_session_id().unwrap();
    if let Some(fence) = fence {
        // Release the held drain only once the helper has published the run's
        // terminal outcome, so its outcome read includes it.
        wait(
            || {
                handle
                    .uncommitted_outcomes_until(Instant::now() + Duration::from_secs(5))
                    .unwrap()
                    .iter()
                    .any(|entry| {
                        matches!(&entry.update,
                        crate::chat::runtime::Update::Execution {
                            run,
                            update: crate::agent_execution::Update::Finished { .. },
                        } if *run == accepted.run.id)
                    })
            },
            "provider never published its terminal outcome",
        );
        fence.release();
    }
    if home == ProviderHome::Original {
        save_claude_transcript(&host, id, root);
    }
    if shutdown_before_confirmation {
        let agent = store.lock().unwrap().agent(accepted.agent.id).unwrap();
        assert!(
            matches!(agent.session, Some(HostedSession::Chat(source)) if source.launch.session_id.is_none()),
            "the stopped broker must leave confirmation for synchronous shutdown"
        );
        crate::host::finish_chat_shutdown(&host).unwrap();
    }
    // No window publishes the later confirmed descriptor.
    wait(
        || {
            let agent = store.lock().unwrap().agent(accepted.agent.id).unwrap();
            matches!(agent.session, Some(HostedSession::Chat(saved)) if saved.launch.session_id.as_deref() == Some(confirmed.as_str()))
        },
        "daemon never persisted the confirmed conversation ID",
    );
    assert_eq!(handle.actor_identity(), Some(identity.clone()));
    if fail_census {
        let ownership = store
            .lock()
            .unwrap()
            .native_actor_ownership(identity.instance)
            .unwrap()
            .unwrap();
        assert_eq!(
            ownership.source().launch.session_id,
            None,
            "the injected census write must fail after agent adoption"
        );
        assert!(
            !store
                .lock()
                .unwrap()
                .agent_run(accepted.run.id)
                .unwrap()
                .state
                .is_terminal(),
            "uncommitted identity must not acknowledge the run outcome"
        );
        db.execute_batch("DROP TRIGGER reject_confirmed_census;")
            .unwrap();
    }
    wait(
        || {
            store
                .lock()
                .unwrap()
                .native_actor_ownership(identity.instance)
                .unwrap()
                .unwrap()
                .source()
                .launch
                .session_id
                .as_deref()
                == Some(confirmed.as_str())
        },
        "confirmed census publication was not retried",
    );
    let ownership = store
        .lock()
        .unwrap()
        .native_actor_ownership(identity.instance)
        .unwrap()
        .unwrap();
    assert_eq!(ownership.owner(), &identity.record);
    assert_eq!(settled(&host, accepted.run.id).state, State::Succeeded);
    let (pane, provider_session) = saved_pane();
    assert_eq!(pane.launch.session_id.as_deref(), Some(confirmed.as_str()));
    assert_eq!(provider_session.as_deref(), Some(confirmed.as_str()));
    // Use the daemon's real stop boundary, then reopen only its durable model.
    if !shutdown_before_confirmation {
        crate::host::finish_chat_shutdown(&host).unwrap();
    }
    assert!(!handle.owns_work());
    wait(
        || !identity.record.root.is_current() && !identity.record.holder.is_current(),
        "daemon stop left retained processes alive",
    );
    if home != ProviderHome::Original {
        let retirement = store
            .lock()
            .unwrap()
            .native_actor_retirement(identity.instance)
            .unwrap()
            .unwrap();
        assert_eq!(retirement.scope(), handle.launch_account_scope());
        assert_eq!(retirement.confirmed_session(), Some(confirmed.as_str()));
        return;
    }
    let mut restarted = HostState::new(proof);
    restarted.install_model(Registry::at(&path).unwrap());
    assert!(restarted.chats.is_empty());
    let restarted = Arc::new(crate::host::state::HostLock::new(restarted));
    for query_id in [id.to_string(), confirmed[..8].to_owned()] {
        let page = read(
            &restarted,
            &Authority::default(),
            query(&query_id, None, 10),
        )
        .unwrap();
        assert!(page.session.exited);
        assert!(
            matches!(&page.entries.last().unwrap().content, Content::User(text) if text.text == "Now open a PR")
        );
    }
}

/// Compiles the interactive `agy` fixture into the fixture's `bin`, beside the
/// marker it requires of every path it writes under.
#[cfg(target_os = "linux")]
fn install_agy_terminal(root: &Path) -> std::path::PathBuf {
    use crate::repository::{
        CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor,
    };
    std::fs::write(root.join(".cagents-fixture-root"), "").unwrap();
    let executable = root.join("bin/agy");
    let command = CommandSpec::new("cc")
        .args([
            "-O2",
            "-o",
            executable.to_str().unwrap(),
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../tests/fixtures/agy-terminal.c"
            ),
        ])
        .timeout(Duration::from_secs(30))
        .output_limits(64 * 1024, 64 * 1024);
    SystemProcessExecutor
        .execute(&command, &CancellationToken::new())
        .unwrap()
        .require_success(&command.program)
        .unwrap();
    executable
}

/// The conversations whose presence lock an `agy` under `home` has taken.
#[cfg(target_os = "linux")]
fn agy_conversations(home: &Path) -> Vec<String> {
    std::fs::read_dir(home.join(".gemini/antigravity-cli/presence"))
        .map(|entries| {
            entries
                .filter_map(|entry| {
                    let name = entry.ok()?.file_name().into_string().ok()?;
                    name.strip_suffix(".lock").map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The text of a page's messages, oldest first.
#[cfg(target_os = "linux")]
fn texts(page: &Page) -> Vec<String> {
    page.entries
        .iter()
        .filter_map(|entry| match &entry.content {
            Content::User(text) => Some(format!("user: {}", text.text)),
            Content::Assistant { text, .. } => Some(format!("agent: {}", text.text)),
            _ => None,
        })
        .collect()
}

/// Runs `program` in a terminal of the fixture's project, its home the
/// fixture's.
#[cfg(target_os = "linux")]
fn open_terminal(
    host: &SharedHost,
    root: &Path,
    program: &str,
    arguments: &[&str],
) -> (TerminalId, crate::terminal::TerminalHandle) {
    use crate::model::{LaunchRecipe, TerminalContinuity, TerminalSession};
    host.lock().unwrap().register_client(1);
    let id = TerminalId::new();
    let recipe = LaunchRecipe {
        program: program.into(),
        arguments: arguments.iter().map(|&argument| argument.into()).collect(),
        working_directory: root.join("project"),
        environment: [
            (
                "HOME".into(),
                root.join("home").to_string_lossy().into_owned(),
            ),
            ("FAKE_AGY_SUBAGENTS".into(), "2".into()),
        ]
        .into(),
        unset_environment: Default::default(),
    };
    crate::host::state::spawn_terminal(
        host,
        1,
        TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id,
            launch: recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
        },
        Default::default(),
    )
    .unwrap();
    let terminal = host.lock().unwrap().terminals[&id].handle.clone();
    (id, terminal)
}

/// How many steps agy has logged of `conversation`.
#[cfg(target_os = "linux")]
fn agy_steps(home: &Path, conversation: &str) -> usize {
    std::fs::read_to_string(home.join(format!(
        ".gemini/antigravity-cli/brain/{conversation}/.system_generated/logs/transcript.jsonl"
    )))
    .map(|log| log.lines().count())
    .unwrap_or_default()
}

/// Reads `handle` until the reading is the one awaited: a pane is listed once
/// its worker has recognized its agent, and again once it has seen it leave.
#[cfg(target_os = "linux")]
fn read_until<T>(
    host: &SharedHost,
    handle: &str,
    awaited: impl Fn(Result<Page, String>) -> Result<T, Result<Page, String>>,
) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match awaited(read(host, &Authority::default(), query(handle, None, 10))) {
            Ok(reading) => return reading,
            Err(other) => assert!(Instant::now() < deadline, "{other:?}"),
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_terminal_agy_transcript_follows_the_conversation_it_holds() {
    if isolated("host::agent_execution::tests::transcript::a_terminal_agy_transcript_follows_the_conversation_it_holds").is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap();
    let agy = install_agy_terminal(root);
    let home = root.join("home");
    // Started bare, as a person starts it, so its argv never names the
    // conversation it goes on to be in.
    let (id, terminal) = open_terminal(&host, root, &agy.to_string_lossy(), &[]);
    let say = |text: &str| terminal.input(format!("{text}\r")).unwrap();
    let authority = Authority::default();
    let session = id.to_string();
    let read_when_listed = |handle: &str| read_until(&host, handle, |reading| reading.map_err(Err));

    // Until its first message it is in no conversation, and says so.
    let refusal = read_until(&host, &session, |reading| match reading {
        Err(error) if error.starts_with("Antigravity") => Ok(error),
        other => Err(other),
    });
    assert_eq!(
        refusal,
        "Antigravity in this terminal has not started a conversation yet. \
        Send it a message, then retry."
    );

    say("Inspect the started conversation");
    eventually(|| agy_conversations(&home).len() == 1, "agy never started");
    let started = agy_conversations(&home).remove(0);
    let started = started.as_str();
    eventually(|| agy_steps(&home, started) == 2, "agy never answered");
    let page = read_when_listed(&session);
    assert_eq!(page.session.session.surface, DirectorySurface::Terminal);
    assert_eq!(page.session.session.provider, Some(Provider::Antigravity));
    assert!(page.session.active_at.is_some());
    assert_eq!(
        texts(&page),
        [
            "user: Inspect the started conversation".to_owned(),
            format!("agent: Fixture reply in conversation {}.", &started[..8]),
        ]
    );

    // After `/clear`, only the lock it now holds names the conversation the
    // terminal shows.
    say("/clear");
    eventually(|| agy_conversations(&home).len() == 2, "agy never cleared");
    let cleared = agy_conversations(&home)
        .into_iter()
        .find(|conversation| conversation != started)
        .unwrap();
    say("Continue after the clear");
    eventually(
        || agy_steps(&home, &cleared) == 2,
        "agy never answered after the clear",
    );
    let expected = [
        "user: Continue after the clear".to_owned(),
        format!("agent: Fixture reply in conversation {}.", &cleared[..8]),
    ];
    assert_eq!(texts(&read_when_listed(&session)), expected);
    // Its own conversation ID names the terminal too.
    assert_eq!(texts(&read_when_listed(&cleared[..8])), expected);

    // Once agy has exited, the conversation it was last in is still read.
    say("/exit");
    eventually(|| terminal.is_completed(), "agy never exited");
    // Only the resume hint it recorded is left to name the conversation.
    for handle in [&session, &cleared] {
        let page = read(&host, &authority, query(handle, None, 10)).unwrap();
        assert_eq!(page.session.session.id, id);
        assert!(page.session.exited);
        assert_eq!(texts(&page), expected);
    }
}

/// Typed into a shell, as most agents are, an agent leaves its conversation on
/// screen when it exits, and the shell goes on.
#[cfg(target_os = "linux")]
#[test]
fn a_shell_keeps_the_conversation_of_the_agent_that_left_it() {
    if isolated("host::agent_execution::tests::transcript::a_shell_keeps_the_conversation_of_the_agent_that_left_it").is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap();
    let agy = install_agy_terminal(root);
    let home = root.join("home");
    let (id, terminal) = open_terminal(&host, root, "/bin/sh", &["-i"]);
    let say = |text: &str| terminal.input(format!("{text}\r")).unwrap();
    let session = id.to_string();
    assert!(
        read(&host, &Authority::default(), query(&session, None, 10))
            .unwrap_err()
            .starts_with("No session with a conversation matches"),
        "a shell no agent ran in has none to read"
    );

    say(&agy.to_string_lossy());
    // Asking observes at once, where the worker's own looks space out.
    eventually(
        || matches!(terminal.observe_agent(), Ok(Some(_))),
        "agy was never recognized",
    );
    say("Inspect the started conversation");
    eventually(|| agy_conversations(&home).len() == 1, "agy never started");
    let started = agy_conversations(&home).remove(0);
    eventually(|| agy_steps(&home, &started) == 2, "agy never answered");
    let expected = [
        "user: Inspect the started conversation".to_owned(),
        format!("agent: Fixture reply in conversation {}.", &started[..8]),
    ];
    let running = read_until(&host, &session, |reading| reading.map_err(Err));
    assert!(!running.session.exited);
    assert_eq!(texts(&running), expected);
    let latest = || super::super::transcript::latest_item(&host, id);
    assert!(latest().is_some(), "agy is in the conversation");

    say("/exit");
    for handle in [&session, &started] {
        let left = read_until(&host, handle, |reading| match reading {
            Ok(page) if page.session.exited => Ok(page),
            other => Err(other),
        });
        assert_eq!(left.session.session.id, id);
        assert_eq!(left.session.session.provider, Some(Provider::Antigravity));
        assert_eq!(texts(&left), expected);
    }
    assert!(!terminal.is_completed(), "the shell is still there");
    // Still read above, it is not what whatever runs there now is at.
    eventually(
        || latest().is_none(),
        "the shell has a latest message of its own",
    );
    eventually(
        || {
            host.lock().unwrap().terminals[&id]
                .session
                .resume_hint
                .is_none()
        },
        "an agent that left could still be relaunched",
    );

    // Another agent in the same shell is in a conversation of its own, and
    // the one before it is not read in its place.
    say(&agy.to_string_lossy());
    read_until(&host, &session, |reading| match reading {
        Err(error) if error.starts_with("Antigravity") => Ok(()),
        other => Err(other),
    });
}

/// Nothing tells which conversation the second agent in a shell is in, and
/// the first one's is not taken for it.
#[cfg(target_os = "linux")]
#[test]
fn a_shell_never_shows_the_conversation_of_one_agent_as_the_next_ones() {
    if isolated("host::agent_execution::tests::transcript::a_shell_never_shows_the_conversation_of_one_agent_as_the_next_ones").is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap();
    let agy = install_agy_terminal(root);
    let agy = agy.to_string_lossy();
    let home = root.join("home");
    let (id, terminal) = open_terminal(&host, root, "/bin/sh", &["-i"]);
    let say = |text: &str| terminal.input(format!("{text}\r")).unwrap();
    let session = id.to_string();
    let exited = |reading: Result<Page, String>| match reading {
        Ok(page) if page.session.exited => Ok(page),
        other => Err(other),
    };

    say(&agy);
    eventually(
        || matches!(terminal.observe_agent(), Ok(Some(_))),
        "agy was never recognized",
    );
    say("Inspect the started conversation");
    eventually(|| agy_conversations(&home).len() == 1, "agy never started");
    let started = agy_conversations(&home).remove(0);
    eventually(|| agy_steps(&home, &started) == 2, "agy never answered");
    let first = texts(&read_until(&host, &session, |reading| reading.map_err(Err)));
    say("/exit");
    assert_eq!(texts(&read_until(&host, &session, exited)), first);

    // Escaped in a resume hint, its command line is longer than one may be.
    say(&format!(
        r#"{agy} --model "$(printf '%3000s' '' | tr ' ' '\002')""#
    ));
    eventually(
        || matches!(terminal.observe_conversation(), Ok(seen) if seen.agent.is_some()),
        "the second agy was never recognized",
    );
    assert_eq!(terminal.observe_conversation().unwrap().hint, None);
    let refusal = read_until(&host, &session, |reading| match reading {
        Err(error) if error.starts_with("cagents can't tell which") => Ok(error),
        other => Err(other),
    });
    assert!(refusal.contains("Antigravity"), "{refusal}");
    assert_eq!(super::super::transcript::latest_item(&host, id), None);

    // Once it has left, too, the shell still has the first one's.
    say("/exit");
    assert_eq!(texts(&read_until(&host, &session, exited)), first);
}

/// An agent on its way out lets go of its conversation before it is gone. A
/// look in between finds it in none, or in the one its command line names,
/// and must not lose the one it was in.
#[cfg(target_os = "linux")]
#[test]
fn a_shell_keeps_a_conversation_its_agent_let_go_of_before_leaving() {
    if isolated("host::agent_execution::tests::transcript::a_shell_keeps_a_conversation_its_agent_let_go_of_before_leaving").is_some() {
        return;
    }
    let (host, _, path) = fixture();
    let root = path.parent().unwrap();
    let agy = install_agy_terminal(root).to_string_lossy().into_owned();
    let home = root.join("home");
    let (id, terminal) = open_terminal(&host, root, "/bin/sh", &["-i"]);
    let say = |text: &str| terminal.input(format!("{text}\r")).unwrap();
    let session = id.to_string();
    // Asking looks at once, where the worker's own looks space out.
    let shows = |conversation: &str| {
        let hint = terminal.observe_conversation().unwrap().hint;
        hint.is_some_and(|hint| hint.contains(conversation))
    };

    let launched = "45b36806-695e-4c11-a704-bccc3406e757";
    let mut known = Vec::new();
    for command in [agy.clone(), format!("{agy} --conversation {launched}")] {
        say(&command);
        eventually(
            || matches!(terminal.observe_agent(), Ok(Some(_))),
            "agy was never recognized",
        );
        // The conversation it goes on to be in is not the one it was started
        // with.
        say("/clear");
        let new = |known: &[String]| {
            agy_conversations(&home)
                .into_iter()
                .find(|id| id != launched && !known.contains(id))
        };
        eventually(|| new(&known).is_some(), "agy never cleared");
        let conversation = new(&known).unwrap();
        say("Inspect the started conversation");
        eventually(
            || agy_steps(&home, &conversation) == 2,
            "agy never answered",
        );
        let expected = [
            "user: Inspect the started conversation".to_owned(),
            format!(
                "agent: Fixture reply in conversation {}.",
                &conversation[..8]
            ),
        ];
        eventually(|| shows(&conversation), "agy never showed its conversation");

        say("/release");
        // It still runs, and a look finds that it is not in it now.
        eventually(
            || {
                terminal.observe_conversation().unwrap();
                read(&host, &Authority::default(), query(&conversation, None, 10)).is_err()
            },
            "agy never let go",
        );
        // Resuming it never goes back to the one it was started with.
        assert!(!shows(launched));

        say("/exit");
        for handle in [&session, &conversation] {
            let left = read_until(&host, handle, |reading| match reading {
                Ok(page) if page.session.exited => Ok(page),
                other => Err(other),
            });
            assert_eq!(left.session.session.id, id);
            assert_eq!(texts(&left), expected);
        }
        known.push(conversation);
    }
}

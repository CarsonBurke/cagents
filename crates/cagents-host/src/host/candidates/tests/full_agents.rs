//! What a session with Full approvals does with candidates in the person's
//! place, as itself, and that nobody else gained anything by it.

use super::*;

/// A daemon with a shell, the shell's session, and its authority as an agent
/// there with Full approvals and one with limited approvals present it.
struct Sessions {
    host: SharedHost,
    worktree: PathBuf,
    shell: TerminalId,
    full: Authority,
    limited: Authority,
    _temp: tempfile::TempDir,
}

impl Sessions {
    fn new() -> Self {
        let (temp, host, _repo, worktree) = fixture();
        let registry = Registry::at(&temp.path().join("workspace.sqlite3")).unwrap();
        host.lock().unwrap().install_model(registry);
        let (shell, authority) = shell_in(&host, &worktree);
        Self {
            full: as_agent(&authority, shell, true),
            limited: as_agent(&authority, shell, false),
            host,
            worktree,
            shell,
            _temp: temp,
        }
    }

    fn candidate(&self) -> Candidate {
        create(&self.host, Uuid::new_v4(), &self.worktree)
    }

    /// Asks as a process of a hosted session does.
    fn ask(&self, authority: &Authority, request: Request) -> Result<Response, ProtocolError> {
        let request = ClientRequest::Candidates {
            authority: authority.clone(),
            request,
        };
        let (response, _, _) = client::process_request(&self.host, AGENT, request)?;
        let ServerResponse::Candidates(response) = response else {
            panic!("expected a candidate response");
        };
        Ok(*response)
    }

    /// Has the connection act as the agent `authority` is, as its CLI does.
    fn authenticate(&self, authority: &Authority) {
        let authority = authority.clone();
        let request = ClientRequest::Authenticate { authority };
        client::process_request(&self.host, AGENT, request).unwrap();
    }

    fn refused(&self, authority: &Authority, request: Request) -> String {
        let error = self.ask(authority, request).unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::PermissionDenied, "{error:?}");
        error.message
    }

    fn unread(&self, id: CandidateId) -> bool {
        let candidate = show(&self.host, Request::Show { id });
        candidate
            .last_viewed_ms
            .is_none_or(|viewed| viewed < candidate.updated_ms)
    }
}

fn look(candidate: &Candidate) -> Request {
    Request::MarkViewed {
        id: candidate.id,
        through_ms: candidate.updated_ms,
    }
}

fn update(id: CandidateId) -> Request {
    Request::Update {
        id,
        title: Some("Revised".into()),
        description: None,
    }
}

fn promote(id: CandidateId) -> Request {
    Request::Promote {
        id,
        pull_request: "https://example.invalid/project/pull/42".into(),
    }
}

fn feedback(id: CandidateId, feedback_id: Uuid) -> Request {
    Request::Feedback {
        id,
        feedback_id,
        feedback: Feedback::Comment("Please preserve ordering.".into()),
        destination: FeedbackDestination::Author,
    }
}

#[test]
fn feedback_of_a_full_agent_is_kept_shown_and_delivered_as_its_own() {
    let sessions = Sessions::new();
    let host = &sessions.host;
    let candidate = sessions.candidate();
    let id = candidate.id;
    let (author, mut chat) = install_feedback_author(host, &candidate);
    send(host, look(&candidate));
    assert!(!sessions.unread(id));

    let feedback_id = Uuid::new_v4();
    let request = feedback(id, feedback_id);
    let post = || {
        let Response::Feedback(receipt) = sessions.ask(&sessions.full, request.clone()).unwrap()
        else {
            panic!("expected a feedback receipt");
        };
        assert!(
            matches!(receipt.delivery, FeedbackDelivery::AuthorMailbox { .. }),
            "{:?}",
            receipt.delivery
        );
        receipt.event.sequence
    };
    let sequence = post();
    assert!(sessions.unread(id), "the person hasn't seen it");

    // The author gets a message from the agent, not a prompt of the person's.
    let message = agent_execution::registry(host)
        .unwrap()
        .lock()
        .unwrap()
        .message(MessageId::from_uuid(feedback_id))
        .unwrap()
        .unwrap();
    assert_eq!(message.from.session, Some(sessions.shell));
    assert!(message.from.lineage.is_some());
    assert_eq!(message.to.lineage, Some(author.lineage));
    let opening = format!("Context: an agent's feedback on candidate {id}.\n\n");
    let told = message.body.strip_prefix(opening.as_str());
    assert!(
        told.is_some_and(|told| told.starts_with("Please preserve ordering.\n\n")),
        "{}",
        message.body
    );
    assert_eq!(chat.prompt_count(), 0);

    // A retry sends nothing again, and nobody else can take over its ID.
    assert_eq!(post(), sequence);
    let taken = client::process_request(
        host,
        USER,
        ClientRequest::Candidates {
            authority: Authority::default(),
            request,
        },
    );
    assert_eq!(taken.unwrap_err().code, ProtocolErrorCode::InvalidRequest);

    let events = timeline(host, id, None, 50).events;
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].sequence, sequence);
    assert_eq!(
        events[1].kind,
        EventKind::Comment {
            session: Some(sessions.shell),
            text: "Feedback for the author\n\nPlease preserve ordering.".into(),
        }
    );

    // The person's own still reads as theirs.
    send(host, feedback(id, Uuid::new_v4()));
    let events = timeline(host, id, None, 50).events;
    assert!(matches!(events[2].kind, EventKind::Feedback { .. }));

    // A damaged record of who sent it neither hides the timeline nor makes it
    // the person's.
    rusqlite::Connection::open(sessions._temp.path().join("candidates.sqlite3"))
        .unwrap()
        .execute("UPDATE candidate_feedback_agents SET session='?'", [])
        .unwrap();
    let events = timeline(host, id, None, 50).events;
    assert_eq!(events.len(), 3);
    assert!(
        matches!(
            events[1].kind,
            EventKind::Comment { session: Some(session), .. } if session != sessions.shell
        ),
        "{:?}",
        events[1].kind
    );
    chat.close();
    close_shell(host, sessions.shell);
}

#[test]
fn a_full_agent_settles_any_candidate_and_leaves_it_unread() {
    let sessions = Sessions::new();
    let host = &sessions.host;
    let (kept, dropped) = (sessions.candidate(), sessions.candidate());
    sessions.authenticate(&sessions.full);
    let ask = |request| sessions.ask(&sessions.full, request).unwrap();
    send(host, look(&kept));
    let log = acts(|| {
        ask(update(kept.id));
        ask(Request::Comment {
            id: kept.id,
            text: "Looks right".into(),
        });
        ask(Request::EnsureChannel { id: kept.id });
        ask(promote(kept.id));
        ask(Request::Discard { id: dropped.id });
        sessions
            .ask(&sessions.full, promote(dropped.id))
            .unwrap_err();
    });
    // What the timeline doesn't say the agent did, the log does.
    assert_eq!(
        log,
        [
            act_line("update_candidate", kept.id, "done"),
            act_line("open_candidate_channel", kept.id, "done"),
            act_line("promote_candidate", kept.id, "done"),
            act_line("discard_candidate", dropped.id, "done"),
            act_line("promote_candidate", dropped.id, "refused"),
        ]
    );
    let now = show(host, Request::Show { id: kept.id });
    assert_eq!(now.title, "Revised");
    // The channel's name is the agent's, not one the person chose.
    let channel = agent_execution::registry(host)
        .unwrap()
        .lock()
        .unwrap()
        .channel(now.channel.unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(channel.title, "Revised");
    assert_eq!(channel.title_source, ChannelTitleSource::Agent);
    assert!(matches!(now.state, State::Promoted { .. }));
    assert_eq!(
        show(host, Request::Show { id: dropped.id }).state,
        State::Discarded
    );
    assert!(
        timeline(host, kept.id, None, 50)
            .events
            .iter()
            .any(|event| matches!(
                event.kind,
                EventKind::Comment { session: Some(session), .. } if session == sessions.shell
            ))
    );

    // Nor can it say that the person has seen it.
    assert!(sessions.unread(kept.id));
    let refusal = sessions.refused(&sessions.full, look(&now));
    assert!(refusal.contains("what they have seen"), "{refusal}");
    assert!(sessions.unread(kept.id));

    // Feedback to itself would only come back to it.
    let own = sessions.candidate();
    mine(&sessions, &own);
    let log = acts(|| {
        ask(update(own.id));
    });
    assert!(log.is_empty(), "its own to change: {log:?}");
    let error = sessions
        .ask(&sessions.full, feedback(own.id, Uuid::new_v4()))
        .unwrap_err();
    assert_eq!(error.message, OWN_CANDIDATE);
    close_shell(host, sessions.shell);
}

/// Has the shell be who filed `candidate`.
fn mine(sessions: &Sessions, candidate: &Candidate) {
    let Actor::Full { lineage, session } = actor(&sessions.host, &sessions.full).unwrap() else {
        panic!("its approvals are Full");
    };
    let handle = sessions.host.services().candidates().unwrap();
    handle
        .store()
        .edit(candidate.id, |candidate| {
            candidate.author = Some(crate::candidates::Author {
                session,
                lineage,
                channel: None,
                transcript_item: None,
                identity: None,
            });
            Ok(vec![])
        })
        .unwrap();
}

/// The same session with its approvals lowered: they are read each time.
#[test]
fn a_limited_agent_settles_only_what_it_filed_and_reviews_nothing() {
    let sessions = Sessions::new();
    let (own, other) = (sessions.candidate(), sessions.candidate());
    mine(&sessions, &own);
    let refused = |request| sessions.refused(&sessions.limited, request);
    for request in [
        update(other.id),
        promote(other.id),
        Request::Comment {
            id: other.id,
            text: "Looks right".into(),
        },
        Request::Discard { id: other.id },
    ] {
        let error = sessions.ask(&sessions.limited, request).unwrap_err();
        assert!(error.message.contains("candidate author"), "{error:?}");
    }
    for candidate in [&own, &other] {
        for request in [
            feedback(candidate.id, Uuid::new_v4()),
            Request::EnsureChannel { id: candidate.id },
            look(candidate),
        ] {
            refused(request);
        }
    }
    assert_eq!(timeline(&sessions.host, other.id, None, 50).events.len(), 1);
    assert_eq!(
        show(&sessions.host, Request::Show { id: other.id }).channel,
        None
    );

    let ask = |request| sessions.ask(&sessions.limited, request).unwrap();
    ask(update(own.id));
    ask(Request::Discard { id: own.id });
    assert_eq!(
        show(&sessions.host, Request::Show { id: own.id }).state,
        State::Discarded
    );

    // Its session over, its authority counts for nothing, Full or not.
    close_shell(&sessions.host, sessions.shell);
    for authority in [&sessions.full, &sessions.limited] {
        sessions.refused(authority, Request::EnsureChannel { id: other.id });
        sessions.refused(authority, Request::Discard { id: other.id });
    }
}

#[test]
fn an_agents_own_connection_reviews_as_itself_while_its_approvals_are_full() {
    let sessions = Sessions::new();
    let id = sessions.candidate().id;
    let open = || Request::EnsureChannel { id };
    sessions.authenticate(&sessions.full);
    sessions.ask(&sessions.full, open()).unwrap();
    let refusal = sessions.refused(&Authority::default(), open());
    assert!(refusal.contains("own session's authority"), "{refusal}");
    let retired = Request::Queue {
        id,
        mode: StewardMode::Merge,
        attempt: Uuid::new_v4(),
    };
    let error = sessions.ask(&sessions.full, retired).unwrap_err();
    assert_eq!(error.message, crate::terminal_ipc::RETIRED_STEWARD_QUEUE);

    sessions.authenticate(&sessions.limited);
    for request in [open(), feedback(id, Uuid::new_v4())] {
        let refusal = sessions.refused(&sessions.limited, request);
        assert!(
            refusal.contains("because its approvals are limited"),
            "{refusal}"
        );
    }
    close_shell(&sessions.host, sessions.shell);
}

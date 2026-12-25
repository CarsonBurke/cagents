//! What an agent does with automations: one on this computer with Full
//! approvals all that the person may, recorded as its own doing, and any other
//! only what it asks for or reads in its own project.
use super::{slot_tests::by_hand, *};
use crate::{
    agent_execution::{
        Authority, Destination, Operation, Origin, State, Submit, concurrency::Setting,
        permission::Restriction,
    },
    automations::{
        Definition, LifecycleCause, LifecycleEvent, Proposal, ProposalState, Request as Ask,
        Response, Schedule, SchedulePattern, When,
    },
    host::agent_execution::tests::{fixture as installation, isolated, settled},
    model::{AgentId, TerminalId},
    test_timing::eventually,
};

struct Caller {
    agent: AgentId,
    session: TerminalId,
    authority: Authority,
    lineage: Lineage,
}

struct Fixture {
    host: SharedHost,
    root: PathBuf,
    handle: Handle,
    request: Submit,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = crate::host::finish_chat_shutdown(&self.host);
    }
}

impl Fixture {
    fn new() -> Self {
        let (host, request, path) = installation();
        let root = path.parent().unwrap().to_owned();
        agent_execution::registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .use_concurrency(Setting::fixed(8));
        let handle = by_hand(&host, &root);
        host.services().set_automations(Some(handle.clone()));
        Self {
            host,
            root,
            handle,
            request,
        }
    }

    /// A live conversation whose provider confirmed the permission `mode`.
    fn caller(&self, mode: &str) -> Caller {
        let mut request = self.request.clone();
        request.idempotency_key = Uuid::new_v4().to_string();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.permission_mode = Some(mode.into());
        let accepted = agent_execution::submit(&self.host, &Authority::default(), request).unwrap();
        assert_eq!(settled(&self.host, accepted.run.id).state, State::Succeeded);
        let agent = accepted.agent.id;
        let registry = agent_execution::registry(&self.host).unwrap();
        let (session, authority) = {
            let mut registry = registry.lock().unwrap();
            let session = registry.agent(agent).unwrap().session.unwrap();
            let authority = registry.register_agent_authority(&session).unwrap();
            (session.id(), authority)
        };
        let Origin::Child { parent: lineage } =
            agent_execution::origin(&self.host, &authority).unwrap()
        else {
            panic!("an agent's own authority names its lineage");
        };
        Caller {
            agent,
            session,
            authority,
            lineage,
        }
    }

    fn ask(&self, authority: &Authority, request: Ask) -> Result<Response, service::Error> {
        service::process_under_control(&self.host, authority.clone(), request)
    }

    fn automation(&self, authority: &Authority, request: Ask) -> Automation {
        match self.ask(authority, request).unwrap() {
            Response::Automation(automation) => *automation,
            other => panic!("expected an automation: {other:?}"),
        }
    }

    fn proposal(&self, authority: &Authority, request: Ask) -> Proposal {
        match self.ask(authority, request).unwrap() {
            Response::Proposal(proposal) => *proposal,
            other => panic!("expected a proposal: {other:?}"),
        }
    }

    fn definition(&self, name: &str) -> Definition {
        let Destination::New(agent) = self.request.destination.clone() else {
            unreachable!()
        };
        Definition {
            name: name.into(),
            prompt: "HOLD_UNTIL_INTERRUPT".into(),
            agent,
            when: When::Schedule(Schedule {
                pattern: SchedulePattern::Hourly { minute: 0 },
                timezone: "UTC".into(),
            }),
            builtin: None,
            visibility: None,
            session_mode: SessionMode::Fresh,
            reuse_minutes: None,
            account_chosen: false,
            precheck: None,
        }
    }

    fn propose(&self, authority: &Authority, name: &str) -> Proposal {
        self.proposal(
            authority,
            Ask::Propose {
                request: Uuid::new_v4(),
                definition: self.definition(name),
            },
        )
    }

    fn changes(&self, id: Uuid) -> Vec<LifecycleEvent> {
        let audit = Ask::Audit {
            id,
            before: None,
            limit: 20,
        };
        match self.ask(&Authority::default(), audit).unwrap() {
            Response::Audit(page) => page.events,
            other => panic!("expected changes: {other:?}"),
        }
    }

    /// Asks each thing only the person or a Full agent here may, and gives
    /// back what it was refused with.
    fn refused(&self, authority: &Authority, session: TerminalId) -> Vec<(Kind, String)> {
        let id = Uuid::new_v4();
        let person_or_full = [
            (
                Kind::Change,
                Ask::Create {
                    definition: self.definition("Refused"),
                },
            ),
            (
                Kind::Change,
                Ask::Edit {
                    id,
                    revision: 1,
                    definition: self.definition("Refused"),
                },
            ),
            (
                Kind::Change,
                Ask::SetEnabled {
                    id,
                    revision: 1,
                    enabled: true,
                    confirmed: true,
                },
            ),
            (
                Kind::Change,
                Ask::SetEnabled {
                    id,
                    revision: 1,
                    enabled: false,
                    confirmed: true,
                },
            ),
            (Kind::Change, Ask::Remove { id, revision: 1 }),
            (
                Kind::Change,
                Ask::RunNow {
                    id,
                    execution_revision: 1,
                    request: id,
                    confirmed: true,
                },
            ),
            (Kind::Change, Ask::Cancel { id, firing: id }),
            (
                Kind::Answer,
                Ask::PendingProposals {
                    repository: self.root.join("project"),
                    after: None,
                    limit: 20,
                },
            ),
            (
                Kind::Answer,
                Ask::ResolveProposal {
                    id,
                    revision: 1,
                    approved: true,
                },
            ),
            (
                Kind::Answer,
                Ask::ResolveProposal {
                    id,
                    revision: 1,
                    approved: false,
                },
            ),
            (Kind::Prompts, Ask::PromptAnswering),
            (
                Kind::Prompts,
                Ask::SetSessionPrompts {
                    session,
                    answered: false,
                },
            ),
            (
                Kind::Prompts,
                Ask::PromptDecisions {
                    automation: None,
                    session: None,
                    limit: 20,
                },
            ),
        ];
        person_or_full
            .into_iter()
            .map(|(kind, request)| {
                let asked = format!("{request:?}");
                match self.ask(authority, request) {
                    Err(service::Error::PermissionDenied(message)) => (kind, message),
                    other => panic!("{asked} was not refused: {other:?}"),
                }
            })
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Change,
    Answer,
    Prompts,
}

#[test]
fn a_full_agent_manages_automations_as_itself() {
    if isolated(
        "host::automations::broker::agent_tests::a_full_agent_manages_automations_as_itself",
    )
    .is_some()
    {
        return;
    }
    let fixture = Fixture::new();
    let full = fixture.caller("bypassPermissions");
    let by = Some(full.lineage);
    let ask = &full.authority;

    let created = fixture.automation(
        ask,
        Ask::Create {
            definition: fixture.definition("Digest"),
        },
    );
    assert_eq!(created.requested_by, by);
    let id = created.id;
    let edited = fixture.automation(
        ask,
        Ask::Edit {
            id,
            revision: created.revision,
            definition: fixture.definition("Renamed"),
        },
    );
    assert_eq!(edited.definition.name, "Renamed");
    let set_enabled = |revision, enabled| {
        fixture.automation(
            ask,
            Ask::SetEnabled {
                id,
                revision,
                enabled,
                confirmed: true,
            },
        )
    };
    let on = set_enabled(edited.revision, true);
    assert!(on.enabled);
    let off = set_enabled(on.revision, false);
    assert!(!off.enabled);

    let run_now = Ask::RunNow {
        id,
        execution_revision: off.execution_revision,
        request: Uuid::new_v4(),
        confirmed: true,
    };
    let Response::Firing(firing) = fixture.ask(ask, run_now).unwrap() else {
        panic!("expected the run");
    };
    assert_eq!(firing.started_by, by);
    eventually("the run beginning its turn", || {
        fixture.root.join("turn-open").exists()
    });
    let cancel = Ask::Cancel {
        id,
        firing: firing.id,
    };
    assert!(matches!(
        fixture.ask(ask, cancel).unwrap(),
        Response::CancellationRequested
    ));
    let run = settled(&fixture.host, firing.run.unwrap());
    let said = run.result.diagnostic.unwrap_or_default();
    assert!(said.contains("Another agent stopped this run"), "{said}");
    assert!(said.contains(&full.lineage.to_string()), "{said}");
    eventually("the automation letting go of its run", || {
        fixture.handle.tick(&fixture.host).unwrap();
        fixture
            .automation(ask, Ask::Show { id })
            .active_firing
            .is_none()
    });

    // Reads reach past its own project's scope, as the person's do.
    for request in [
        Ask::List {
            after: None,
            limit: 20,
        },
        Ask::History {
            id: None,
            before: None,
            limit: 20,
        },
        Ask::ShowFiring { id: firing.id },
        Ask::PromptAnswering,
        Ask::PromptDecisions {
            automation: None,
            session: None,
            limit: 20,
        },
        Ask::SetSessionPrompts {
            session: full.session,
            answered: false,
        },
    ] {
        fixture.ask(ask, request).unwrap();
    }

    let revision = fixture.automation(ask, Ask::Show { id }).revision;
    assert!(matches!(
        fixture.ask(ask, Ask::Remove { id, revision }).unwrap(),
        Response::Removed
    ));
    let changes = fixture.changes(id);
    for cause in [
        LifecycleCause::Created,
        LifecycleCause::Edited,
        LifecycleCause::Enabled,
        LifecycleCause::Disabled,
        LifecycleCause::Removed,
    ] {
        let change = changes
            .iter()
            .find(|change| change.cause == cause)
            .unwrap_or_else(|| panic!("{cause:?} was not recorded: {changes:?}"));
        assert_eq!(change.by_agent, by, "{change:?}");
    }

    // What the person does names no agent.
    let theirs = fixture.automation(
        &Authority::default(),
        Ask::Create {
            definition: fixture.definition("Theirs"),
        },
    );
    assert_eq!(theirs.requested_by, None);
    let changes = fixture.changes(theirs.id);
    assert!(!changes.is_empty());
    assert!(changes.iter().all(|change| change.by_agent.is_none()));
}

#[test]
fn a_full_agent_answers_schedule_requests_as_itself() {
    if isolated(
        "host::automations::broker::agent_tests::a_full_agent_answers_schedule_requests_as_itself",
    )
    .is_some()
    {
        return;
    }
    let fixture = Fixture::new();
    let full = fixture.caller("bypassPermissions");
    let limited = fixture.caller("default");
    let wanted = fixture.propose(&limited.authority, "Wanted");
    let unwanted = fixture.propose(&limited.authority, "Unwanted");
    let by_person = fixture.propose(&limited.authority, "Left to the person");

    let pending = Ask::PendingProposals {
        repository: wanted.definition.agent.target.repository.clone(),
        after: None,
        limit: 20,
    };
    let Response::Proposals(pending) = fixture.ask(&full.authority, pending).unwrap() else {
        panic!("expected the pending requests");
    };
    assert_eq!(pending.len(), 3);
    let read = fixture.proposal(&full.authority, Ask::Proposal { id: wanted.id });
    assert_eq!(read, wanted);

    let answer = |authority: &Authority, proposal: &Proposal, approved| {
        fixture.proposal(
            authority,
            Ask::ResolveProposal {
                id: proposal.id,
                revision: proposal.revision,
                approved,
            },
        )
    };
    let approved = answer(&full.authority, &wanted, true);
    assert_eq!(approved.decided_by, Some(full.lineage));
    let ProposalState::Approved { target, .. } = approved.state else {
        panic!("expected an approval: {approved:?}");
    };
    let automation = fixture.automation(&full.authority, Ask::Show { id: target });
    assert!(automation.enabled);
    assert_eq!(automation.requested_by, Some(limited.lineage));
    let changes = fixture.changes(target);
    assert!(!changes.is_empty());
    assert!(
        changes
            .iter()
            .all(|change| change.by_agent == Some(full.lineage)),
        "{changes:?}"
    );

    let declined = answer(&full.authority, &unwanted, false);
    assert_eq!(declined.state, ProposalState::Declined);
    assert_eq!(declined.decided_by, Some(full.lineage));
    // The agent that asked reads who answered.
    let seen = fixture.proposal(&limited.authority, Ask::Proposal { id: unwanted.id });
    assert_eq!(seen.decided_by, Some(full.lineage));

    let theirs = answer(&Authority::default(), &by_person, false);
    assert_eq!(theirs.decided_by, None);
}

#[test]
fn an_agent_without_full_approvals_here_is_refused_and_told_what_it_can_do() {
    use crate::{
        device_trust::{LinkKey, Request as Trust},
        host::device_trust,
    };
    if isolated("host::automations::broker::agent_tests::an_agent_without_full_approvals_here_is_refused_and_told_what_it_can_do").is_some() {
        return;
    }
    let fixture = Fixture::new();
    let assert_told = |refusals: Vec<(Kind, String)>, linked: bool| {
        for (kind, message) in refusals {
            assert!(
                message.contains("an agent on this computer with Full approvals"),
                "{message}"
            );
            let instead = match kind {
                _ if linked => "Ask the person.",
                Kind::Answer => "`cagents automation proposal ID`",
                Kind::Change | Kind::Prompts => "`cagents automation propose`",
            };
            assert!(message.contains(instead), "{kind:?}: {message}");
        }
    };

    let limited = fixture.caller("default");
    assert_told(fixture.refused(&limited.authority, limited.session), false);
    // It still reads its own project's automations.
    let list = || Ask::List {
        after: None,
        limit: 20,
    };
    fixture.ask(&limited.authority, list()).unwrap();

    let sandboxed = fixture.caller("bypassPermissions");
    fixture
        .host
        .lock()
        .unwrap()
        .chats
        .get(&sandboxed.session)
        .unwrap()
        .stream()
        .launched_sandbox = Some(Restriction::Sandbox);
    assert_told(
        fixture.refused(&sandboxed.authority, sandboxed.session),
        false,
    );

    // A Full session of another computer, which this daemon stands for too.
    let full = fixture.caller("bypassPermissions");
    let trust = fixture.root.join("device-trust.json");
    let (peer, key) = (Uuid::new_v4(), LinkKey::generate().unwrap());
    for request in [
        Trust::SaveLink {
            device: "devx".into(),
            peer,
            key: key.clone(),
            agents_allowed: true,
        },
        Trust::RegisterPeer {
            peer,
            label: "laptop".into(),
            key,
        },
    ] {
        device_trust::process_at(&trust, request).unwrap();
    }
    let client = 41;
    let nonce = device_trust::challenge(&fixture.host, client).unwrap();
    let (_, claim, proof) =
        device_trust::sign_at(&trust, &fixture.host, &full.authority, "devx", &nonce).unwrap();
    let linked =
        device_trust::authenticate_at(&trust, &fixture.host, client, peer, &claim, &proof).unwrap();
    assert_told(fixture.refused(&linked, full.session), true);

    // Its approvals count as they are when it asks.
    let all_runs = || Ask::History {
        id: None,
        before: None,
        limit: 20,
    };
    fixture.ask(&full.authority, all_runs()).unwrap();
    let chat = fixture
        .host
        .lock()
        .unwrap()
        .chats
        .get(&full.session)
        .unwrap()
        .handle()
        .clone();
    chat.command(crate::chat::Command::SetPermissionMode {
        mode: "manual".into(),
    })
    .unwrap();
    eventually("the mode changing", || {
        chat.permission_mode()
            .is_some_and(|mode| mode != "bypassPermissions")
    });
    assert_told(fixture.refused(&full.authority, full.session), false);

    // Nor does an authority outlive its session.
    let closed = fixture.caller("bypassPermissions");
    fixture.ask(&closed.authority, all_runs()).unwrap();
    agent_execution::process(
        &fixture.host,
        Authority::default(),
        Operation::Close(closed.agent),
    )
    .unwrap();
    fixture.refused(&closed.authority, closed.session);
    fixture.ask(&closed.authority, list()).unwrap_err();
}

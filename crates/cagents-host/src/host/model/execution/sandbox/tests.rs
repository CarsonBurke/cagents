use super::super::{
    encode,
    tests::{fixture, source},
};
use super::*;
use crate::{
    agent::antigravity::names_sandbox,
    agent_execution::{Accepted, Destination, Placement, ResultSummary, Run, State, Submit},
    host::model::{SCHEMA_VERSION, Selection, migrate_through, schema},
    model::{ChannelId, RunId, TerminalId},
};

/// A request that names a mode, as every agent that another one starts has.
fn antigravity(request: &Submit, key: &str) -> Submit {
    let mut request = request.clone();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.provider = Provider::Antigravity;
    spec.permission_mode = Some("auto".into());
    request.idempotency_key = key.into();
    request
}

/// Accepts an agent from `origin` whose caller settles nothing.
fn accept(registry: &mut Registry, origin: &Origin, request: &Submit, key: &str) -> Accepted {
    registry
        .submit_agent(origin, &antigravity(request, key), 1)
        .unwrap()
}

/// Gives `accepted` a session, and is what agents started from it name.
fn open(registry: &mut Registry, accepted: &Accepted) -> Origin {
    let session = source();
    let parent = Lineage(session.id());
    registry
        .reserve_agent_launch(accepted.agent.id, &session)
        .unwrap();
    registry
        .bind_agent(accepted.agent.id, None, session)
        .unwrap();
    Origin::Child { parent }
}

fn forget(registry: &Registry, agent: AgentId) {
    registry
        .db
        .execute(
            "UPDATE agent_policies SET sandbox = NULL WHERE agent = ?1",
            [agent.to_string()],
        )
        .unwrap();
}

#[test]
fn an_agent_keeps_what_was_settled_when_it_was_accepted() {
    let (mut registry, _directory, request) = fixture();
    let lead = accept(&mut registry, &Origin::User, &request, "lead");
    assert_eq!(
        registry.agent_sandbox(lead.agent.id).unwrap(),
        Some(Sandbox::Unset)
    );
    let from_lead = open(&mut registry, &lead);
    for settled in [
        None,
        Some(Sandbox::Unset),
        Some(Sandbox::On),
        Some(Sandbox::Assumed),
    ] {
        let request = antigravity(&request, &format!("child-{settled:?}"));
        let selection = Selection {
            led: Led {
                sandbox: settled,
                within_lead: None,
            },
            ..Selection::default()
        };
        let child = registry
            .submit_agent_with_spec(&from_lead, &request, selection, None, 1)
            .unwrap();
        assert_eq!(registry.agent_sandbox(child.agent.id).unwrap(), settled);
    }
}

#[test]
fn an_agent_keeps_whether_an_agent_started_it() {
    let (mut registry, _directory, request) = fixture();
    let lead = accept(&mut registry, &Origin::User, &request, "lead");
    let from_lead = open(&mut registry, &lead);
    for within_lead in [None, Some(false), Some(true)] {
        let request = antigravity(&request, &format!("child-{within_lead:?}"));
        let selection = Selection {
            led: Led {
                sandbox: None,
                within_lead,
            },
            ..Selection::default()
        };
        let child = registry
            .submit_agent_with_spec(&from_lead, &request, selection, None, 2)
            .unwrap();
        assert_eq!(
            registry.agent_within_lead(child.agent.id).unwrap(),
            within_lead
        );
        assert_eq!(registry.agent_sandbox(child.agent.id).unwrap(), None);
    }
    assert_eq!(registry.agent_within_lead(lead.agent.id).unwrap(), None);
}

/// What led to an agent is followed through its leads and the terminals they
/// opened, for a new agent as for one that an earlier version accepted.
#[test]
fn what_led_to_an_agent_is_followed_to_the_person() {
    let (mut registry, _directory, request) = fixture();
    let nobody = BTreeSet::new();
    let lead = accept(&mut registry, &Origin::User, &request, "lead");
    let Origin::Child { parent: lead_at } = open(&mut registry, &lead) else {
        unreachable!()
    };
    let child = accept(
        &mut registry,
        &Origin::Child { parent: lead_at },
        &request,
        "child",
    );
    let Origin::Child { parent: child_at } = open(&mut registry, &child) else {
        unreachable!()
    };
    let shell = Lineage(TerminalId::new());
    registry.own_terminal(shell, child_at).unwrap();
    let stranger = Lineage(TerminalId::new());
    let leads = |registry: &Registry, from, known, by_person: Option<&BTreeSet<AgentId>>| {
        let leads = registry.sandbox_leads(from, known, by_person).unwrap();
        (
            leads.sandboxed,
            leads.sessions.len(),
            leads.complete,
            leads.unsure,
        )
    };

    // A person's settings may have put the lead in the sandbox, so its session
    // counts although nothing is kept for it.
    assert_eq!(
        leads(&registry, lead_at, false, Some(&nobody)),
        (false, 1, true, false)
    );
    assert_eq!(
        leads(&registry, child_at, false, Some(&nobody)),
        (false, 2, true, false)
    );
    // Only the caller can say what runs in a shell.
    assert_eq!(
        leads(&registry, shell, true, Some(&nobody)),
        (false, 2, true, false)
    );
    assert_eq!(
        leads(&registry, shell, false, Some(&nobody)),
        (false, 2, false, false)
    );
    assert_eq!(
        leads(&registry, stranger, false, Some(&nobody)),
        (false, 0, false, false)
    );
    assert_eq!(
        leads(&registry, stranger, true, Some(&nobody)),
        (false, 0, true, false)
    );
    // The person gave the child its task, or whether they did can't be read.
    let handed_over = BTreeSet::from([child.agent.id]);
    assert_eq!(
        leads(&registry, shell, true, Some(&handed_over)),
        (false, 1, true, false)
    );
    assert_eq!(leads(&registry, shell, true, None), (false, 2, true, true));
    // One without a mode was the person's, whether or not that can be read.
    let mut own = antigravity(&request, "own");
    let Destination::New(spec) = &mut own.destination else {
        unreachable!()
    };
    spec.permission_mode = None;
    let own = registry
        .submit_agent(&Origin::Child { parent: lead_at }, &own, 1)
        .unwrap();
    let Origin::Child { parent: own_at } = open(&mut registry, &own) else {
        unreachable!()
    };
    for by_person in [Some(&nobody), None] {
        assert_eq!(
            leads(&registry, own_at, false, by_person),
            (false, 1, true, false)
        );
    }

    for kept in [Sandbox::On, Sandbox::Assumed] {
        registry.keep_agent_sandbox(lead.agent.id, kept).unwrap();
        assert_eq!(
            leads(&registry, shell, true, Some(&nobody)),
            (true, 1, true, false)
        );
    }
    // What is kept for the child itself settles it.
    registry
        .keep_agent_sandbox(child.agent.id, Sandbox::Unset)
        .unwrap();
    assert_eq!(leads(&registry, shell, true, None), (false, 1, true, false));
}

/// An older daemon drops what it doesn't know from an agent's record, so the
/// setting comes back from elsewhere. A prompt it can't start with the setting
/// ends instead.
#[test]
fn an_agent_keeps_its_setting_through_an_older_version() {
    let (mut registry, directory, request) = fixture();
    let kept = [
        ("on", Sandbox::On),
        ("assumed", Sandbox::Assumed),
        ("unset", Sandbox::Unset),
    ]
    .map(|(key, sandbox)| {
        let accepted = accept(&mut registry, &Origin::User, &request, key);
        registry
            .keep_agent_sandbox(accepted.agent.id, sandbox)
            .unwrap();
        (accepted, sandbox)
    });
    let bound = accept(&mut registry, &Origin::User, &request, "bound");
    registry
        .keep_agent_sandbox(bound.agent.id, Sandbox::On)
        .unwrap();
    let from_lead = open(&mut registry, &bound);
    let earlier = accept(&mut registry, &Origin::User, &request, "earlier");
    forget(&registry, earlier.agent.id);
    // One that waits is compared with its lead when it starts, unless a person
    // asked for it, whichever provider it has.
    let led = [true, false].map(|within_lead| {
        let mut request = request.clone();
        request.idempotency_key = format!("led-{within_lead}");
        let selection = Selection {
            led: Led {
                sandbox: Some(Sandbox::Unset),
                within_lead: Some(within_lead),
            },
            ..Selection::default()
        };
        registry
            .submit_agent_with_spec(&from_lead, &request, selection, None, 1)
            .unwrap()
    });
    drop(registry);

    let path = directory.path().join("model.sqlite3");
    assert_eq!(schema::downgrade(&path, 71).unwrap(), Some(SCHEMA_VERSION));
    let db = Connection::open(&path).unwrap();
    let columns: i64 = db
        .query_row(
            "SELECT count(*) FROM pragma_table_info('agent_policies') WHERE name IN ('sandbox', 'within_lead')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(columns, 0);
    drop(db);

    let registry = Registry::at(&path).unwrap();
    for (accepted, sandbox) in &kept {
        assert_eq!(
            read(&registry.db, accepted.agent.id).unwrap(),
            Some(*sandbox)
        );
        let run = registry.agent_run(accepted.run.id).unwrap();
        if *sandbox == Sandbox::Unset {
            assert_eq!(run, accepted.run);
        } else {
            assert_eq!(run.state, State::Cancelled);
            // What it asked for stays readable with it.
            assert_eq!(
                run.result.diagnostic,
                Some(format!("{NOT_SENT_BY_OLDER}\n\n{}", request.prompt))
            );
        }
    }
    assert_eq!(
        read(&registry.db, bound.agent.id).unwrap(),
        Some(Sandbox::On)
    );
    assert_eq!(registry.agent_run(bound.run.id).unwrap(), bound.run);
    let [within_lead, by_person] = &led;
    assert_eq!(
        registry.agent_run(within_lead.run.id).unwrap().state,
        State::Cancelled
    );
    assert_eq!(registry.agent_run(by_person.run.id).unwrap(), by_person.run);
    assert_eq!(read(&registry.db, earlier.agent.id).unwrap(), None);
    // The request is again as it was accepted.
    let left: i64 = registry
        .db
        .query_row(
            "SELECT count(*) FROM agent_runs WHERE json_type(request, '$.sandbox') IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(left, 0);
}

/// The schema of cagents 0.2.19.
const EARLIER: u32 = 65;

/// Writes an agent and its prompt as cagents 0.2.19 did: one with a `session`
/// has done its work, and one without waits for its first.
fn accepted_earlier(
    db: &Connection,
    origin: Origin,
    request: &Submit,
    session: Option<HostedSession>,
    closed: bool,
) -> Accepted {
    let mut request = antigravity(request, &uuid::Uuid::new_v4().to_string());
    request.prompt = "Read the fixture".into();
    let Destination::New(spec) = &request.destination else {
        unreachable!()
    };
    let channel: String = db
        .query_row("SELECT id FROM channels", [], |row| row.get(0))
        .unwrap();
    let agent = Agent {
        name: None,
        id: AgentId::new(),
        origin,
        spec: spec.clone(),
        placement: Placement::Channel(channel.parse::<ChannelId>().unwrap()),
        session,
        console: None,
        created_ms: 1,
        closed,
    };
    let worked = agent.session.is_some();
    let run = Run {
        id: RunId::new(),
        agent: agent.id,
        state: if worked {
            State::Succeeded
        } else {
            State::Accepted
        },
        revision: if worked { 3 } else { 1 },
        accepted_ms: 1,
        started_ms: worked.then_some(2),
        finished_ms: worked.then_some(3),
        provider_key: None,
        result: ResultSummary::default(),
    };
    let session = agent
        .session
        .as_ref()
        .map(|session| session.id().to_string());
    db.execute(
        "INSERT INTO agents(id, origin, record, session_id, closed) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            agent.id.to_string(),
            encode(&agent.origin).unwrap(),
            encode(&agent).unwrap(),
            session,
            closed
        ],
    )
    .unwrap();
    db.execute(
        "INSERT INTO agent_runs(id, agent, origin, idempotency_key, request, state, revision, record)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            run.id.to_string(),
            agent.id.to_string(),
            encode(&agent.origin).unwrap(),
            request.idempotency_key,
            encode(&request).unwrap(),
            if worked { "succeeded" } else { "accepted" },
            run.revision,
            encode(&run).unwrap()
        ],
    )
    .unwrap();
    if let (Some(id), Some(source)) = (session, &agent.session) {
        db.execute(
            "INSERT INTO agent_authorities(token, session_id, source) VALUES (?1, ?2, ?3)",
            params![
                uuid::Uuid::new_v4().to_string(),
                id,
                encode(source).unwrap()
            ],
        )
        .unwrap();
        db.execute(
            "INSERT INTO session_lineages(session_id, lineage) VALUES (?1, ?1)",
            [id],
        )
        .unwrap();
    }
    Accepted {
        agent,
        run,
        created: true,
    }
}

/// An Antigravity chat, and what agents started from it name.
fn antigravity_chat(arguments: &[&str]) -> (Option<HostedSession>, Origin) {
    let HostedSession::Chat(mut chat) = source() else {
        unreachable!()
    };
    chat.launch.provider = Provider::Antigravity;
    chat.launch.recipe.program = "agy".into();
    chat.launch.recipe.arguments = arguments.iter().map(|&argument| argument.into()).collect();
    let parent = Lineage(chat.id);
    (Some(HostedSession::Chat(chat)), Origin::Child { parent })
}

/// Everything saved of the agents and their runs that 0.2.19 knows.
fn saved(db: &Connection) -> Vec<String> {
    db.prepare(
        "SELECT json_array(id, origin, record, session_id, closed) FROM agents
         UNION ALL
         SELECT json_array(id, agent, origin, idempotency_key, request, state, revision, record)
             FROM agent_runs
         UNION ALL
         SELECT json_array(agent, directory, interactive, interactive_run) FROM agent_policies
         ORDER BY 1",
    )
    .unwrap()
    .query_map([], |row| row.get(0))
    .unwrap()
    .collect::<rusqlite::Result<Vec<String>>>()
    .unwrap()
}

#[test]
fn agents_of_0_2_19_are_kept_through_the_upgrade_and_back() {
    let (registry, directory, request) = fixture();
    drop(registry);
    let path = directory.path().join("earlier.sqlite3");
    let mut db = Connection::open(&path).unwrap();
    let tx = db.transaction().unwrap();
    migrate_through(&tx, 0, EARLIER).unwrap();
    tx.pragma_update(None, "user_version", EARLIER).unwrap();
    let repository = directory.path().to_str().unwrap();
    tx.execute(
        "UPDATE metadata SET identity = ?1, sequence = 7, next_project_ordinal = 2,
             next_channel_ordinal = 2",
        [uuid::Uuid::new_v4().to_string()],
    )
    .unwrap();
    tx.execute(
        "INSERT INTO projects(repository, name, ordinal, kind) VALUES (?1, 'Fixture', 1, 'folder')",
        [repository],
    )
    .unwrap();
    tx.execute(
        "INSERT INTO channels(id, repository, title, ordinal, title_source)
         VALUES (?1, ?2, 'Fixture', 1, 1)",
        params![ChannelId::new().to_string(), repository],
    )
    .unwrap();

    let add = |origin: &Origin, session, closed| {
        accepted_earlier(&tx, origin.clone(), &request, session, closed)
    };
    let (session, from_lead) = antigravity_chat(&["--sandbox"]);
    let lead = add(&Origin::User, session, false);
    let (session, from_child) = antigravity_chat(&[]);
    let child = add(&from_lead, session, false);
    let waiting = add(&from_child, None, false);
    let (session, from_closed) = antigravity_chat(&["--sandbox"]);
    let closed = add(&Origin::User, session, true);
    let left = add(&from_closed, None, false);
    let from_unknown = Origin::Child {
        parent: Lineage(TerminalId::new()),
    };
    let unknown = add(&from_unknown, None, false);
    let person = add(&Origin::User, None, false);
    let automation = Origin::Automation {
        id: uuid::Uuid::new_v4(),
    };
    let automated = add(&automation, None, false);
    tx.execute(
        "INSERT INTO agent_policies(agent, interactive, interactive_run) VALUES (?1, 1, ?2)",
        [child.agent.id.to_string(), child.run.id.to_string()],
    )
    .unwrap();
    tx.commit().unwrap();
    let before = saved(&db);
    drop(db);
    let all = [
        &lead, &child, &waiting, &closed, &left, &unknown, &person, &automated,
    ];

    let registry = Registry::at(&path).unwrap();
    assert_eq!(saved(&registry.db), before);
    for accepted in all {
        let id = accepted.agent.id;
        assert_eq!(registry.agent_sandbox(id).unwrap(), None);
        assert_eq!(registry.agent_within_lead(id).unwrap(), None);
    }
    // What the next launch of each agent that another started settles it from.
    for (origin, sandboxed, complete) in [
        (&from_lead, true, true),
        (&from_child, true, true),
        (&from_closed, true, true),
        (&from_unknown, false, false),
    ] {
        let Origin::Child { parent } = origin else {
            unreachable!()
        };
        let leads = registry
            .sandbox_leads(*parent, false, Some(&BTreeSet::new()))
            .unwrap();
        let named = leads.sessions.iter().any(|session| match session {
            HostedSession::Chat(chat) => names_sandbox(&chat.launch.recipe.arguments),
            HostedSession::Terminal(_) => false,
        });
        assert_eq!((named, leads.complete), (sandboxed, complete));
    }
    drop(registry);

    // Nothing was settled yet, so 0.2.19 gets back exactly what it saved.
    assert_eq!(
        schema::downgrade(&path, EARLIER).unwrap(),
        Some(SCHEMA_VERSION)
    );
    let db = Connection::open(&path).unwrap();
    assert_eq!(saved(&db), before);
    drop(db);

    let mut registry = Registry::at(&path).unwrap();
    for (accepted, sandbox) in [
        (&child, Sandbox::On),
        (&waiting, Sandbox::On),
        (&unknown, Sandbox::Assumed),
        (&person, Sandbox::Unset),
    ] {
        registry
            .keep_agent_sandbox(accepted.agent.id, sandbox)
            .unwrap();
    }
    drop(registry);
    assert_eq!(
        schema::downgrade(&path, EARLIER).unwrap(),
        Some(SCHEMA_VERSION)
    );
    let db = Connection::open(&path).unwrap();
    let version: u32 = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, EARLIER);
    for accepted in all {
        let state: String = db
            .query_row(
                "SELECT state FROM agent_runs WHERE id = ?1",
                [accepted.run.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        // 0.2.19 starts only what is still accepted.
        let expected = if [waiting.run.id, unknown.run.id].contains(&accepted.run.id) {
            "cancelled"
        } else if accepted.run.state == State::Succeeded {
            "succeeded"
        } else {
            "accepted"
        };
        assert_eq!(state, expected);
    }
    drop(db);

    let registry = Registry::at(&path).unwrap();
    for (accepted, sandbox) in [
        (&lead, None),
        (&child, Some(Sandbox::On)),
        (&waiting, Some(Sandbox::On)),
        (&closed, None),
        (&left, None),
        (&unknown, Some(Sandbox::Assumed)),
        (&person, Some(Sandbox::Unset)),
        (&automated, None),
    ] {
        assert_eq!(registry.agent_sandbox(accepted.agent.id).unwrap(), sandbox);
    }
}

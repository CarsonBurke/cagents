use super::*;

/// The Permission reviewer's file as its last release wrote it.
fn legacy_file(config: &str) -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE config(
             key INTEGER PRIMARY KEY CHECK(key = 0),
             record TEXT NOT NULL
         ) STRICT;
         CREATE TABLE opt_outs(session TEXT PRIMARY KEY) STRICT;
         CREATE TABLE decisions(
             id TEXT PRIMARY KEY,
             session TEXT NOT NULL,
             at_ms INTEGER NOT NULL,
             record TEXT NOT NULL
         ) STRICT;
         CREATE TABLE settled(
             session TEXT NOT NULL,
             request_id TEXT NOT NULL,
             at_ms INTEGER NOT NULL,
             record TEXT NOT NULL,
             PRIMARY KEY(session, request_id)
         ) STRICT;",
    )
    .unwrap();
    db.execute("INSERT INTO config VALUES (0, ?1)", [config])
        .unwrap();
    db
}

fn request(id: &str) -> chat::Request {
    chat::Request {
        kind: chat::RequestKind::Approval,
        id: id.into(),
        title: "Push".into(),
        description: String::new(),
        fields: Vec::new(),
        actions: Vec::new(),
    }
}

#[test]
fn what_the_permission_reviewer_kept_is_carried_over() {
    let (reviewer, retiring) = (AgentId::new(), AgentId::new());
    let db = legacy_file(&format!(
        r#"{{"enabled":true,"provider":"Codex","ttl_ms":1800000,
            "reviewer":{{"agent":"{reviewer}","last_decision_ms":5}},
            "retiring":["{retiring}"],"enabled_generation":3}}"#
    ));
    let (opted_out, answered) = (TerminalId::new(), TerminalId::new());
    db.execute("INSERT INTO opt_outs VALUES (?1)", [opted_out.to_string()])
        .unwrap();
    // A decision as it was stored, before it named the automation.
    let decision = format!(
        r#"{{"id":"{}","session":"{answered}","request_id":"r1","prompt":"Push",
            "outcome":"Approved","action":"Allow once","reason":"The task pushes.",
            "at_ms":7,"reviewer":"{reviewer}","summary":"git push"}}"#,
        uuid::Uuid::new_v4()
    );
    db.execute(
        "INSERT INTO decisions VALUES (?1, ?2, 7, ?3)",
        rusqlite::params![
            uuid::Uuid::new_v4().to_string(),
            answered.to_string(),
            decision
        ],
    )
    .unwrap();
    let now = 10 * SETTLED_RETENTION_MS;
    for (id, at) in [
        ("fresh", now - 1_000),
        ("stale", now - SETTLED_RETENTION_MS),
    ] {
        db.execute(
            "INSERT INTO settled VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![
                answered.to_string(),
                id,
                at as i64,
                serde_json::to_string(&request(id)).unwrap()
            ],
        )
        .unwrap();
    }

    let (legacy, agents) = read_legacy_from(&db, now).unwrap();
    assert!(legacy.enabled, "on before, on after");
    assert_eq!(agents, vec![reviewer, retiring]);
    assert_eq!(legacy.opt_outs, vec![opted_out]);
    assert_eq!(legacy.decisions.len(), 1);
    let decision = &legacy.decisions[0];
    assert_eq!(decision.automation, Some(PERMISSION_REVIEWER_ID));
    assert_eq!(decision.reviewer, Some(reviewer));
    assert_eq!(decision.asked(), "git push");
    // Only what is still remembered stays the person's.
    assert_eq!(
        legacy.settled,
        vec![Settled {
            session: answered,
            request: request("fresh"),
            at_ms: now - 1_000,
        }]
    );
}

#[test]
fn a_reviewer_never_turned_on_stays_off() {
    let (legacy, agents) = read_legacy_from(&legacy_file(r#"{"enabled":false}"#), 0).unwrap();
    assert!(!legacy.enabled);
    assert!(agents.is_empty());
    // A damaged record reads as off too.
    let (legacy, _) = read_legacy_from(&legacy_file("not json"), 0).unwrap();
    assert!(!legacy.enabled);
}

#[test]
fn a_file_that_is_not_the_reviewers_is_not_read() {
    let db = Connection::open_in_memory().unwrap();
    assert!(read_legacy_from(&db, 0).is_err());
}

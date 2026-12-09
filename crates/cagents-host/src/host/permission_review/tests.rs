use super::{
    store::{Config, Store},
    *,
};

fn decision(session: TerminalId, at_ms: u64) -> Decision {
    Decision {
        id: Uuid::new_v4(),
        session,
        request_id: format!("r{at_ms}"),
        prompt: "Run tests".into(),
        outcome: Outcome::Approved,
        action: Some("Allow once".into()),
        reason: "The task runs tests.".into(),
        at_ms,
        reviewer: None,
        summary: String::new(),
    }
}

#[test]
fn the_reviewer_is_off_until_turned_on() {
    let mut store = Store::in_memory();
    assert!(!store.config().unwrap().enabled);
    assert_eq!(store.config().unwrap().provider, Provider::Codex);
    store.update_config(|config| config.enabled = true).unwrap();
    assert!(store.config().unwrap().enabled);
}

#[test]
fn a_reviewer_is_reused_only_while_its_last_decision_is_fresh() {
    let agent = AgentId::new();
    let config = Config {
        ttl_ms: 30 * 60 * 1000,
        reviewer: Some(review::Reviewer {
            agent,
            last_decision_ms: 1_000,
        }),
        ..Config::default()
    };
    assert_eq!(
        config
            .fresh_reviewer(1_000 + config.ttl_ms - 1)
            .map(|r| r.agent),
        Some(agent)
    );
    assert_eq!(config.fresh_reviewer(1_000 + config.ttl_ms), None);
    assert_eq!(Config::default().fresh_reviewer(0), None);
}

#[test]
fn opt_outs_and_decisions_persist() {
    let store = Store::in_memory();
    let session = TerminalId::new();
    let other = TerminalId::new();
    store.set_opted_out(session, true).unwrap();
    store.set_opted_out(session, true).unwrap();
    assert_eq!(store.opt_outs().unwrap(), vec![session]);
    store.set_opted_out(session, false).unwrap();
    assert!(store.opt_outs().unwrap().is_empty());

    for at in 0..5 {
        store.record(&decision(session, at)).unwrap();
    }
    store.record(&decision(other, 10)).unwrap();
    let all = store.history(None, 100).unwrap();
    assert_eq!(all.len(), 6);
    assert_eq!(all[0].session, other, "newest first");
    let one = store.history(Some(session), 2).unwrap();
    assert_eq!(
        one.iter()
            .map(|decision| decision.at_ms)
            .collect::<Vec<_>>(),
        [4, 3]
    );
}

#[test]
fn a_config_written_by_a_later_version_reads_as_off() {
    let mut store = Store::in_memory();
    store.update_config(|config| config.enabled = true).unwrap();
    store.overwrite_config_record("{\"enabled\": true, \"provider\": \"Future\"}");
    assert!(!store.config().unwrap().enabled);
}

#[test]
fn settled_prompts_survive_a_restart_for_a_day() {
    let store = Store::in_memory();
    let session = TerminalId::new();
    let request = chat::Request {
        kind: chat::RequestKind::Approval,
        id: "r1".into(),
        title: "Push".into(),
        description: String::new(),
        fields: Vec::new(),
        actions: Vec::new(),
    };
    let key = (session, "r1".to_string());
    store.settle(&key, &request, 1_000).unwrap();
    // Settling again keeps one entry, at its latest time.
    store.settle(&key, &request, 2_000).unwrap();
    let settled = store.settled(2_000).unwrap();
    assert_eq!(
        settled,
        vec![ledger::Settled {
            key: key.clone(),
            request,
            at_ms: 2_000,
        }]
    );
    assert!(
        store
            .settled(2_000 + ledger::SETTLED_RETENTION_MS)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_config_from_before_retiring_reviewers_still_reads() {
    let store = Store::in_memory();
    let mut record = serde_json::to_value(Config {
        enabled: true,
        ..Config::default()
    })
    .unwrap();
    record.as_object_mut().unwrap().remove("retiring");
    store.overwrite_config_record(&record.to_string());
    let config = store.config().unwrap();
    assert!(config.enabled);
    assert!(config.retiring.is_empty());
}

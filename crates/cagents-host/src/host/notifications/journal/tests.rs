use super::*;

#[test]
fn a_retained_turn_leaves_a_saved_request_unread() {
    let directory = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&directory.path().join("attention.sqlite3")).unwrap();
    let session = TerminalId::new();
    let predecessor = TerminalId::new();
    let mut asks = event(session, &super::super::saved_request_key(Uuid::new_v4()));
    asks.evidence.kind = Kind::Waiting;
    let request = journal.record(asks, false).unwrap().unwrap();
    let finished = journal
        .record(event(predecessor, "finished"), false)
        .unwrap()
        .unwrap();

    let cleared = journal
        .acknowledge_retained_turn(session, Uuid::new_v4(), 1, 1, &[predecessor].into())
        .unwrap()
        .unwrap();
    assert_eq!(
        cleared,
        [(predecessor.to_string(), finished.id.to_string())]
    );
    assert!(journal.list().unwrap().contains(&request));
    // Someone who looks at the chat has still read it.
    journal.acknowledge(request.id).unwrap();
    assert!(!journal.list().unwrap().contains(&request));
}

#[test]
fn a_retained_turn_acknowledgement_does_not_replay_over_its_new_outcome() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let mut journal = Journal::open(&path).unwrap();
    let session = TerminalId::new();
    let predecessor = TerminalId::new();
    let actor = Uuid::new_v4();
    // Commit the predecessor's event without any notification publication.
    let prior = journal
        .record(event(predecessor, "predecessor"), false)
        .unwrap()
        .unwrap();
    let unrelated = journal
        .record(event(TerminalId::new(), "unrelated"), false)
        .unwrap()
        .unwrap();
    let old = journal
        .record(event(session, "prior-turn"), false)
        .unwrap()
        .unwrap();
    let cleared = journal
        .acknowledge_retained_turn(session, actor, 7, 41, &[predecessor].into())
        .unwrap()
        .unwrap();
    assert_eq!(
        cleared
            .into_iter()
            .map(|(_, notice)| notice)
            .collect::<std::collections::BTreeSet<_>>(),
        [prior.id.to_string(), old.id.to_string()].into(),
    );
    let admission = |sequence| Admission {
        retained: Some((actor, sequence)),
        ..Admission::default()
    };
    let current = journal
        .record_admitted(event(session, "current-turn"), false, admission(42))
        .unwrap()
        .unwrap();
    drop(journal);
    let mut journal = Journal::open(&path).unwrap();
    assert!(
        journal
            .acknowledge_retained_turn(session, actor, 7, 41, &Default::default())
            .unwrap()
            .is_none()
    );
    assert!(
        journal
            .record_admitted(event(session, "late-prior-turn"), false, admission(41))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        journal
            .list()
            .unwrap()
            .iter()
            .filter(|notice| !notice.acknowledged)
            .map(|notice| notice.id)
            .collect::<std::collections::BTreeSet<_>>(),
        [unrelated.id, current.id].into(),
    );
}
use crate::{
    agent::Provider,
    model::TerminalId,
    notifications::{Evidence, Kind},
};
use rusqlite::Connection;

#[test]
fn a_damaged_journal_opens_and_takes_new_notices() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let mut journal = Journal::open(&path).unwrap();
    let done = journal
        .record(event(TerminalId::new(), "done"), false)
        .unwrap()
        .unwrap();
    drop(journal);
    crate::host::damaged::tests::with_each_part_damaged(&path, |part, path| {
        let mut journal = Journal::open_or_repair(path)
            .unwrap_or_else(|error| panic!("{part} is damaged: {error}"));
        assert!(
            journal
                .list()
                .unwrap()
                .iter()
                .all(|notice| notice.id == done.id),
            "{part}"
        );
        let next = journal
            .record(event(TerminalId::new(), "next"), false)
            .unwrap()
            .unwrap();
        assert!(
            journal
                .list()
                .unwrap()
                .iter()
                .any(|notice| notice.id == next.id),
            "{part}"
        );
    });
}

#[test]
fn listing_reads_again_after_any_committed_write() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let mut journal = Journal::open(&path).unwrap();
    let session = TerminalId::new();
    let notice = journal
        .record(event(session, "done"), false)
        .unwrap()
        .unwrap();
    assert_eq!(journal.list().unwrap(), std::slice::from_ref(&notice));
    assert_eq!(journal.list().unwrap(), std::slice::from_ref(&notice));

    // Writes through this connection.
    journal.remember_window([session], "primary").unwrap();
    assert_eq!(
        journal.list().unwrap()[0].window.as_deref(),
        Some("primary")
    );
    journal.acknowledge(notice.id).unwrap();
    assert!(journal.list().unwrap()[0].acknowledged);

    // Another connection's commit changes only its data_version.
    let other = Connection::open(&path).unwrap();
    other
        .execute("UPDATE notices SET event = 'unreadable'", [])
        .unwrap();
    assert!(journal.list().is_err());
    other
        .execute(
            "UPDATE notices SET event = ?1",
            [serde_json::to_string(&notice.event).unwrap()],
        )
        .unwrap();
    assert_eq!(journal.list().unwrap()[0].id, notice.id);
}

#[test]
fn a_journal_that_failed_to_open_is_reopened_after_a_bounded_wait() {
    let directory = tempfile::tempdir().unwrap();
    let data = directory.path().join("data");
    // The data directory is not yet usable, as a full disk or a mount that
    // has not appeared leaves it.
    std::fs::write(&data, b"").unwrap();
    let path = data.join("agent-attention.sqlite3");
    let start = Instant::now();
    let mut slot = Reopening::open(Some(path.clone()), start);
    assert!(slot.journal().is_err());
    assert_eq!(slot.retry_at(), Some(start + FIRST_REOPEN));

    assert_eq!(slot.reopen_if_due(start + FIRST_REOPEN), None);
    assert!(slot.journal().is_err());
    let doubled = start + FIRST_REOPEN + FIRST_REOPEN * 2;
    assert_eq!(slot.retry_at(), Some(doubled));

    std::fs::remove_file(&data).unwrap();
    std::fs::create_dir(&data).unwrap();
    assert_eq!(slot.reopen_if_due(doubled - Duration::from_millis(1)), None);
    assert!(slot.journal().is_err(), "a wait is not cut short");
    let recovered = slot.reopen_if_due(doubled).expect("the journal reopens");
    assert!(!recovered.is_empty());
    assert!(slot.journal().unwrap().list().unwrap().is_empty());
    assert_eq!(slot.retry_at(), None);
    assert_eq!(slot.reopen_if_due(doubled + LAST_REOPEN), None);

    let mut waits = Vec::new();
    let blocked = directory.path().join("blocked");
    std::fs::write(&blocked, b"").unwrap();
    let mut never = Reopening::open(Some(blocked.join("journal")), start);
    let mut now = start;
    for _ in 0..10 {
        let next = never.retry_at().unwrap();
        waits.push(next - now);
        now = next;
        never.reopen_if_due(now);
    }
    assert_eq!(
        waits[..3],
        [FIRST_REOPEN, FIRST_REOPEN * 2, FIRST_REOPEN * 4]
    );
    assert_eq!(*waits.last().unwrap(), LAST_REOPEN, "the wait is bounded");

    let mut unplaced = Reopening::open(None, start);
    assert!(unplaced.journal().is_err());
    assert_eq!(
        unplaced.retry_at(),
        None,
        "without a path nothing is retried"
    );
}

#[test]
fn an_incompatible_schema_disables_retries_even_at_shutdown() {
    let directory = tempfile::tempdir().unwrap();
    let data = directory.path().join("data");
    let path = data.join("attention.sqlite3");
    std::fs::write(&data, b"").unwrap();
    let start = Instant::now();
    let mut recovering = Reopening::open(Some(path.clone()), start);
    let due = recovering.retry_at().unwrap();

    std::fs::remove_file(&data).unwrap();
    std::fs::create_dir(&data).unwrap();
    let connection = Connection::open(&path).unwrap();
    connection.pragma_update(None, "user_version", 4).unwrap();

    let mut startup = Reopening::open(Some(path), start);
    assert_eq!(recovering.reopen_if_due(due), None);
    let diagnostic = "Notification journal was created by a newer cagents version";
    for slot in [&mut startup, &mut recovering] {
        assert_eq!(slot.journal().err(), Some(diagnostic));
        assert_eq!(slot.retry_at(), None);
    }

    // If either path tries the file again, it can now open it.
    connection.pragma_update(None, "user_version", 3).unwrap();
    for slot in [&mut startup, &mut recovering] {
        assert_eq!(slot.reopen_if_due(due + LAST_REOPEN), None);
        assert_eq!(slot.journal_for_shutdown().err(), Some(diagnostic));
    }
}

#[test]
fn disabling_previews_clears_retained_text_without_changing_acknowledgement() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("notifications.sqlite3");
    let mut journal = Journal::open(&path).unwrap();
    let mut original = event(TerminalId::new(), "one");
    original.content = Some(crate::notifications::Content {
        conversation: "Private conversation".into(),
        preview: "Private response".into(),
        request: None,
    });
    let notice = journal.record(original, false).unwrap().unwrap();
    journal.delivered(notice.id).unwrap();
    journal.acknowledge(notice.id).unwrap();
    journal.clear_content().unwrap();
    assert_eq!(
        journal
            .group_withdrawals()
            .unwrap()
            .into_iter()
            .collect::<BTreeSet<_>>(),
        [
            notice.id,
            super::super::batching::desktop_id(&notice.event.target)
        ]
        .into()
    );
    drop(journal);
    let mut reopened = Journal::open(&path).unwrap();
    let retained = reopened.list().unwrap();
    assert_eq!(retained[0].id, notice.id);
    assert!(retained[0].acknowledged && retained[0].delivered);
    assert!(retained[0].event.content.is_none());
}

#[test]
fn a_request_keeps_its_kind_when_previews_go() {
    let directory = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&directory.path().join("notifications.sqlite3")).unwrap();
    let mut asked = event(TerminalId::new(), "one");
    asked.evidence.kind = Kind::Waiting;
    asked.content = Some(Content {
        conversation: "Private conversation".into(),
        preview: "Private question".into(),
        request: Some(crate::notifications::RequestType::Question),
    });
    let notice = journal.record(asked, false).unwrap().unwrap();
    journal.clear_content().unwrap();
    let kept = journal.list().unwrap()[0].event.content.clone();
    assert_eq!(
        kept,
        notice.event.content.clone().and_then(Content::unquoted)
    );
    assert_eq!(
        kept.unwrap().request,
        Some(crate::notifications::RequestType::Question)
    );
    let withdrawn = journal.group_withdrawals().unwrap();
    assert!(withdrawn.contains(&notice.id));

    // What says no more than that isn't withdrawn again.
    for id in withdrawn {
        journal.finish_group_withdrawal(id).unwrap();
    }
    journal.clear_content().unwrap();
    assert!(journal.group_withdrawals().unwrap().is_empty());
}

#[test]
fn an_acknowledged_or_evicted_notice_keeps_its_portal_cleanup_after_reopening() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite");
    let mut journal = Journal::open(&path).unwrap();
    let automation = Uuid::new_v4();
    let target = Target::Automation {
        id: automation,
        sequence: 1,
    };
    let notice = journal
        .record(
            Event {
                target: target.clone(),
                source_session: None,
                provider: None,
                directory: None,
                destination: None,
                evidence: Evidence {
                    key: format!("automation:{automation}:lifecycle:1"),
                    kind: Kind::AutomationPaused,
                },
                content: None,
            },
            false,
        )
        .unwrap()
        .unwrap();
    journal.delivered(notice.id).unwrap();
    let mut expected = vec![notice.id, super::super::batching::desktop_id(&target)];
    expected.sort();

    journal.acknowledge(notice.id).unwrap();
    let read_back = |journal: &mut Journal| {
        let mut ids = journal.group_withdrawals().unwrap();
        ids.sort();
        ids
    };
    assert_eq!(read_back(&mut journal), expected);
    for id in &expected {
        journal.finish_group_withdrawal(*id).unwrap();
    }

    // An unrelated admission evicts the old row. The same transaction
    // must remember the portal cleanup even if reconciliation runs later.
    journal
        .0
        .execute(
            "WITH RECURSIVE rows(n) AS (
                    VALUES(1) UNION ALL SELECT n+1 FROM rows WHERE n < ?1-1
                 )
                 INSERT INTO notices(session,id,event,delivered,acknowledged,ordinal)
                 SELECT 'fixture:' || n, 'fixture:' || n, '', 0, 0, n+1 FROM rows",
            [MAX_SESSIONS],
        )
        .unwrap();
    journal
        .0
        .execute(
            "UPDATE notices SET ordinal=0 WHERE session=?1",
            [target.storage_key()],
        )
        .unwrap();
    let newer = Event {
        target: Target::Session(TerminalId::new()),
        source_session: None,
        provider: None,
        directory: None,
        destination: None,
        evidence: Evidence {
            key: "unrelated completion".into(),
            kind: Kind::Succeeded,
        },
        content: None,
    };
    journal.record(newer, false).unwrap().unwrap();
    assert!(journal.automation_notice(automation).unwrap().is_none());
    drop(journal);
    let mut reopened = Journal::open(&path).unwrap();
    assert_eq!(read_back(&mut reopened), expected);
}

#[test]
fn acknowledgement_of_first_question_cannot_swallow_the_next_waiting_request() {
    let directory = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&directory.path().join("notifications.sqlite3")).unwrap();
    let session = TerminalId::new();
    let mut first = event(session, "turn:waiting:1");
    first.evidence.kind = Kind::Waiting;
    let first = journal.record(first, false).unwrap().unwrap();
    let mut second = event(session, "turn:waiting:2");
    second.evidence.kind = Kind::Waiting;
    let second = journal.record(second, false).unwrap().unwrap();
    assert_ne!(first.id, second.id);
    assert!(journal.acknowledge(first.id).unwrap().is_none());
    let notices = journal.list().unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].id, second.id);
    assert!(!notices[0].acknowledged);
}

#[test]
fn settling_a_request_clears_waiting_without_retiring_replay_evidence_or_outcomes() {
    let directory = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&directory.path().join("notifications.sqlite3")).unwrap();
    let session = TerminalId::new();
    let mut waiting = event(session, "turn:waiting:1");
    waiting.evidence.kind = Kind::Waiting;
    let first = journal.record(waiting.clone(), false).unwrap().unwrap();
    let target = Target::Session(session);
    assert_eq!(
        journal.acknowledge_waiting(&target, |_| true).unwrap(),
        Some(first.id)
    );
    assert!(journal.list().unwrap()[0].acknowledged);
    assert!(journal.record(waiting, false).unwrap().is_none());

    let finished = journal
        .record(event(session, "turn:finished"), false)
        .unwrap()
        .unwrap();
    assert_eq!(
        journal.acknowledge_waiting(&target, |_| true).unwrap(),
        None
    );
    assert_eq!(journal.list().unwrap(), [finished]);
}

#[test]
fn an_already_resolved_request_is_acknowledged_when_its_evidence_is_first_committed() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("notifications.sqlite3");
    let mut journal = Journal::open(&path).unwrap();
    let mut waiting = event(TerminalId::new(), "turn:waiting:1");
    waiting.evidence.kind = Kind::Waiting;
    let notice = journal
        .record_admitted(
            waiting.clone(),
            false,
            Admission {
                resolved_waiting: true,
                ..Admission::default()
            },
        )
        .unwrap()
        .unwrap();
    assert!(notice.acknowledged);
    assert!(notice.delivered);
    drop(journal);
    let mut journal = Journal::open(&path).unwrap();
    assert_eq!(journal.list().unwrap(), [notice]);
    assert!(journal.record(waiting, false).unwrap().is_none());
}

#[test]
fn a_superseded_wait_does_not_publish_or_overwrite_newer_attention() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("notifications.sqlite3");
    let mut journal = Journal::open(&path).unwrap();
    let session = TerminalId::new();
    let mut waiting = event(session, "turn:waiting:1");
    waiting.evidence.kind = Kind::Waiting;
    let admission = Admission {
        superseded: true,
        resolved_waiting: true,
        ..Admission::default()
    };
    assert!(
        journal
            .record_admitted(waiting.clone(), false, admission)
            .unwrap()
            .is_none()
    );
    assert!(journal.list().unwrap()[0].acknowledged);
    let newer = journal
        .record(event(session, "next-turn:finished"), false)
        .unwrap()
        .unwrap();
    waiting.evidence.key = "turn:waiting:2".into();
    assert!(
        journal
            .record_admitted(waiting.clone(), false, admission)
            .unwrap()
            .is_none()
    );
    drop(journal);
    let mut journal = Journal::open(&path).unwrap();
    assert!(journal.record(waiting, false).unwrap().is_none());
    assert_eq!(journal.list().unwrap(), [newer]);
}

fn seed_owners(journal: &mut Journal) {
    let tx = journal.0.transaction().unwrap();
    {
        let mut stmt = tx
            .prepare("INSERT INTO owners(session, window, ordinal) VALUES (?1, ?2, ?3)")
            .unwrap();
        for i in 1..MAX_SESSIONS {
            stmt.execute(params![format!("old-{i}"), "other", 10000 + i])
                .unwrap();
        }
    }
    tx.commit().unwrap();
}

fn inbox_event(
    lineage: crate::agent_execution::Lineage,
    session: TerminalId,
    message: crate::model::MessageId,
) -> Event {
    Event {
        content: None,
        target: Target::SessionInbox(lineage),
        source_session: Some(session),
        provider: None,
        directory: None,
        destination: None,
        evidence: Evidence {
            key: message.to_string(),
            kind: Kind::MessageReceived,
        },
    }
}

#[test]
fn a_reply_read_during_its_hold_never_replaces_dismissed_older_attention() {
    use crate::agent_execution::{
        Lineage,
        mailbox::{Message, Party, Receipt, State},
    };
    let directory = tempfile::tempdir().unwrap();
    let mut registry =
        crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    let mut journal = Journal::open(&directory.path().join("attention.sqlite3")).unwrap();
    let lineage = Lineage(TerminalId::new());
    let other = Lineage(TerminalId::new());
    let party = |lineage: Lineage| Party {
        lineage: Some(lineage),
        session: Some(lineage.0),
        title: None,
        device: None,
    };
    let message = |from, to, created_ms| Message {
        id: crate::model::MessageId::new(),
        from,
        to,
        reply_to: None,
        body: "private message".into(),
        wait_until_ms: None,
        state: State::Pending,
        created_ms,
    };
    let older = message(Party::user(), party(lineage), 1000);
    registry.post_message(&older).unwrap();
    let notice = journal
        .record(
            inbox_event(
                lineage,
                lineage.0,
                registry.reconcile_message_attention(50).unwrap()[&lineage],
            ),
            false,
        )
        .unwrap()
        .unwrap();
    journal.acknowledge(notice.id).unwrap();
    let mut ask = message(party(lineage), party(other), 1);
    ask.wait_until_ms = Some(100);
    registry.post_message(&ask).unwrap();
    let mut held = message(party(other), party(lineage), 3);
    held.reply_to = Some(ask.id);
    registry.post_message(&held).unwrap();
    // The real ask path peeks replies and acknowledges a receipt during
    // their hold, independently of the older unread inbox message.
    registry
        .acknowledge_messages(Some(lineage), None, &Receipt { ids: vec![held.id] }, 50)
        .unwrap();
    for now in [50, 100] {
        let head = registry.reconcile_message_attention(now).unwrap()[&lineage];
        assert_eq!(head, older.id);
        assert!(
            journal
                .record(inbox_event(lineage, lineage.0, head), false)
                .unwrap()
                .is_none()
        );
    }
    // Expiring the original ask cannot turn its already-read reply into
    // an arrival either; the eligible head remains durable.
    registry.prune_messages(2).unwrap();
    assert_eq!(
        registry.reconcile_message_attention(200).unwrap()[&lineage],
        older.id
    );
    let current = journal.list().unwrap().pop().unwrap();
    assert_eq!(current.id, notice.id);
    assert!(current.acknowledged && current.delivered);
}

#[test]
fn held_reply_release_does_not_reannounce_a_dismissed_later_arrival() {
    use crate::agent_execution::{
        Lineage,
        mailbox::{Message, Party, Receipt, State},
    };
    let directory = tempfile::tempdir().unwrap();
    let mut registry =
        crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    let mut journal = Journal::open(&directory.path().join("attention.sqlite3")).unwrap();
    let lineage = Lineage(TerminalId::new());
    let other = Lineage(TerminalId::new());
    let party = |lineage: Lineage| Party {
        lineage: Some(lineage),
        session: Some(lineage.0),
        title: None,
        device: None,
    };
    let message = |from, to| Message {
        id: crate::model::MessageId::new(),
        from,
        to,
        reply_to: None,
        body: "private message".into(),
        wait_until_ms: None,
        state: State::Pending,
        created_ms: 1,
    };
    let mut ask = message(party(lineage), party(other));
    ask.wait_until_ms = Some(100);
    registry.post_message(&ask).unwrap();
    let mut held = message(party(other), party(lineage));
    held.reply_to = Some(ask.id);
    registry.post_message(&held).unwrap();
    assert!(
        !registry
            .reconcile_message_attention(50)
            .unwrap()
            .contains_key(&lineage)
    );
    let ordinary = message(Party::user(), party(lineage));
    registry.post_message(&ordinary).unwrap();
    let notice = journal
        .record(
            inbox_event(
                lineage,
                lineage.0,
                registry.reconcile_message_attention(50).unwrap()[&lineage],
            ),
            false,
        )
        .unwrap()
        .unwrap();
    journal.acknowledge(notice.id).unwrap();
    // Dismissing the alert does not acknowledge either message.
    assert!(
        registry
            .pending_message_lineages()
            .unwrap()
            .contains(&lineage)
    );
    registry
        .acknowledge_messages(
            Some(lineage),
            None,
            &Receipt {
                ids: vec![ordinary.id],
            },
            50,
        )
        .unwrap();
    assert!(
        !registry
            .reconcile_message_attention(50)
            .unwrap()
            .contains_key(&lineage)
    );
    assert!(
        journal
            .record(
                inbox_event(
                    lineage,
                    lineage.0,
                    registry.reconcile_message_attention(100).unwrap()[&lineage]
                ),
                false
            )
            .unwrap()
            .is_none()
    );
    let current = journal.list().unwrap().pop().unwrap();
    assert_eq!(current.id, notice.id);
    assert!(current.acknowledged && current.delivered);
}

#[test]
fn inbox_dismissal_survives_restart_and_successor_but_new_arrival_reactivates() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let mut journal = Journal::open(&path).unwrap();
    let session = TerminalId::new();
    let lineage = crate::agent_execution::Lineage(session);
    let message = crate::model::MessageId::new();
    let original = journal
        .record(inbox_event(lineage, session, message), false)
        .unwrap()
        .unwrap();
    journal.acknowledge(original.id).unwrap();
    let lifecycle = journal
        .record(event(session, "finished"), false)
        .unwrap()
        .unwrap();
    drop(journal);
    let mut journal = Journal::open(&path).unwrap();
    let successor = TerminalId::new();
    journal.remember_window([successor], "successor").unwrap();
    assert!(
        journal
            .record(inbox_event(lineage, successor, message), false)
            .unwrap()
            .is_none()
    );
    let inbox = journal
        .list()
        .unwrap()
        .into_iter()
        .find(|notice| notice.event.target == Target::SessionInbox(lineage))
        .unwrap();
    assert_eq!(inbox.id, original.id);
    assert!(inbox.acknowledged && inbox.delivered);
    assert_eq!(inbox.event.source_session(), Some(successor));
    assert_eq!(inbox.window.as_deref(), Some("successor"));
    let next = journal
        .record(
            inbox_event(lineage, successor, crate::model::MessageId::new()),
            false,
        )
        .unwrap()
        .unwrap();
    assert_ne!(next.id, original.id);
    assert!(!next.acknowledged && !next.delivered);
    journal.retire(Target::SessionInbox(lineage)).unwrap();
    assert_eq!(journal.list().unwrap()[0].id, lifecycle.id);
}

/// The courier tells of waiting mail in every pass, and each commit is synced.
#[test]
fn an_arrival_told_again_writes_only_what_changed() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let mut journal = Journal::open(&path).unwrap();
    // SQLite appends every page a commit changes to its log.
    let written = || {
        std::fs::metadata(directory.path().join("attention.sqlite3-wal"))
            .unwrap()
            .len()
    };
    let inbox = |session| {
        let lineage = crate::agent_execution::Lineage(TerminalId::new());
        inbox_event(lineage, session, crate::model::MessageId::new())
    };
    let owner = |journal: &Journal, event: &Event| {
        let key = event.target().storage_key();
        let select = "SELECT window, ordinal FROM owners WHERE session = ?1";
        journal
            .0
            .query_row(select, [key], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .unwrap()
    };
    let sessions = [TerminalId::new(), TerminalId::new()];
    journal.remember_window(sessions, "first").unwrap();
    let events = sessions.map(inbox);
    for event in &events {
        assert!(journal.record(event.clone(), false).unwrap().is_some());
    }
    let notices = journal.list().unwrap();
    let before = written();
    for event in events.iter().cycle().take(6) {
        assert!(journal.record(event.clone(), false).unwrap().is_none());
    }
    assert_eq!(written(), before);
    assert_eq!(journal.list().unwrap(), notices);

    // What did change is saved, and is there after a crash.
    journal.remember_window([sessions[0]], "second").unwrap();
    assert!(journal.record(events[0].clone(), false).unwrap().is_none());
    assert!(written() > before);
    let copy = directory.path().join("copy.sqlite3");
    for end in ["", "-wal"] {
        std::fs::copy(
            directory.path().join(format!("attention.sqlite3{end}")),
            directory.path().join(format!("copy.sqlite3{end}")),
        )
        .unwrap();
    }
    let mut crashed = Journal::open(&copy).unwrap();
    assert_eq!(crashed.list().unwrap(), journal.list().unwrap());
    assert_eq!(owner(&crashed, &events[0]).0, "second");

    // It stays among the recent owners however many come after it.
    seed_owners(&mut journal);
    assert!(journal.record(events[1].clone(), false).unwrap().is_none());
    let (window, ordinal) = owner(&journal, &events[1]);
    assert_eq!(window, "first");
    assert_eq!(ordinal, 10000 + MAX_SESSIONS);
}

#[test]
fn a_window_that_shows_the_same_chat_again_writes_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&directory.path().join("attention.sqlite3")).unwrap();
    let written = || {
        std::fs::metadata(directory.path().join("attention.sqlite3-wal"))
            .unwrap()
            .len()
    };
    let session = TerminalId::new();
    journal.remember_window([session], "window").unwrap();
    let before = written();
    journal.remember_window([session], "window").unwrap();
    assert_eq!(written(), before);
    journal.remember_window([session], "another").unwrap();
    assert!(written() > before);
}

#[test]
fn only_what_has_to_outlast_a_power_cut_waits_for_the_disk() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    let directory = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&directory.path().join("attention.sqlite3")).unwrap();
    let flushed = Arc::new(AtomicUsize::new(0));
    let asked = Arc::clone(&flushed);
    journal.0.authorizer(Some(move |context: AuthContext<'_>| {
        if let AuthAction::Pragma {
            pragma_name: "synchronous",
            pragma_value: Some("FULL"),
        } = context.action
        {
            asked.fetch_add(1, Ordering::Relaxed);
        }
        Authorization::Allow
    }));
    let session = TerminalId::new();

    let notice = journal
        .record(event(session, "turn"), false)
        .unwrap()
        .unwrap();
    assert_eq!(flushed.load(Ordering::Relaxed), 1);
    journal.clear_content().unwrap();
    assert_eq!(flushed.load(Ordering::Relaxed), 2);

    journal.remember_window([session], "window").unwrap();
    journal.delivered(notice.id).unwrap();
    journal.acknowledge(notice.id).unwrap();
    for group in journal.group_withdrawals().unwrap() {
        journal.finish_group_withdrawal(group).unwrap();
    }
    journal
        .acknowledge_retained_turn(session, Uuid::new_v4(), 1, 1, &Default::default())
        .unwrap();
    journal.retire(Target::Session(session)).unwrap();
    assert_eq!(flushed.load(Ordering::Relaxed), 2);
    let synchronous: i64 = journal
        .0
        .pragma_query_value(None, "synchronous", |row| row.get(0))
        .unwrap();
    let normal = 1;
    assert_eq!(synchronous, normal);
}

#[test]
fn failed_notice_write_rolls_back_replay_and_owner_changes() {
    let directory = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&directory.path().join("attention.sqlite3")).unwrap();
    let session = TerminalId::new();
    journal.remember_window([session], "owned").unwrap();
    journal.0.execute_batch("CREATE TRIGGER reject_notice BEFORE INSERT ON notices BEGIN SELECT RAISE(ABORT, 'injected write failure'); END;").unwrap();
    let mut run = event(session, "run");
    run.target = Target::AgentRun(crate::model::RunId::new());
    assert!(journal.record(run.clone(), false).is_err());
    assert_eq!(
        journal
            .0
            .query_row("SELECT count(*) FROM attention_evidence", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
        0
    );
    assert_eq!(
        journal
            .0
            .query_row("SELECT count(*) FROM owners", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
        1
    );
    journal
        .0
        .execute_batch("DROP TRIGGER reject_notice;")
        .unwrap();
    assert!(journal.record(run, false).unwrap().is_some());
}

#[test]
#[cfg(target_os = "linux")]
fn journal_opens_keep_posix_locks() {
    use std::{fs::File, os::fd::AsRawFd, process::Command};

    const VISITOR: &str = "CAGENTS_ATTENTION_JOURNAL_LOCK_TEST_VISITOR";
    let probe = |file: &File, command, kind| {
        // SAFETY: flock consists of integer fields and accepts zero start.
        let mut lock: libc::flock = unsafe { std::mem::zeroed() };
        lock.l_type = kind as libc::c_short;
        lock.l_whence = libc::SEEK_SET as libc::c_short;
        lock.l_len = 1;
        // SAFETY: file and flock remain live for this lock operation.
        let result = unsafe { libc::fcntl(file.as_raw_fd(), command, &mut lock) };
        assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
        i32::from(lock.l_type)
    };
    if let Some(path) = std::env::var_os(VISITOR) {
        let file = File::open(path).unwrap();
        assert_eq!(probe(&file, libc::F_GETLK, libc::F_WRLCK), libc::F_RDLCK);
        println!("journal lock verified");
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let writer = Journal::open(&path).unwrap();
    // SQLite leaves this byte alone. A raw close still clears its lock,
    // which the later SQLite connection cannot silently reacquire.
    let lock_file = File::open(&path).unwrap();
    probe(&lock_file, libc::F_SETLK, libc::F_RDLCK);
    let reader = Journal::open_reader(&path).unwrap();
    let reopened = Journal::open(&path).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "host::notifications::journal::tests::journal_opens_keep_posix_locks",
            "--nocapture",
        ])
        .env(VISITOR, &path)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("journal lock verified"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    drop((reopened, reader, writer, lock_file));
}

#[test]
fn database_uri_preserves_unusual_file_names_and_uri_metacharacters() {
    #[cfg(target_os = "linux")]
    use std::os::unix::ffi::OsStringExt;
    let directory = tempfile::tempdir().unwrap();
    #[cfg(target_os = "linux")]
    let name = std::ffi::OsString::from_vec(b"attention-\xff?#%.sqlite3".to_vec());
    #[cfg(target_os = "macos")] // APFS requires valid UTF-8.
    let name = std::ffi::OsString::from("attention-雪?#%.sqlite3");
    let path = directory.path().join(name);
    let mut journal = Journal::open(&path).unwrap();
    let notice = journal
        .record(event(TerminalId::new(), "uri"), false)
        .unwrap()
        .unwrap();
    drop(journal);
    assert_eq!(Journal::open(&path).unwrap().list().unwrap(), vec![notice]);
    assert!(path.is_file());
    assert!(
        !directory
            .path()
            .join("attention-\u{fffd}?#%.sqlite3")
            .exists()
    );
}

#[test]
fn typed_schema_matches_existing_sqlite_columns_and_durability() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let mut journal = Journal::open(&path).unwrap();
    assert_eq!(
        journal
            .0
            .pragma_query_value(None, "busy_timeout", |row| row.get::<_, i32>(0))
            .unwrap(),
        1000
    );
    assert_eq!(
        journal
            .0
            .pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))
            .unwrap(),
        "wal"
    );
    // Read through the old driver: no format conversion or new ledger.
    let legacy = Connection::open(&path).unwrap();
    for (table, expected) in [
        (
            "notices",
            vec![
                ("session", "TEXT"),
                ("id", "TEXT"),
                ("event", "TEXT"),
                ("delivered", "INTEGER"),
                ("acknowledged", "INTEGER"),
                ("ordinal", "INTEGER"),
            ],
        ),
        (
            "seen",
            vec![
                ("session", "TEXT"),
                ("evidence", "TEXT"),
                ("ordinal", "INTEGER"),
            ],
        ),
        (
            "owners",
            vec![
                ("session", "TEXT"),
                ("window", "TEXT"),
                ("ordinal", "INTEGER"),
            ],
        ),
        ("review_requests_seen", vec![("identity", "TEXT")]),
    ] {
        let actual: Vec<(String, String)> = legacy
            .prepare("SELECT name,type FROM pragma_table_info(?1) ORDER BY cid")
            .unwrap()
            .query_map([table], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            actual,
            expected
                .into_iter()
                .map(|(name, kind)| (name.to_owned(), kind.to_owned()))
                .collect::<Vec<_>>()
        );
    }
    assert_eq!(
        legacy
            .pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))
            .unwrap(),
        3
    );
    let notice = journal
        .record(event(TerminalId::new(), "compatible"), false)
        .unwrap()
        .unwrap();
    assert_eq!(
        legacy
            .query_row("SELECT id FROM notices", [], |row| row.get::<_, String>(0))
            .unwrap(),
        notice.id.to_string()
    );
}

fn event(session: TerminalId, key: &str) -> Event {
    Event {
        content: None,
        target: crate::notifications::Target::Session(session),
        source_session: Some(session),
        provider: Some(Provider::Codex),
        directory: Some("/project".into()),
        destination: None,
        evidence: Evidence {
            key: key.into(),
            kind: Kind::Succeeded,
        },
    }
}

/// A turn told of again, as after a restart, may no longer say why it ended.
#[test]
fn one_turn_a_usage_limit_ended_is_told_once() {
    let directory = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&directory.path().join("attention.sqlite3")).unwrap();
    let mut failed = event(TerminalId::new(), "turn");
    failed.evidence.kind = Kind::Failed;
    let limited = failed
        .clone()
        .with_content(Some(crate::notifications::Content {
            preview: "You've hit your usage limit.".into(),
            ..Default::default()
        }));
    assert!(limited.evidence.out_of_usage());
    let notice = journal.record(limited, false).unwrap().unwrap();
    assert!(notice.event.evidence.out_of_usage());
    assert!(journal.record(failed, false).unwrap().is_none());
    assert!(journal.list().unwrap()[0].event.evidence.out_of_usage());
}

#[test]
fn an_unread_failure_stays_when_overlapping_work_ends_well() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let session = TerminalId::new();
    let outcome = |key: &str, kind| {
        let mut event = event(session, key);
        event.evidence.kind = kind;
        event
    };
    let mut journal = Journal::open(&path).unwrap();
    let failure = journal
        .record(outcome("failed", Kind::Failed), false)
        .unwrap()
        .unwrap();
    drop(journal);

    let mut journal = Journal::open(&path).unwrap();
    for (key, kind) in [
        ("finished", Kind::Succeeded),
        ("cancelled", Kind::Cancelled),
        ("stopped", Kind::Interrupted),
    ] {
        assert!(journal.record(outcome(key, kind), false).unwrap().is_none());
        let [notice] = &journal.list().unwrap()[..] else {
            panic!("{kind:?} added a notice");
        };
        assert_eq!((notice.id, notice.acknowledged), (failure.id, false));
    }

    // Something the reader has to act on, or a second failure, is newer news.
    let waiting = journal
        .record(outcome("question", Kind::Waiting), false)
        .unwrap()
        .unwrap();
    assert_eq!(journal.list().unwrap(), [waiting]);
    let failure = journal
        .record(outcome("failed again", Kind::Failed), false)
        .unwrap()
        .unwrap();

    // Once it's read, or a new turn settles it, the next outcome replaces it.
    journal.acknowledge(failure.id).unwrap();
    let finished = journal
        .record(outcome("finished later", Kind::Succeeded), false)
        .unwrap()
        .unwrap();
    assert_eq!(journal.list().unwrap(), [finished]);
}

#[test]
fn run_attention_survives_source_retirement_and_replay_keeps_dismissal() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let session = TerminalId::new();
    let mut journal = Journal::open(&path).unwrap();
    journal.remember_window([session], "owned").unwrap();
    let mut run = event(session, "accepted-run");
    run.target = Target::AgentRun(crate::model::RunId::from_uuid(session.as_uuid()));
    let notice = journal.record(run.clone(), false).unwrap().unwrap();
    journal
        .record(event(session, "provider-turn"), false)
        .unwrap();
    journal.retire(Target::Session(session)).unwrap();
    assert_eq!(journal.list().unwrap(), vec![notice.clone()]);
    assert_eq!(notice.window.as_deref(), Some("owned"));
    journal.acknowledge(notice.id).unwrap();
    drop(journal);
    let mut journal = Journal::open(&path).unwrap();
    assert!(journal.record(run, false).unwrap().is_none());
    let stored = journal.list().unwrap();
    assert_eq!(stored.len(), 1);
    assert!(stored[0].acknowledged);
    assert_eq!(stored[0].event.target(), notice.event.target());
}

#[test]
fn new_run_owner_uses_owner_recency_even_when_attention_is_infrequent() {
    let directory = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&directory.path().join("attention.sqlite3")).unwrap();
    let session = TerminalId::new();
    seed_owners(&mut journal);
    journal.remember_window([session], "chosen").unwrap();
    let mut run = event(session, "first-attention");
    run.target = Target::AgentRun(crate::model::RunId::new());
    journal.record(run, false).unwrap();
    assert_eq!(journal.list().unwrap()[0].window.as_deref(), Some("chosen"));
}

#[test]
fn review_identity_survives_notice_eviction_restart_and_new_request() {
    use crate::notifications::{Target, review::ReviewRequest};
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let request = ReviewRequest {
        host: "github.com".into(),
        port: None,
        owner: "owner".into(),
        repository: "repo".into(),
        number: 51,
        viewer: "viewer".into(),
        request: "request-one".into(),
    };
    let make = |request: ReviewRequest| Event {
        content: None,
        evidence: Evidence {
            key: request.request.clone(),
            kind: Kind::ReviewRequested,
        },
        target: Target::PullRequest(request),
        source_session: None,
        provider: None,
        directory: None,
        destination: Some(crate::notifications::Destination {
            application: crate::notifications::Application::Ceditor,
            window: "review".into(),
        }),
    };
    let mut journal = Journal::open(&path).unwrap();
    let first = journal
        .record(make(request.clone()), false)
        .unwrap()
        .unwrap();
    journal.acknowledge(first.id).unwrap();
    // Notice payload compaction/removal is independent of this identity.
    journal
        .retire(Target::PullRequest(request.clone()))
        .unwrap();
    drop(journal);
    let mut journal = Journal::open(&path).unwrap();
    // The acknowledgement and both portal identities survived after
    // the notice row was removed and before any desktop withdrawal ran.
    let withdrawals = journal.group_withdrawals_for(&[]).unwrap();
    assert_eq!(
        withdrawals,
        [
            first.id,
            crate::host::notifications::batching::desktop_id(&first.event.target()),
        ]
        .into()
    );
    assert!(
        journal
            .record(make(request.clone()), false)
            .unwrap()
            .is_none()
    );
    let mut renamed = request.clone();
    renamed.repository = "renamed".into();
    assert!(journal.record(make(renamed), false).unwrap().is_none());
    let mut again = request;
    again.request = "request-two".into();
    assert!(journal.record(make(again), false).unwrap().is_some());
}

#[test]
fn version_one_journal_keeps_legacy_attention_and_owner() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let session = TerminalId::new();
    let mut journal = Journal::open(&path).unwrap();
    journal.remember_window([session], "saved").unwrap();
    let notice = journal
        .record(event(session, "old"), true)
        .unwrap()
        .unwrap();
    let legacy = serde_json::json!({"session":session,"provider":Provider::Codex,"directory":"/project","evidence":{"key":"old","kind":"Succeeded"}});
    journal
        .0
        .execute(
            "UPDATE attention_notices SET event = ?1",
            [legacy.to_string()],
        )
        .unwrap();
    journal.0.execute_batch("PRAGMA user_version=1").unwrap();
    drop(journal);
    let mut journal = Journal::open(&path).unwrap();
    assert_eq!(journal.list().unwrap(), vec![notice]);
}

#[test]
fn owner_recency_survives_infrequent_attention() {
    let directory = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&directory.path().join("attention.sqlite3")).unwrap();
    let session = TerminalId::new();
    seed_owners(&mut journal);
    journal.remember_window([session], "chosen").unwrap();
    journal
        .record(event(session, "first-attention"), false)
        .unwrap();
    journal
        .remember_window([TerminalId::new()], "other")
        .unwrap();
    assert_eq!(journal.list().unwrap()[0].window.as_deref(), Some("chosen"));
}

#[test]
fn newer_journal_schema_is_rejected_without_schema_changes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch("PRAGMA user_version=4; CREATE TABLE future(value TEXT);")
        .unwrap();
    drop(connection);
    assert!(matches!(
        Journal::open(&path),
        Err(OpenError::Permanent(message)) if message.contains("newer")
    ));
    let connection = Connection::open(&path).unwrap();
    let version: u32 = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 4);
    let notices: i32 = connection
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name='notices'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(notices, 0);
}

#[test]
fn focus_suppression_and_owner_identity_survive_reconnect_without_resurrection() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let session = TerminalId::new();
    let mut journal = Journal::open(&path).unwrap();
    journal.remember_window([session], "named").unwrap();
    let notice = journal
        .record(event(session, "turn"), true)
        .unwrap()
        .unwrap();
    assert!(notice.delivered);
    assert_eq!(notice.window.as_deref(), Some("named"));
    drop(journal);
    let mut journal = Journal::open(&path).unwrap();
    assert!(
        journal
            .record(event(session, "turn"), false)
            .unwrap()
            .is_none()
    );
    assert_eq!(journal.list().unwrap(), vec![notice]);
    journal.retire(Target::Session(session)).unwrap();
    assert!(journal.list().unwrap().is_empty());
}

#[test]
fn replay_after_restart_never_resurrects_delivered_or_acknowledged_attention() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let session = TerminalId::new();
    let mut journal = Journal::open(&path).unwrap();
    let notice = journal
        .record(event(session, "first"), false)
        .unwrap()
        .unwrap();
    journal.delivered(notice.id).unwrap();
    journal.acknowledge(notice.id).unwrap();
    drop(journal);
    let mut journal = Journal::open(&path).unwrap();
    assert!(
        journal
            .record(event(session, "first"), false)
            .unwrap()
            .is_none()
    );
    assert!(journal.list().unwrap()[0].acknowledged);
    let next = journal
        .record(event(session, "second"), false)
        .unwrap()
        .unwrap();
    assert_ne!(next.id, notice.id);
    assert!(
        journal
            .record(event(session, "first"), false)
            .unwrap()
            .is_none()
    );
    assert_eq!(journal.list().unwrap(), vec![next]);
    journal.retire(Target::Session(session)).unwrap();
    assert!(journal.list().unwrap().is_empty());
}

// Seed through SQLite so the test crosses the real cap with a single
// production admission, without thousands of synchronous journal writes.
fn fill_session_notices(journal: &mut Journal, acknowledged: bool) {
    let template = serde_json::to_string(&event(TerminalId::new(), "fixture")).unwrap();
    journal
            .0
            .execute(
                "WITH RECURSIVE rows(n) AS (
                    VALUES(2) UNION ALL SELECT n+1 FROM rows WHERE n < ?1
                 ), fixture AS (
                    SELECT printf('10000000-0000-0000-0000-%012x', n) AS session,
                           printf('20000000-0000-0000-0000-%012x', n) AS id, n
                    FROM rows
                 )
                 INSERT INTO notices(session,id,event,delivered,acknowledged,ordinal)
                 SELECT session, id, json_set(?2,'$.target.Session',session,'$.source_session',session),
                        1, ?3, n
                 FROM fixture",
                params![MAX_SESSIONS, template, acknowledged],
            )
            .unwrap();
    journal
            .0
            .execute(
                "INSERT INTO seen(session,evidence,ordinal)
                 SELECT session, json_extract(event,'$.evidence'), ordinal FROM notices WHERE ordinal > 1",
                [],
            )
            .unwrap();
}

#[test]
fn predecessor_read_uses_the_same_cutoff_across_every_page() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let mut journal = Journal::open(&path).unwrap();
    let first = TerminalId::from_uuid(Uuid::from_u128(1));
    let replaced = TerminalId::from_uuid(Uuid::from_u128(u128::MAX));
    journal
        .record(event(first, "first"), false)
        .unwrap()
        .unwrap();
    fill_session_notices(&mut journal, false);
    journal
        .record(event(TerminalId::new(), "past the projection"), false)
        .unwrap()
        .unwrap();
    journal
        .record(event(replaced, "before the read"), false)
        .unwrap()
        .unwrap();
    let mut reader = Journal::open_reader(&path).unwrap();
    let through = reader.latest_ordinal().unwrap();
    let sessions = reader
        .0
        .prepare("SELECT session FROM attention_notices")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert!(sessions.len() > MAX_SESSIONS as usize);
    let mut pending = super::super::Pending::default();
    pending.read_predecessors(
        sessions
            .into_iter()
            .map(|session| (session.parse().unwrap(), through)),
    );
    let mut delivery = BTreeMap::new();
    let mut writer = Journal::open(&path).unwrap();
    let mut later = None;
    super::super::apply_predecessor_reads(
        &mut journal,
        &mut pending.predecessor_reads,
        &mut delivery,
        |_, session| {
            assert_ne!(session, replaced);
            if later.is_none() {
                later = writer
                    .record(event(replaced, "after the read"), false)
                    .unwrap();
            }
        },
    )
    .unwrap();
    let later = later.unwrap();
    assert!(pending.predecessor_reads.is_empty());
    assert_eq!(
        journal
            .0
            .prepare("SELECT id FROM attention_notices WHERE acknowledged = 0")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap(),
        vec![later.id.to_string()]
    );
}

#[test]
fn predecessor_read_preserves_newer_acknowledged_replay_evidence() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let mut journal = Journal::open(&path).unwrap();
    let old = TerminalId::new();
    let previous = journal
        .record(event(old, "older unread"), false)
        .unwrap()
        .unwrap();
    fill_session_notices(&mut journal, true);
    let latest = TerminalId::new();
    let latest_notice = journal
        .record(event(latest, "newest"), false)
        .unwrap()
        .unwrap();
    journal.acknowledge(latest_notice.id).unwrap();
    let limit = journal.latest_ordinal().unwrap();
    let ids = journal
        .unread_predecessor_ids(&[(old, limit)].into())
        .unwrap();
    assert_eq!(ids, [(previous.id, old)].into());
    journal.acknowledge_predecessor_ids(&ids).unwrap();
    let evicted: bool = journal
        .0
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM attention_notices WHERE session = ?1)",
            [old.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!evicted);
    let oldest_recent = "10000000-0000-0000-0000-000000000002";
    let replay_retained: bool = journal
        .0
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM attention_evidence WHERE session = ?1)",
            [oldest_recent],
            |row| row.get(0),
        )
        .unwrap();
    assert!(replay_retained);
}

#[test]
fn v3_global_prune_preserves_unread_identity_and_replay_across_rollback() {
    use rusqlite::{Connection, OptionalExtension, params};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let first_session = TerminalId::new();
    let mut first = event(first_session, "initially outside the projection");
    first.content = Some(crate::notifications::Content {
        conversation: "Private conversation".into(),
        preview: "Private response".into(),
        request: None,
    });
    let first_id = Uuid::new_v4();
    crate::secure_file::prepare_private_sqlite_file(&path).unwrap();
    let legacy = Connection::open(&path).unwrap();
    legacy
            .execute_batch(
                "PRAGMA user_version=3;
                 CREATE TABLE notices (
                    session TEXT PRIMARY KEY, id TEXT NOT NULL, event TEXT NOT NULL,
                    delivered INTEGER NOT NULL, acknowledged INTEGER NOT NULL, ordinal INTEGER NOT NULL
                 );
                 CREATE TABLE seen (
                    session TEXT NOT NULL, evidence TEXT NOT NULL, ordinal INTEGER PRIMARY KEY AUTOINCREMENT,
                    UNIQUE(session, evidence)
                 );",
            )
            .unwrap();
    let serialized = serde_json::to_string(&first).unwrap();
    legacy
        .execute(
            "INSERT INTO notices VALUES (?1, ?2, ?3, 1, 0, 1)",
            params![first_session.to_string(), first_id.to_string(), serialized],
        )
        .unwrap();
    legacy
            .execute(
                "WITH RECURSIVE numbers(n) AS (VALUES(2) UNION ALL SELECT n+1 FROM numbers WHERE n <= ?1)
                 INSERT INTO notices
                 SELECT printf('10000000-0000-0000-0000-%012x', n),
                        printf('20000000-0000-0000-0000-%012x', n),
                        json_set(?2, '$.target.Session', printf('10000000-0000-0000-0000-%012x', n),
                                    '$.source_session', printf('10000000-0000-0000-0000-%012x', n)),
                        1, 0, n
                 FROM numbers",
                params![MAX_SESSIONS, serialized],
            )
            .unwrap();
    legacy
            .execute(
                "INSERT INTO seen SELECT session, json_extract(event, '$.evidence'), ordinal FROM notices",
                [],
            )
            .unwrap();
    drop(legacy);
    let second_session: TerminalId = "10000000-0000-0000-0000-000000000002".parse().unwrap();
    let second_id: Uuid = "20000000-0000-0000-0000-000000000002".parse().unwrap();
    let sessions = [(first_session, i64::MAX), (second_session, i64::MAX)].into();
    let ids = [(first_id, first_session), (second_id, second_session)].into();
    let mut reader = Journal::open_reader(&path).unwrap();
    assert_eq!(reader.unread_predecessor_ids(&sessions).unwrap(), ids);
    drop(reader);
    drop(Journal::open(&path).unwrap());

    // Use a separate connection with only the legacy statements, including
    // the projection trim on the first admission after rolling back.
    let mut legacy = Connection::open(&path).unwrap();
    let tx = legacy.transaction().unwrap();
    let projection = |db: &Connection| {
        db.query_row("SELECT count(*) FROM notices", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap()
    };
    assert_eq!(projection(&tx), MAX_SESSIONS);
    let recent = event(TerminalId::new(), "written by the rollback daemon");
    let recent_session = recent.target.storage_key();
    let recent_id = Uuid::new_v4();
    let admission = |session: &str, event: &Event| {
        tx.query_row(
            "INSERT INTO seen(session,evidence) VALUES (?1,?2)
                 ON CONFLICT DO NOTHING RETURNING ordinal",
            params![session, serde_json::to_string(&event.evidence).unwrap()],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .unwrap()
    };
    assert_eq!(admission(&first_session.to_string(), &first), None);
    let ordinal = admission(&recent_session, &recent).unwrap();
    assert!(ordinal > MAX_SESSIONS + 1);
    tx.execute(
        "INSERT INTO notices VALUES (?1, ?2, ?3, 0, 0, ?4)",
        params![
            recent_session,
            recent_id.to_string(),
            serde_json::to_string(&recent).unwrap(),
            ordinal
        ],
    )
    .unwrap();
    let evicted: String = tx
        .query_row(
            "SELECT session FROM notices ORDER BY ordinal DESC LIMIT 1 OFFSET ?1",
            [MAX_SESSIONS],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(evicted, second_session.to_string());
    tx.execute("DELETE FROM notices WHERE session=?1", [&evicted])
        .unwrap();
    tx.execute(
        "DELETE FROM seen WHERE session NOT IN (SELECT session FROM notices)",
        [],
    )
    .unwrap();
    assert_eq!(admission(&evicted, &first), None);
    tx.execute(
        "UPDATE notices SET delivered=1, acknowledged=1 WHERE session=?1",
        [&recent_session],
    )
    .unwrap();
    tx.commit().unwrap();
    assert_eq!(projection(&legacy), MAX_SESSIONS);
    assert_eq!(
            legacy
                .query_row(
                    "SELECT count(*) FROM attention_notices WHERE session IN (?1,?2) AND json_type(event, '$.content') = 'object'",
                    params![first_session.to_string(), second_session.to_string()],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            0
        );
    let withdrawals = |id: Uuid| {
        legacy
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM portal_group_withdrawals WHERE id=?1)",
                [id.to_string()],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
    };
    for (id, session) in &ids {
        assert!(withdrawals(*id));
        assert!(withdrawals(super::super::batching::desktop_id_for_key(
            &session.to_string()
        )));
    }
    let retired = "10000000-0000-0000-0000-000000000003";
    legacy
        .execute("DELETE FROM notices WHERE session=?1", [retired])
        .unwrap();
    legacy
        .execute("DELETE FROM seen WHERE session=?1", [retired])
        .unwrap();
    drop(legacy);

    let mut journal = Journal::open(&path).unwrap();
    assert_eq!(journal.unread_predecessor_ids(&sessions).unwrap(), ids);
    assert!(journal.record(first, false).unwrap().is_none());
    assert!(journal.record(recent, false).unwrap().is_none());
    assert_eq!(
        journal
            .0
            .query_row(
                "SELECT id, acknowledged, delivered FROM attention_notices WHERE session = ?1",
                [recent_session],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, bool>(1)?,
                        row.get::<_, bool>(2)?,
                    ))
                },
            )
            .unwrap(),
        (recent_id.to_string(), true, true)
    );
    assert_eq!(
        journal.acknowledge(first_id).unwrap(),
        Some(first_session.to_string())
    );
    let retired_key = event(retired.parse().unwrap(), "initially outside the projection");
    assert!(journal.record(retired_key, false).unwrap().is_some());
    assert_eq!(projection(&Connection::open(&path).unwrap()), MAX_SESSIONS);
    drop(journal);

    // The older retire path must also work after the notice and its
    // evidence have left v3. It deletes the exact retained-turn key.
    let mut legacy = Connection::open(&path).unwrap();
    let tx = legacy.transaction().unwrap();
    let key = second_session.to_string();
    for table in ["notices", "seen", "owners", "retained_attention_turns"] {
        let deleted = tx
            .execute(&format!("DELETE FROM {table} WHERE session=?1"), [&key])
            .unwrap();
        if table == "notices" {
            assert_eq!(deleted, 0);
        }
    }
    tx.commit().unwrap();
    drop(legacy);
    let mut journal = Journal::open(&path).unwrap();
    assert!(
        journal
            .unread_predecessor_ids(&sessions)
            .unwrap()
            .is_empty()
    );
    let replay = event(second_session, "initially outside the projection");
    assert_ne!(
        journal.record(replay, false).unwrap().unwrap().id,
        second_id
    );
}

#[test]
fn unread_session_survives_snapshot_overflow_and_can_be_read_by_exact_id_after_restart() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let session = TerminalId::new();
    let mut original = event(session, "old completion");
    original.content = Some(crate::notifications::Content {
        conversation: "Private conversation".into(),
        preview: "Private response".into(),
        request: None,
    });
    let mut journal = Journal::open(&path).unwrap();
    let old = journal.record(original.clone(), true).unwrap().unwrap();
    fill_session_notices(&mut journal, false);
    let recent = journal
        .record(event(TerminalId::new(), "new completion"), true)
        .unwrap()
        .unwrap();
    drop(journal);

    let mut journal = Journal::open(&path).unwrap();
    let snapshot = journal.list().unwrap();
    assert_eq!(snapshot.len(), MAX_SESSIONS as usize);
    assert_eq!(snapshot[0], recent);
    assert!(snapshot.iter().all(|notice| notice.id != old.id));
    let mut reader = Journal::open_reader(&path).unwrap();
    let through = reader.latest_ordinal().unwrap();
    let sessions: BTreeMap<_, _> = (1..QUERY_BATCH)
        .map(|n| Uuid::from_u128(n as u128).to_string().parse().unwrap())
        .chain([session])
        .map(|session| (session, through))
        .collect();
    assert_eq!(
        reader.unread_predecessor_ids(&sessions).unwrap(),
        [(old.id, session)].into()
    );
    assert!(journal.record(original.clone(), true).unwrap().is_none());

    let through = reader.latest_ordinal().unwrap();
    let page = reader.unread_session_page(0, through - 1).unwrap();
    assert_eq!(page.len(), MAX_SESSIONS as usize);
    assert_eq!(page[0], (1, session, old.id));
    let after = page.last().unwrap().0;
    assert!(
        reader
            .unread_session_page(after, through - 1)
            .unwrap()
            .is_empty()
    );
    let next = reader.unread_session_page(after, through).unwrap();
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].2, recent.id);

    let mut events = Vec::new();
    reader
        .visit_unread_sessions(&[session], |id, event| events.push((id, event)))
        .unwrap();
    let mut retained = original.clone();
    retained.content = None;
    assert_eq!(events, [(session, retained)]);

    journal.clear_content().unwrap();
    assert_eq!(
        journal.group_withdrawals_for(&[]).unwrap(),
        [
            old.id,
            super::super::batching::desktop_id(&old.event.target)
        ]
        .into()
    );
    assert_eq!(
        journal.acknowledge(old.id).unwrap(),
        Some(session.to_string())
    );
    assert!(reader.unread_predecessor_ids(&sessions).unwrap().is_empty());
    assert!(journal.record(original, true).unwrap().is_none());
}

#[test]
fn unread_session_displaces_read_history_in_snapshot_and_retirement_removes_its_evidence() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let session = TerminalId::new();
    let mut journal = Journal::open(&path).unwrap();
    let old = journal
        .record(event(session, "old"), true)
        .unwrap()
        .unwrap();
    fill_session_notices(&mut journal, true);
    for kind in ["first", "second"] {
        let recent = journal
            .record(event(TerminalId::new(), kind), true)
            .unwrap()
            .unwrap();
        journal.acknowledge(recent.id).unwrap();
    }
    let snapshot = journal.list().unwrap();
    assert_eq!(snapshot.len(), MAX_SESSIONS as usize);
    assert_eq!(snapshot.last(), Some(&old));
    let history: i64 = journal
        .0
        .query_row(
            "SELECT count(*) FROM attention_notices WHERE acknowledged = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(history, MAX_SESSIONS);
    let oldest_history = "10000000-0000-0000-0000-000000000002";
    assert_eq!(
        journal
            .0
            .query_row(
                "SELECT count(*) FROM attention_evidence WHERE session = ?1",
                [oldest_history],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
        0
    );
    assert_eq!(
        journal.acknowledge(old.id).unwrap(),
        Some(session.to_string())
    );
    assert!(
        journal
            .record(event(session, "old"), true)
            .unwrap()
            .is_none()
    );
    let replacement = journal
        .record(event(session, "replacement"), true)
        .unwrap()
        .unwrap();
    journal.retire(Target::Session(session)).unwrap();
    assert!(journal.acknowledge(replacement.id).unwrap().is_none());
    assert_eq!(
        journal
            .0
            .query_row(
                "SELECT count(*) FROM attention_evidence WHERE session = ?1",
                [session.to_string()],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
        0
    );
}

#[test]
fn ledger_and_session_storage_are_bounded() {
    let directory = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&directory.path().join("attention.sqlite3")).unwrap();
    let session = TerminalId::new();
    for number in 0..KEYS_PER_SESSION + 5 {
        journal
            .record(event(session, &number.to_string()), true)
            .unwrap();
    }
    let count: i64 = journal
        .0
        .query_row("SELECT count(*) FROM attention_evidence", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, KEYS_PER_SESSION);
    assert_eq!(journal.list().unwrap().len(), 1);
    assert!(journal.list().unwrap()[0].delivered);
}

#[test]
fn automation_lifecycle_replay_keeps_latest_notice_and_actor_retirement_separate() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("automation.sqlite3");
    let id = Uuid::new_v4();
    let make = |sequence, kind| Event {
        target: Target::Automation { id, sequence },
        source_session: None,
        provider: None,
        directory: None,
        destination: None,
        evidence: Evidence {
            key: format!("automation:{id}:lifecycle:{sequence}"),
            kind,
        },
        content: None,
    };
    let old = make(17, Kind::AutomationPaused);
    let current = make(18, Kind::AutomationBlocked);
    let mut journal = Journal::open(&path).unwrap();
    let first = journal.record(old.clone(), false).unwrap().unwrap();
    journal.acknowledge(first.id).unwrap();
    let second = journal.record(current.clone(), false).unwrap().unwrap();
    assert_ne!(first.id, second.id);
    journal
        .retire(Target::Session(TerminalId::from_uuid(id)))
        .unwrap();
    journal
        .retire(Target::AgentRun(crate::model::RunId::from_uuid(id)))
        .unwrap();
    assert_eq!(
        journal.list().unwrap(),
        vec![second.clone()],
        "actor predecessor retirement cannot own automation history"
    );
    journal.acknowledge(first.id).unwrap();
    assert!(!journal.list().unwrap()[0].acknowledged);
    drop(journal);
    let mut reopened = Journal::open(&path).unwrap();
    assert!(
        reopened.record(old, false).unwrap().is_none(),
        "older durable duplicate cannot restore its earlier target or kind"
    );
    assert_eq!(reopened.list().unwrap(), vec![second.clone()]);
    reopened.acknowledge(second.id).unwrap();
    assert!(reopened.record(current, false).unwrap().is_none());
    let final_notice = reopened.list().unwrap().pop().unwrap();
    assert_eq!(final_notice.id, second.id);
    assert!(final_notice.acknowledged);
}

#[test]
fn merged_worktree_notices_stay_out_of_legacy_v3_projection_for_rollback_safety() {
    use crate::notifications::{MergedWorktree, MergedWorktreeReason};
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention-rollback.sqlite3");
    let mut journal = Journal::open(&path).unwrap();
    let session = TerminalId::new();
    let session_notice = journal
        .record(event(session, "done"), false)
        .unwrap()
        .unwrap();
    let merged_event = Event::merged_worktree(
        MergedWorktree {
            repository: "/repo".into(),
            worktree: "/repo/.worktrees/fix".into(),
            pull_request_repository: "acme/repo".into(),
            number: 42,
            branch: "fix".into(),
            reason: MergedWorktreeReason::Uncommitted,
        },
        "fp-1".into(),
        None,
    );
    let merged_notice = journal.record(merged_event, false).unwrap().unwrap();
    assert_eq!(journal.list().unwrap().len(), 2);
    assert_eq!(
        journal.merged_worktree_targets().unwrap(),
        vec![merged_notice.event.target.clone()]
    );

    // Legacy v3 `notices` projection must hold only the session notice so an
    // older daemon rolling back never encounters unknown `MergedWorktree` variants.
    let legacy_sessions: Vec<String> = {
        let db = Connection::open(&path).unwrap();
        let mut stmt = db.prepare("SELECT session FROM notices").unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    assert_eq!(legacy_sessions, vec![session.to_string()]);

    // Updating (acknowledging) or deleting an unrelated notice must not copy
    // `merged-worktree:%` into `notices`, nor may reopening/refreshing the projection.
    journal.acknowledge(merged_notice.id).unwrap();
    journal.retire(Target::Session(session)).unwrap();
    drop(journal);
    let mut reopened = Journal::open(&path).unwrap();
    assert_eq!(reopened.list().unwrap().len(), 1);
    assert_eq!(reopened.list().unwrap()[0].id, merged_notice.id);
    let legacy_after: i64 = Connection::open(&path)
        .unwrap()
        .query_row("SELECT count(*) FROM notices", [], |row| row.get(0))
        .unwrap();
    assert_eq!(legacy_after, 0);
    let _ = session_notice;
}

#[test]
fn a_merged_worktree_back_in_an_earlier_state_says_so_without_a_new_alert() {
    use crate::notifications::{Content, MergedWorktree, MergedWorktreeReason};
    let directory = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&directory.path().join("attention.sqlite3")).unwrap();
    let found = |reason, key: &str, preview: &str| {
        Event::merged_worktree(
            MergedWorktree {
                repository: "/repo".into(),
                worktree: "/repo/.worktrees/fix".into(),
                pull_request_repository: "acme/repo".into(),
                number: 42,
                branch: "fix".into(),
                reason,
            },
            key.into(),
            Some(Content {
                conversation: "fix".into(),
                preview: preview.into(),
                request: None,
            }),
        )
    };
    let ignored = found(MergedWorktreeReason::Ignored, "ignored", "Ignored files");
    let edited = found(
        MergedWorktreeReason::UncommittedAndIgnored,
        "edited",
        "Uncommitted changes and ignored files",
    );
    journal.record(ignored.clone(), false).unwrap().unwrap();
    let second = journal.record(edited, false).unwrap().unwrap();
    journal.acknowledge(second.id).unwrap();

    assert!(journal.record(ignored.clone(), false).unwrap().is_none());
    let [notice]: [Notice; 1] = journal.list().unwrap().try_into().unwrap();
    assert_eq!(notice.event, ignored);
    assert_eq!(notice.id, second.id);
    assert!(notice.acknowledged);
}

#[test]
fn only_what_was_recorded_lately_is_news() {
    let directory = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&directory.path().join("attention.sqlite3")).unwrap();
    let mut record = |key: &str| {
        let notice = journal
            .record(event(TerminalId::new(), key), false)
            .unwrap()
            .unwrap();
        (notice.id, journal.latest_ordinal().unwrap())
    };
    let (first, oldest) = record("first");
    let (second, old) = record("second");
    let (third, last) = record("third");
    assert!(is_news(third));
    assert_eq!(journal.old_through(0).unwrap(), 0);

    let then = SystemTime::now().duration_since(UNIX_EPOCH).unwrap() - NEWS * 2;
    let hours_ago =
        uuid::Builder::from_unix_timestamp_millis(then.as_millis() as u64, &[7; 10]).into_uuid();
    // What an earlier release recorded doesn't say when.
    let unknown = Uuid::new_v4();
    for (id, was, through) in [(hours_ago, first, oldest), (unknown, second, old)] {
        journal
            .0
            .execute(
                "UPDATE attention_notices SET id = ?1 WHERE id = ?2",
                [id.to_string(), was.to_string()],
            )
            .unwrap();
        assert!(!is_news(id));
        assert_eq!(journal.old_through(0).unwrap(), through);
    }
    assert_eq!(journal.old_through(last).unwrap(), last);
}

#[test]
fn a_reader_goes_on_with_the_journal_that_replaced_the_one_it_read() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let repaired = directory.path().join("repaired.sqlite3");
    let mut reader = Reader::default();
    assert!(reader.at(&path).is_err());
    let damaged = Journal::open(&path).unwrap();
    let opened = reader.at(&path).unwrap();
    assert!(!opened.replaced);
    assert!(!opened.lineage_changed);
    assert_eq!(opened.journal.latest_ordinal().unwrap(), 0);
    drop(damaged);

    let mut journal = Journal::open(&repaired).unwrap();
    journal
        .record(event(TerminalId::new(), "after the repair"), false)
        .unwrap();
    drop(journal);
    // As the broker replaces a damaged one.
    for log in ["attention.sqlite3-wal", "attention.sqlite3-shm"] {
        let _ = std::fs::remove_file(directory.path().join(log));
    }
    std::fs::rename(&repaired, &path).unwrap();
    let opened = reader.at(&path).unwrap();
    assert!(opened.replaced);
    assert!(opened.lineage_changed);
    assert_eq!(opened.journal.latest_ordinal().unwrap(), 1);
    let reopened = reader.at(&path).unwrap();
    assert!(!reopened.replaced);
    assert!(!reopened.lineage_changed);
}

#[test]
fn reader_reset_retains_identity_across_transient_errors_and_repair() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let mut writer = Journal::open(&path).unwrap();
    let first = writer
        .record(event(TerminalId::new(), "before-repair"), false)
        .unwrap()
        .unwrap();
    let first_lineage = writer.lineage().unwrap().unwrap();
    assert_eq!(writer.sequence_watermark().unwrap(), 1);
    // Retiring the newest notice lowers `latest_ordinal` without lowering
    // `sequence_watermark`.
    writer.retire(first.event.target()).unwrap();
    assert_eq!(writer.latest_ordinal().unwrap(), 0);
    assert_eq!(writer.sequence_watermark().unwrap(), 1);
    writer
        .0
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    drop(writer);

    let mut reader = Reader::default();
    let opened = reader.at(&path).unwrap();
    assert!(!opened.replaced);
    assert!(!opened.lineage_changed);
    assert_eq!(
        opened.journal.lineage().unwrap().as_deref(),
        Some(first_lineage.as_str())
    );
    assert_eq!(opened.journal.sequence_watermark().unwrap(), 1);

    // Reopening the same file after a transient read error is not a replacement.
    reader.reset();
    let opened = reader.at(&path).unwrap();
    assert!(!opened.replaced);
    assert!(!opened.lineage_changed);

    // Salvaged repair preserves the journal's lineage across an inode swap.
    {
        let db = Connection::open(&path).unwrap();
        let page: usize = db
            .query_row(
                "SELECT rootpage FROM sqlite_schema WHERE name = 'attention_notices_ordinal'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        drop(db);
        let mut bytes = std::fs::read(&path).unwrap();
        let page_size = usize::from(u16::from_be_bytes([bytes[16], bytes[17]]));
        let offset = (page - 1) * page_size;
        bytes[offset..offset + 512].fill(0xff);
        std::fs::write(&path, &bytes).unwrap();
    }
    crate::damaged_database::note(&path);
    let salvaged = Journal::open_or_repair(&path).unwrap();
    drop(salvaged);
    let opened = reader.at(&path).unwrap();
    assert!(opened.replaced);
    assert!(!opened.lineage_changed);
    assert_eq!(
        opened.journal.lineage().unwrap().as_deref(),
        Some(first_lineage.as_str())
    );
    assert_eq!(opened.journal.sequence_watermark().unwrap(), 1);

    // A transient open error before an unrecoverable rebuild completes must
    // retain both the pre-replace identity and lineage.
    reader.reset();
    std::fs::write(&path, b"corrupt notification journal").unwrap();
    assert!(reader.at(&path).is_err());

    let mut repaired = Journal::open_or_repair(&path).unwrap();
    let opened = reader.at(&path).unwrap();
    assert!(opened.replaced);
    assert!(opened.lineage_changed);
    assert_ne!(
        opened.journal.lineage().unwrap().as_deref(),
        Some(first_lineage.as_str())
    );
    assert_eq!(opened.journal.latest_ordinal().unwrap(), 0);
    assert_eq!(opened.journal.sequence_watermark().unwrap(), 0);

    repaired
        .record(event(TerminalId::new(), "after-repair"), false)
        .unwrap()
        .unwrap();
    let opened = reader.at(&path).unwrap();
    assert!(!opened.replaced);
    assert!(!opened.lineage_changed);
    assert_eq!(opened.journal.latest_ordinal().unwrap(), 1);
    assert_eq!(opened.journal.sequence_watermark().unwrap(), 1);
}

#[test]
fn a_devices_toasts_are_known_after_reopening_until_they_are_gone() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let (gone, left) = (Uuid::new_v4(), Uuid::new_v4());
    let mut journal = Journal::open(&path).unwrap();
    journal.remember_device_toasts([gone, left]).unwrap();
    journal.remember_device_toasts([left]).unwrap();
    journal.forget_device_toast(gone).unwrap();
    drop(journal);
    let journal = Journal::open(&path).unwrap();
    assert_eq!(journal.device_toasts(), Ok(BTreeSet::from([left])));
}

#[test]
fn a_request_still_unread_after_many_turns_is_known_as_told() {
    let directory = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&directory.path().join("attention.sqlite3")).unwrap();
    let session = TerminalId::new();
    let mut asks = event(session, "saved-request:one");
    asks.evidence.kind = Kind::Waiting;
    let asked = journal.record(asks.clone(), false).unwrap().unwrap();
    for turn in 0..KEYS_PER_SESSION {
        journal
            .record(event(session, &format!("turn {turn}")), false)
            .unwrap();
    }
    assert_eq!(journal.list().unwrap()[0].id, asked.id);
    assert_eq!(journal.has_told(&[session], &asks.evidence), Ok(true));
}

#[test]
fn newer_release_notice_variants_are_skipped_and_unknown_fields_are_kept() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let mut journal = Journal::open(&path).unwrap();
    let session = TerminalId::new();
    let mut known = event(session, "known-turn");
    known.content = Some(crate::notifications::Content {
        conversation: "Chat".into(),
        preview: "Secret preview".into(),
        request: None,
    });
    let mut saved = journal.record(known, false).unwrap().unwrap();

    // Simulate a newer release adding an unknown field on the known notice,
    // plus a second notice with a future Target/Kind variant and a preview.
    let future_id = Uuid::new_v4().to_string();
    let future_event = serde_json::json!({
        "target": { "FutureFeature": { "id": "x" } },
        "source_session": null,
        "provider": null,
        "directory": null,
        "destination": null,
        "evidence": { "key": "future:1", "kind": "FutureKind" },
        "content": { "conversation": "Future", "preview": "Hide me" },
        "future_field": "keep-me"
    })
    .to_string();
    journal
        .0
        .execute(
            "UPDATE attention_notices
             SET event = json_set(event, '$.future_field', 'from-0.2.21')
             WHERE id = ?1",
            [saved.id.to_string()],
        )
        .unwrap();
    journal
        .0
        .execute(
            "INSERT INTO attention_notices(session, id, event, delivered, acknowledged, ordinal)
             VALUES ('future:1', ?1, ?2, 0, 0, 999)",
            params![future_id, future_event],
        )
        .unwrap();

    // Listing skips the unknown variant instead of failing all notifications.
    let listed = journal.list().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, saved.id);

    // Clearing previews removes content from both without losing future_field.
    journal.clear_content().unwrap();
    let known_raw: String = journal
        .0
        .query_row(
            "SELECT event FROM attention_notices WHERE id = ?1",
            [saved.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let known_json: serde_json::Value = serde_json::from_str(&known_raw).unwrap();
    assert!(known_json.get("content").is_none());
    assert_eq!(known_json["future_field"], "from-0.2.21");

    let future_raw: String = journal
        .0
        .query_row(
            "SELECT event FROM attention_notices WHERE id = ?1",
            [&future_id],
            |row| row.get(0),
        )
        .unwrap();
    let future_json: serde_json::Value = serde_json::from_str(&future_raw).unwrap();
    assert!(future_json.get("content").is_none());
    assert_eq!(future_json["future_field"], "keep-me");

    // Restating the known notice preserves future_field as well.
    saved.event.content = None;
    saved.event.directory = Some(PathBuf::from("/updated"));
    journal.restate(&saved).unwrap();
    let restated_raw: String = journal
        .0
        .query_row(
            "SELECT event FROM attention_notices WHERE id = ?1",
            [saved.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let restated_json: serde_json::Value = serde_json::from_str(&restated_raw).unwrap();
    assert_eq!(restated_json["directory"], "/updated");
    assert_eq!(restated_json["future_field"], "from-0.2.21");

    // Unreadable future variants on a known session or automation target do not
    // fail acknowledge_waiting() or automation_notice().
    let future_session = TerminalId::new();
    let future_session_event = serde_json::json!({
        "target": { "Session": future_session },
        "source_session": future_session,
        "provider": null,
        "directory": null,
        "destination": null,
        "evidence": { "key": "future:wait", "kind": "FutureWaiting" }
    })
    .to_string();
    journal
        .0
        .execute(
            "INSERT INTO attention_notices(session, id, event, delivered, acknowledged, ordinal)
             VALUES (?1, ?2, ?3, 0, 0, 1000)",
            params![
                future_session.to_string(),
                Uuid::new_v4().to_string(),
                future_session_event,
            ],
        )
        .unwrap();
    assert_eq!(
        journal
            .acknowledge_waiting(&Target::Session(future_session), |_| true)
            .unwrap(),
        None
    );

    let future_automation = Uuid::new_v4();
    let future_automation_event = serde_json::json!({
        "target": { "Automation": { "id": future_automation, "sequence": 1 } },
        "source_session": null,
        "provider": null,
        "directory": null,
        "destination": null,
        "evidence": { "key": "future:auto", "kind": "FutureKind" }
    })
    .to_string();
    journal
        .0
        .execute(
            "INSERT INTO attention_notices(session, id, event, delivered, acknowledged, ordinal)
             VALUES (?1, ?2, ?3, 0, 0, 1001)",
            params![
                format!("automation:{future_automation}"),
                Uuid::new_v4().to_string(),
                future_automation_event,
            ],
        )
        .unwrap();
    assert_eq!(journal.automation_notice(future_automation).unwrap(), None);
}

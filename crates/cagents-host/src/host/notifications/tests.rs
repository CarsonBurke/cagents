use super::*;

fn attention_event(session: TerminalId, key: &str) -> Event {
    Event::session(
        session,
        crate::agent::Provider::Claude,
        "/repo".into(),
        crate::notifications::Evidence {
            key: key.into(),
            kind: crate::notifications::Kind::Succeeded,
        },
    )
}

#[tokio::test]
async fn broker_reopens_on_its_deadline_and_replays_deferred_work() {
    check_broker_recovery(false).await;
}

#[tokio::test]
async fn broker_reapplies_preview_privacy_to_restored_notices() {
    check_broker_recovery(true).await;
}

async fn check_broker_recovery(has_preview: bool) {
    use std::{
        future::{Future, poll_fn},
        pin::pin,
        task::Poll,
    };

    let root = tempfile::tempdir().unwrap();
    let recovered = root.path().join("recovered");
    let data = root.path().join("data");
    let path = data.join("attention.sqlite3");
    let mut earlier = attention_event(TerminalId::new(), "earlier");
    earlier.content = has_preview.then(|| crate::notifications::Content {
        conversation: "Private conversation".into(),
        preview: "Private response".into(),
        request: None,
    });
    let restored = Journal::open(&recovered.join("attention.sqlite3"))
        .unwrap()
        .record(earlier, false)
        .unwrap()
        .unwrap();
    std::fs::write(&data, b"").unwrap();

    let (shared, receiver) = shared();
    let handle = Handle(shared.clone());
    let settings_error = "Fixture settings error";
    let desktop_error = "Fixture desktop unavailable for preview withdrawal";
    let settings = if has_preview {
        Ok(Preferences {
            enabled: false,
            ..Default::default()
        })
    } else {
        Err(settings_error.into())
    };
    let mut broker = pin!(run(
        Arc::downgrade(&shared),
        Weak::new(),
        receiver,
        Default::default(),
        Some(path.clone()),
        || settings,
        async |_, _, _| Err(desktop_error.into()),
    ));
    assert!(futures_util::poll!(broker.as_mut()).is_pending());
    let unavailable = handle.snapshot().diagnostic.unwrap();
    assert_ne!(unavailable, settings_error);

    let deferred = attention_event(TerminalId::new(), "deferred");
    handle.record(deferred.clone());
    let receipt = handle
        .record_committed(attention_event(TerminalId::new(), "producer retries"))
        .unwrap();
    assert!(futures_util::poll!(broker.as_mut()).is_pending());
    assert_eq!(receipt.try_recv().unwrap(), Err(unavailable));
    assert!(handle.snapshot().notices.is_empty());

    std::fs::remove_file(&data).unwrap();
    std::fs::rename(recovered, data).unwrap();
    // Only the broker's own timer can wake it after the directory recovers.
    let snapshot = tokio::time::timeout(
        Duration::from_secs(10),
        poll_fn(|context| {
            assert!(broker.as_mut().poll(context).is_pending());
            let snapshot = handle.snapshot();
            if snapshot.notices.is_empty() {
                Poll::Pending
            } else {
                Poll::Ready(snapshot)
            }
        }),
    )
    .await
    .expect("journal recovery must wake the broker without a producer");
    assert_eq!(snapshot.notices.len(), 2);
    assert_eq!(snapshot.notices[0].event, deferred);
    assert_eq!(snapshot.notices[1].id, restored.id);
    assert_eq!(
        snapshot.diagnostic.as_deref(),
        Some(if has_preview {
            desktop_error
        } else {
            settings_error
        })
    );
    // The ordinary publication path also redacts previews in memory.
    // Inspect the file to prove the reopen ran the durable privacy restore.
    let notices = Journal::committed_notices(&path).unwrap();
    assert!(notices.iter().all(|notice| notice.event.content.is_none()));

    handle.change(|pending| pending.stopped = true);
    assert!(futures_util::poll!(broker.as_mut()).is_ready());
}

/// Runs a broker whose desktop never answers, beside `scenario`.
async fn with_deaf_desktop(scenario: impl AsyncFnOnce(Handle, &std::cell::Cell<usize>)) {
    let root = tempfile::tempdir().unwrap();
    let (shared, receiver) = shared();
    let handle = Handle(shared.clone());
    let attempts = std::cell::Cell::new(0);
    let broker = run(
        Arc::downgrade(&shared),
        Weak::new(),
        receiver,
        Default::default(),
        Some(root.path().join("attention.sqlite3")),
        || Ok(Preferences::default()),
        async |_, _, _| {
            attempts.set(attempts.get() + 1);
            Err("Fixture desktop does not answer".into())
        },
    );
    let scenario = async {
        tokio::time::timeout(Duration::from_secs(20), scenario(handle.clone(), &attempts))
            .await
            .expect("the broker settles each step");
        handle.change(|pending| pending.stopped = true);
    };
    tokio::join!(broker, scenario);
}

/// What a window in use on another computer offers.
fn offered(preferences: Preferences, posted: &[Uuid], declined: &[Uuid]) -> presenters::Offered {
    presenters::Offered {
        window: Uuid::from_u128(7),
        idle: Duration::ZERO,
        preferences: Some(preferences),
        posted: posted.to_vec(),
        declined: declined.to_vec(),
    }
}

async fn until<T>(mut reached: impl FnMut() -> Option<T>) -> T {
    loop {
        if let Some(value) = reached() {
            return value;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_notice_shows_on_the_computer_in_use_and_not_also_here() {
    with_deaf_desktop(async |handle, attempts| {
        let offer = |posted: &[Uuid]| {
            handle
                .present(7, offered(Preferences::default(), posted, &[]))
                .unwrap()
        };
        assert!(offer(&[]).is_empty());
        let asked = attention_event(TerminalId::new(), "asked");
        handle.record(asked.clone());
        let shown = until(|| offer(&[]).pop()).await;
        assert_eq!(shown.event, asked);
        assert_eq!(offer(&[shown.id]).len(), 1);
        assert_eq!(attempts.get(), 0, "this desktop is left alone");
        assert_eq!(handle.snapshot().diagnostic, None);

        // Reading it anywhere takes it off that desktop.
        handle.acknowledge(shown.id);
        until(|| offer(&[shown.id]).is_empty().then_some(())).await;

        // What its own settings leave out comes here, by this one's.
        let quiet = Preferences {
            waiting: false,
            success: false,
            failure: false,
            ..Default::default()
        };
        let offer = || handle.present(7, offered(quiet, &[], &[])).unwrap();
        offer();
        handle.record(attention_event(TerminalId::new(), "unwanted"));
        until(|| (attempts.get() > 0).then_some(())).await;
        assert!(offer().is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_notice_the_other_computer_never_showed_comes_to_this_desktop() {
    with_deaf_desktop(async |handle, attempts| {
        let offer = || {
            handle
                .present(7, offered(Preferences::default(), &[], &[]))
                .unwrap()
        };
        offer();
        handle.record(attention_event(TerminalId::new(), "lost"));
        until(|| offer().pop()).await;
        assert_eq!(attempts.get(), 0);
        handle.forget(7);
        until(|| (attempts.get() > 0).then_some(())).await;
        until(|| handle.snapshot().diagnostic).await;
    })
    .await;
}

#[tokio::test]
async fn a_notice_the_other_computer_declines_comes_here_while_it_shows_the_rest() {
    with_deaf_desktop(async |handle, attempts| {
        let offer = |posted: &[Uuid], declined: &[Uuid]| {
            handle
                .present(7, offered(Preferences::default(), posted, declined))
                .unwrap()
        };
        offer(&[], &[]);
        handle.record(attention_event(TerminalId::new(), "unreadable there"));
        let declined = until(|| offer(&[], &[]).pop()).await;
        assert!(offer(&[], &[declined.id]).is_empty());
        until(|| (attempts.get() > 0).then_some(())).await;
        until(|| handle.snapshot().diagnostic).await;

        // This desktop's trouble holds up nothing on the other.
        handle.record(attention_event(TerminalId::new(), "readable"));
        let shown = until(|| offer(&[], &[]).pop()).await;
        assert_eq!(shown.event.evidence.key, "readable");
        assert_eq!(offer(&[shown.id], &[]), [shown]);
    })
    .await;
}

#[test]
fn a_window_waits_for_the_journal_before_it_learns_what_belongs_on_its_desktop() {
    let (shared, _receiver) = shared();
    shared
        .restored
        .store(false, std::sync::atomic::Ordering::Release);
    let offered = offered(Preferences::default(), &[Uuid::new_v4()], &[]);
    assert!(Handle(shared).present(7, offered).is_none());
}

#[tokio::test]
async fn a_devices_window_hears_that_this_desktop_cannot_show_its_notices() {
    with_deaf_desktop(async |handle, attempts| {
        let answer = handle.show_device_notices(
            7,
            device_notices::Claim {
                device: "build-host".into(),
                window: "device-0123456789abcdef".into(),
                notices: vec![(
                    Uuid::new_v4(),
                    attention_event(TerminalId::new(), "elsewhere"),
                )],
            },
            &[],
        );
        let refusal = until(|| answer.try_recv().ok()).await;
        assert_eq!(refusal, Err("Fixture desktop does not answer".into()));
        assert_eq!(attempts.get(), 1);
        let snapshot = handle.snapshot();
        assert!(
            snapshot.notices.is_empty(),
            "a device's notice is not this computer's"
        );
        assert_eq!(snapshot.diagnostic, None, "nothing of its own was missed");
    })
    .await;
}

#[tokio::test]
async fn broker_rejects_work_requiring_a_permanently_unavailable_journal() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite3");
    let database = rusqlite::Connection::open(&path).unwrap();
    database.pragma_update(None, "user_version", 4).unwrap();
    drop(database);

    let (shared, receiver) = shared();
    let handle = Handle(shared.clone());
    let review = || ReviewUpdate::Observed(VecDeque::new());
    handle.enqueue_review_update(review()).unwrap();
    let receipt = handle
        .commit_retained_turn(
            TerminalId::new(),
            Uuid::new_v4(),
            1,
            1,
            BTreeSet::new(),
            || (),
        )
        .unwrap();
    let mut broker = std::pin::pin!(run(
        Arc::downgrade(&shared),
        Weak::new(),
        receiver,
        Default::default(),
        Some(path),
        || Ok(Preferences::default()),
        async |_, _, _| panic!("journal recovery must not access the desktop"),
    ));
    assert!(futures_util::poll!(broker.as_mut()).is_pending());
    let error = handle.snapshot().diagnostic.unwrap();
    assert!(error.contains("newer cagents version"));
    assert_eq!(receipt.try_recv().unwrap(), Err(error));
    assert_eq!(
        handle.enqueue_review_update(review()),
        Err("Review reconciliation is unavailable".into())
    );
    assert_eq!(shared.review_slots.available_permits(), MAX_REVIEW_UPDATES);

    handle.change(|pending| pending.stopped = true);
    assert!(futures_util::poll!(broker.as_mut()).is_ready());
}

#[test]
fn predecessor_read_uses_committed_ids_and_preserves_a_later_replacement() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite");
    let (handle, mut bridge) = JournalTestBridge::new(&path).unwrap();
    let predecessor = TerminalId::new();
    let replaced_predecessor = TerminalId::new();
    let unrelated = TerminalId::new();
    let receipt = handle
        .record_committed(attention_event(predecessor, "first"))
        .unwrap();
    let previous = bridge
        .commit_next(&Preferences::default(), false)
        .unwrap()
        .unwrap();
    receipt.recv().unwrap().unwrap();
    assert!(handle.snapshot().notices.is_empty());
    let replaced = bridge
        .journal
        .record(attention_event(replaced_predecessor, "earlier"), false)
        .unwrap()
        .unwrap();
    let unrelated = bridge
        .journal
        .record(attention_event(unrelated, "outside"), false)
        .unwrap()
        .unwrap();
    let mut reader = Journal::open_reader(&path).unwrap();
    let through = reader.latest_ordinal().unwrap();
    let mut reads = [(predecessor, through), (replaced_predecessor, through)].into();
    assert_eq!(
        reader.unread_predecessor_ids(&reads).unwrap(),
        [
            (previous.id, predecessor),
            (replaced.id, replaced_predecessor)
        ]
        .into()
    );
    let later = bridge
        .journal
        .record(attention_event(replaced_predecessor, "later"), false)
        .unwrap()
        .unwrap();
    let mut retired = Vec::new();
    apply_predecessor_reads(
        &mut bridge.journal,
        &mut reads,
        &mut BTreeMap::new(),
        |id, _| retired.push(id),
    )
    .unwrap();
    assert_eq!(retired, [previous.id]);
    let visible = bridge.list().unwrap();
    assert!(
        visible
            .iter()
            .find(|notice| notice.id == previous.id)
            .unwrap()
            .acknowledged
    );
    assert!(visible.contains(&unrelated));
    assert!(visible.contains(&later));
}

#[test]
fn retry_after_a_failed_predecessor_write_keeps_its_original_ids() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite");
    let mut journal = Journal::open(&path).unwrap();
    let predecessor = TerminalId::from_uuid(Uuid::from_u128(1));
    let next_page = TerminalId::from_uuid(Uuid::from_u128(u128::MAX));
    let previous = journal
        .record(attention_event(predecessor, "before"), false)
        .unwrap()
        .unwrap();
    let later_page = journal
        .record(attention_event(next_page, "also before"), false)
        .unwrap()
        .unwrap();
    let through = journal.latest_ordinal().unwrap();
    let first_page = (1..=journal::QUERY_BATCH)
        .map(|id| (TerminalId::from_uuid(Uuid::from_u128(id as u128)), through));
    let mut reads: BTreeMap<_, _> = first_page.clone().chain([(next_page, through)]).collect();
    let unrelated = journal
        .record(attention_event(TerminalId::new(), "unrelated"), false)
        .unwrap()
        .unwrap();
    let mut delivery = [
        (previous.event.target(), previous.clone()),
        (later_page.event.target(), later_page.clone()),
        (unrelated.event.target(), unrelated.clone()),
    ]
    .into();
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(&format!(
        "CREATE TRIGGER refuse_ack BEFORE UPDATE OF acknowledged ON notices
             WHEN OLD.id = '{}' BEGIN SELECT raise(ABORT, 'temporarily cannot write'); END;",
        previous.id
    ))
    .unwrap();
    let mut cleared = Vec::new();
    assert!(
        apply_predecessor_reads(&mut journal, &mut reads, &mut delivery, |id, session| {
            cleared.push((id, session));
        })
        .is_err()
    );
    assert_eq!(cleared, [(later_page.id, next_page)]);
    assert_eq!(reads, first_page.collect());
    assert_eq!(
        delivery,
        [(unrelated.event.target(), unrelated.clone())].into()
    );
    db.execute_batch("DROP TRIGGER refuse_ack").unwrap();
    let replacement = journal
        .record(attention_event(predecessor, "after"), false)
        .unwrap()
        .unwrap();
    apply_predecessor_reads(
        &mut journal,
        &mut reads,
        &mut delivery,
        |_, _| unreachable!(),
    )
    .unwrap();
    assert!(reads.is_empty());
    let notices = journal.list().unwrap();
    assert_eq!(notices[0], replacement);
    assert_eq!(notices[1], unrelated);
    assert_eq!(notices[2].id, later_page.id);
    assert!(notices[2].acknowledged);
}

#[test]
fn shutdown_settles_only_the_exact_predecessor_reads_already_accepted() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite");
    let mut journal = Journal::open(&path).unwrap();
    let first = TerminalId::new();
    let second = TerminalId::new();
    let replaced = TerminalId::new();
    let before_first = journal
        .record(attention_event(first, "old:first"), false)
        .unwrap()
        .unwrap();
    let before_second = journal
        .record(attention_event(second, "old:second"), false)
        .unwrap()
        .unwrap();
    journal
        .record(attention_event(replaced, "old:replaced"), false)
        .unwrap()
        .unwrap();
    let through = journal.latest_ordinal().unwrap();
    let later = journal
        .record(attention_event(replaced, "new:replaced"), false)
        .unwrap()
        .unwrap();
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    handle.change(|pending| pending.read_predecessors([(first, through), (replaced, through)]));
    let mut in_flight = take_pending(&shared);
    handle.change(|pending| pending.read_predecessors([(second, through)]));
    shared.pending.lock().unwrap().stopped = true;
    assert!(settle_attention_at_shutdown(
        &Arc::downgrade(&shared),
        &mut journal,
        &mut in_flight,
    ));
    drop(journal);
    let mut journal = Journal::open(&path).unwrap();
    let notices = journal.list().unwrap();
    assert!(notices.contains(&later));
    assert!(
        notices
            .iter()
            .filter(|notice| notice.id == before_first.id || notice.id == before_second.id)
            .all(|notice| notice.acknowledged)
    );
}

#[test]
fn shutdown_settles_every_notice_already_read() {
    let root = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&root.path().join("attention.sqlite")).unwrap();
    let mut notice = |key| {
        journal
            .record(attention_event(TerminalId::new(), key), false)
            .unwrap()
            .unwrap()
            .id
    };
    let (in_batch, queued, unread) = (notice("batch"), notice("queued"), notice("unread"));
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    handle.acknowledge(in_batch);
    let mut batch = take_pending(&shared);
    handle.acknowledge(queued);
    shared.pending.lock().unwrap().stopped = true;
    assert!(settle_attention_at_shutdown(
        &Arc::downgrade(&shared),
        &mut journal,
        &mut batch,
    ));
    let read: BTreeSet<_> = journal
        .list()
        .unwrap()
        .into_iter()
        .filter(|notice| notice.acknowledged)
        .map(|notice| notice.id)
        .collect();
    assert_eq!(read, BTreeSet::from([in_batch, queued]));
    assert_eq!(journal.list().unwrap().len(), 3, "{unread} stays unread");
}

#[tokio::test]
async fn a_read_the_journal_refused_is_written_on_the_next_pass() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite3");
    let id = Journal::open(&path)
        .unwrap()
        .record(attention_event(TerminalId::new(), "read"), false)
        .unwrap()
        .unwrap()
        .id;
    let (shared, receiver) = shared();
    let handle = Handle(shared.clone());
    let mut broker = std::pin::pin!(run(
        Arc::downgrade(&shared),
        Weak::new(),
        receiver,
        Default::default(),
        Some(path.clone()),
        || Ok(Preferences {
            enabled: false,
            ..Default::default()
        }),
        async |_, _, _| Err("Fixture desktop does not answer".into()),
    ));
    let acknowledged = || {
        let snapshot = handle.snapshot();
        let read = snapshot.notices.iter().find(|notice| notice.id == id);
        read.expect("the notice stays listed").acknowledged
    };
    assert!(futures_util::poll!(broker.as_mut()).is_pending());

    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER refuse_ack BEFORE UPDATE OF acknowledged ON notices
             BEGIN SELECT raise(ABORT, 'temporarily cannot write'); END;",
    )
    .unwrap();
    handle.acknowledge(id);
    assert!(futures_util::poll!(broker.as_mut()).is_pending());
    assert!(!acknowledged());

    db.execute_batch("DROP TRIGGER refuse_ack").unwrap();
    // Any wake retries it, so this does not wait for the broker's own timer.
    handle.record(attention_event(TerminalId::new(), "later"));
    assert!(futures_util::poll!(broker.as_mut()).is_pending());
    assert!(acknowledged());
}

#[test]
fn review_admission_counts_detached_and_deferred_updates() {
    use crate::notifications::review::{Census, MonitorUpdate};
    use review_monitor::tests::{point, repo};

    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    let census = |revision| {
        MonitorUpdate::Completed(Census {
            repository: repo(None),
            start: point(revision, 100),
            viewer: "alice".into(),
            current: BTreeMap::new(),
        })
    };
    let limit = MAX_REVIEW_UPDATES as u64;
    for revision in 1..=limit / 2 {
        handle.observe_review_monitor(census(revision)).unwrap();
    }
    let in_flight = take_pending(&shared);
    for revision in limit / 2 + 1..=limit {
        handle.observe_review_monitor(census(revision)).unwrap();
    }
    assert!(handle.observe_review_monitor(census(limit + 1)).is_err());

    let mut pending = in_flight.deferred().followed_by(take_pending(&shared));
    assert!(handle.observe_review_monitor(census(limit + 1)).is_err());
    assert_eq!(
        pending
            .review_updates
            .iter()
            .map(|queued| match &queued.update {
                ReviewUpdate::Monitor(MonitorUpdate::Completed(census)) => census.start.revision,
                _ => panic!("expected an admitted census"),
            })
            .collect::<Vec<_>>(),
        (1..=limit).collect::<Vec<_>>()
    );

    pending.review_updates.pop_front();
    handle.observe_review_monitor(census(limit + 1)).unwrap();
    pending = pending.followed_by(take_pending(&shared));
    assert_eq!(pending.review_updates.len(), MAX_REVIEW_UPDATES);
    assert!(matches!(
        &pending.review_updates.back().unwrap().update,
        ReviewUpdate::Monitor(MonitorUpdate::Completed(census))
            if census.start.revision == limit + 1
    ));
}

#[test]
fn a_failed_accepted_census_retries_in_order_without_a_live_sender() {
    exercise_accepted_review_retry(false);
}

#[test]
fn shutdown_retries_a_detached_census_before_newer_shared_review_work() {
    exercise_accepted_review_retry(true);
}

fn exercise_accepted_review_retry(shutdown: bool) {
    use crate::notifications::review::{Census, MonitorUpdate, ObservedRequests};
    use review_monitor::tests::{observed, point, repo};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite");
    let mut journal = Journal::open(&path).unwrap();
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER interrupt_review_census BEFORE INSERT ON review_censuses
                 BEGIN SELECT RAISE(ABORT, 'temporary census write failure'); END;",
        )
        .unwrap();

    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    let repository = repo(None);
    let seconds = review_clock() as u64;
    let legacy = |key, number| {
        let request = observed(&repository, "alice", key, number, point(1, seconds));
        ObservedRequests {
            destination: request.destination,
            requests: request
                .requests
                .into_iter()
                .map(|entry| entry.request)
                .collect(),
        }
    };
    handle.observe_review_requests(legacy("before", 1)).unwrap();
    handle
        .observe_review_monitor(MonitorUpdate::Completed(Census {
            repository: repository.clone(),
            start: point(1, seconds),
            viewer: "alice".into(),
            current: BTreeMap::new(),
        }))
        .unwrap();
    if !shutdown {
        handle.observe_review_requests(legacy("after", 2)).unwrap();
    }
    let mut pending = take_pending(&shared);
    let handle = if shutdown {
        Some(handle)
    } else {
        drop(handle);
        None
    };

    let mut monitor = ReviewMonitor::default();
    let mut snapshot = Snapshot::default();
    let mut withdrawals = Withdrawals::default();
    let failed = apply_review_updates(
        &mut monitor,
        &mut journal,
        &mut snapshot,
        &mut withdrawals,
        &mut pending.review_updates,
        ReviewDelivery {
            pending: &mut BTreeMap::new(),
            schedule: &mut batching::Schedule::default(),
            presence: &BTreeMap::new(),
            policy: &Preferences::default(),
            handover: &presenters::Handover::default(),
        },
    );
    assert!(
        failed
            .unwrap_err()
            .contains("temporary census write failure")
    );
    assert_eq!(pending.review_updates.len(), if shutdown { 1 } else { 2 });
    let before = journal.list().unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].event.evidence.key, "before");
    assert!(!before[0].acknowledged);

    connection
        .execute_batch("DROP TRIGGER interrupt_review_census")
        .unwrap();
    if let Some(handle) = handle {
        let session = TerminalId::new();
        let prior_turn = journal
            .record(attention_event(session, "prior turn"), false)
            .unwrap()
            .unwrap();
        handle.observe_review_requests(legacy("after", 2)).unwrap();
        handle.session_started_turn(session, BTreeSet::new());
        handle.change(|pending| pending.stopped = true);
        drop(handle);
        assert!(settle_attention_at_shutdown(
            &Arc::downgrade(&shared),
            &mut journal,
            &mut pending,
        ));
        assert!(shared.pending.lock().unwrap().review_updates.is_empty());
        drop(journal);
        journal = Journal::open(&path).unwrap();
        assert!(journal.list().unwrap().iter().any(|notice| {
            notice.event.evidence.key == "after" && notice.delivered && !notice.acknowledged
        }));
        assert!(
            journal
                .list()
                .unwrap()
                .iter()
                .any(|notice| notice.id == prior_turn.id && notice.acknowledged)
        );
    } else {
        drop(shared);
        apply_review_updates(
            &mut monitor,
            &mut journal,
            &mut snapshot,
            &mut withdrawals,
            &mut pending.review_updates,
            ReviewDelivery {
                pending: &mut BTreeMap::new(),
                schedule: &mut batching::Schedule::default(),
                presence: &BTreeMap::new(),
                policy: &Preferences::default(),
                handover: &presenters::Handover::default(),
            },
        )
        .unwrap();
        assert!(withdrawals.contains(&batching::desktop_id(&before[0].event.target)));
    }
    assert!(pending.review_updates.is_empty());
    assert!(journal.group_withdrawals().unwrap().contains(&before[0].id));
    assert_eq!(
        journal
            .list()
            .unwrap()
            .into_iter()
            .filter(|notice| matches!(notice.event.target, Target::PullRequest(_)))
            .map(|notice| (notice.event.evidence.key, notice.acknowledged))
            .collect::<BTreeMap<_, _>>(),
        BTreeMap::from([("after".into(), false), ("before".into(), true)])
    );
}

#[test]
fn a_pending_review_census_blocks_only_its_missing_requests_from_portal_delivery() {
    use crate::notifications::review::{Census, MonitorUpdate};
    use review_monitor::tests::{observed, point, repo};

    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    let repository = repo(None);
    let start = point(1, review_clock() as u64);
    let make = |repository, viewer, key, number| {
        let (event, _) = observed(repository, viewer, key, number, start.clone())
            .events()
            .next()
            .unwrap();
        Notice {
            id: Uuid::new_v4(),
            event,
            delivered: false,
            acknowledged: false,
            window: None,
        }
    };
    let missing = make(&repository, "alice", "missing", 1);
    let current = make(&repository, "alice", "current", 2);
    let other_viewer = make(&repository, "bob", "missing", 1);
    let other_repository = make(&repo(Some(1234)), "alice", "missing", 1);
    handle
        .observe_review_monitor(MonitorUpdate::Completed(Census {
            repository,
            start,
            viewer: "alice".into(),
            current: [(2, "current".into())].into(),
        }))
        .unwrap();

    let shared = Arc::downgrade(&shared);
    for notice in [&current, &other_viewer, &other_repository] {
        assert!(!shared_review_census_pending(&shared, &notice.event.target));
    }
    assert!(shared_review_census_pending(&shared, &missing.event.target));
    let detached = take_pending(&handle.0);
    assert!(!shared_review_census_pending(
        &shared,
        &missing.event.target
    ));

    let now = Instant::now();
    let mut schedule = batching::Schedule::default();
    schedule.update(missing.event.target(), Kind::ReviewRequested, now);
    let mut delivery = BTreeMap::from([(missing.event.target(), missing)]);
    assert_eq!(
        delivery_deadline(&delivery, &schedule, &detached.review_updates, |_| Some(
            now
        )),
        None
    );

    for notice in [&current, &other_viewer, &other_repository] {
        schedule.update(
            notice.event.target(),
            Kind::ReviewRequested,
            now + Duration::from_secs(1),
        );
        delivery.insert(notice.event.target(), notice.clone());
    }
    assert_eq!(
        delivery_deadline(&delivery, &schedule, &detached.review_updates, |_| Some(
            now
        )),
        Some(now + Duration::from_millis(1600)),
    );
    let eligible = delivery_batch(
        &delivery,
        &schedule,
        &Withdrawals::default(),
        &detached.review_updates,
        now + Duration::from_secs(2),
        |_| true,
    )
    .into_iter()
    .map(|notice| notice.id)
    .collect::<BTreeSet<_>>();
    assert_eq!(
        eligible,
        [current.id, other_viewer.id, other_repository.id].into()
    );
}

#[test]
fn an_old_client_positive_after_an_accepted_census_survives_its_replay() {
    use crate::notifications::review::{Census, MonitorUpdate, ObservedRequests};
    use review_monitor::tests::{observed, point, repo};
    let directory = tempfile::tempdir().unwrap();
    let (handle, mut bridge) =
        JournalTestBridge::new(&directory.path().join("attention.sqlite")).unwrap();
    let repository = repo(None);
    let seconds = review_clock() as u64;
    for (number, key) in [(1, "before"), (2, "after")] {
        let stamped = observed(&repository, "alice", key, number, point(1, seconds));
        handle
            .observe_review_requests(ObservedRequests {
                destination: stamped.destination,
                requests: stamped
                    .requests
                    .into_iter()
                    .map(|entry| entry.request)
                    .collect(),
            })
            .unwrap();
        handle
            .observe_review_monitor(MonitorUpdate::Completed(Census {
                repository: repository.clone(),
                start: point(1, seconds),
                viewer: "alice".into(),
                current: BTreeMap::new(),
            }))
            .unwrap();
    }
    let mut pending = take_pending(&handle.0);
    apply_review_updates(
        &mut ReviewMonitor::default(),
        &mut bridge.journal,
        &mut Snapshot::default(),
        &mut Withdrawals::default(),
        &mut pending.review_updates,
        ReviewDelivery {
            pending: &mut BTreeMap::new(),
            schedule: &mut batching::Schedule::default(),
            presence: &BTreeMap::new(),
            policy: &Preferences::default(),
            handover: &presenters::Handover::default(),
        },
    )
    .unwrap();
    let exact = bridge
        .journal
        .list()
        .unwrap()
        .into_iter()
        .map(|notice| (notice.event.evidence.key, notice.acknowledged))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        exact,
        BTreeMap::from([("after".into(), false), ("before".into(), true)])
    );
}

#[test]
fn predecessor_read_keeps_withdrawals_when_new_attention_replaces_the_row() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite");
    let mut journal = Journal::open(&path).unwrap();
    let earlier_owner = TerminalId::new();
    let before = journal
        .record(attention_event(earlier_owner, "before"), false)
        .unwrap()
        .unwrap();
    let through = journal.latest_ordinal().unwrap();
    let mut reads = [(earlier_owner, through)].into();
    apply_predecessor_reads(&mut journal, &mut reads, &mut BTreeMap::new(), |_, _| {}).unwrap();
    let replacement = journal
        .record(attention_event(earlier_owner, "later"), false)
        .unwrap()
        .unwrap();
    drop(journal);
    let mut journal = Journal::open(&path).unwrap();
    assert!(journal.list().unwrap().contains(&replacement));
    let withdrawals = journal.group_withdrawals_for(&[]).unwrap();
    assert!(withdrawals.contains(&before.id));
    assert!(withdrawals.contains(&batching::desktop_id(&before.event.target())));
}

#[test]
fn an_explicit_attention_read_sees_committed_notice_ids_before_publication() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite");
    let mut journal = Journal::open(&path).unwrap();
    let session = TerminalId::new();
    let mut published = Snapshot::default();
    let old = journal
        .record(attention_event(session, "old"), false)
        .unwrap()
        .unwrap();
    published.notices.push(old.clone());
    let current = journal
        .record(attention_event(session, "new"), false)
        .unwrap()
        .unwrap();

    combine_committed_notices(&mut published, Journal::committed_notices(&path).unwrap());

    assert_eq!(published.notices, [current]);
    assert!(published.notices.iter().all(|notice| notice.id != old.id));
}

#[test]
fn queued_review_observation_is_cleared_by_the_same_batch_and_delayed_earlier_evidence_is_refused()
{
    use crate::notifications::review::{Census, MonitorUpdate};
    use review_monitor::tests::{observed, point, repo};
    let directory = tempfile::tempdir().unwrap();
    let (handle, mut bridge) =
        JournalTestBridge::new(&directory.path().join("attention.sqlite")).unwrap();
    let repository = repo(None);
    let seconds = review_clock() as u64;
    handle
        .observe_review_monitor(MonitorUpdate::Observations(observed(
            &repository,
            "alice",
            "queued",
            1,
            point(1, seconds),
        )))
        .unwrap();
    handle
        .observe_review_monitor(MonitorUpdate::Completed(Census {
            repository: repository.clone(),
            start: point(1, seconds),
            viewer: "alice".into(),
            current: BTreeMap::new(),
        }))
        .unwrap();
    handle
        .observe_review_monitor(MonitorUpdate::Observations(observed(
            &repository,
            "alice",
            "delayed",
            2,
            point(1, seconds),
        )))
        .unwrap();
    handle
        .observe_review_monitor(MonitorUpdate::Observations(observed(
            &repository,
            "alice",
            "fresh",
            3,
            point(2, seconds),
        )))
        .unwrap();
    let mut pending = take_pending(&handle.0);
    let mut delivery = BTreeMap::new();
    apply_review_updates(
        &mut ReviewMonitor::default(),
        &mut bridge.journal,
        &mut Snapshot::default(),
        &mut Withdrawals::default(),
        &mut pending.review_updates,
        ReviewDelivery {
            pending: &mut delivery,
            schedule: &mut batching::Schedule::default(),
            presence: &BTreeMap::new(),
            policy: &Preferences::default(),
            handover: &presenters::Handover::default(),
        },
    )
    .unwrap();
    let exact = bridge
        .journal
        .list()
        .unwrap()
        .into_iter()
        .map(|notice| (notice.event.evidence.key, notice.acknowledged))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        exact,
        BTreeMap::from([("fresh".into(), false), ("queued".into(), true)])
    );
    assert_eq!(
        delivery
            .into_values()
            .map(|notice| notice.event.evidence.key)
            .collect::<Vec<_>>(),
        ["fresh"]
    );
}

#[test]
fn work_deferred_for_an_unavailable_journal_keeps_its_order_with_later_work() {
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    let (retired, replaced, kept) = (TerminalId::new(), TerminalId::new(), TerminalId::new());
    let acknowledged = Uuid::new_v4();
    handle.record(attention_event(retired, "before-retirement"));
    handle.record(attention_event(replaced, "older"));
    handle.record(attention_event(kept, "kept"));
    handle.acknowledge(acknowledged);
    handle.presence(1, Some(Presence::default()));
    let receipt = handle
        .record_committed(attention_event(kept, "receipt"))
        .unwrap();
    let test = handle.test();
    let mut first = take_pending(&shared);
    // As the broker does while its journal is unavailable.
    for (_, receipt) in first.committed_events.drain(..) {
        receipt.finish(Err("journal unavailable".into()));
    }
    answer_tests(&first.tests, &TestOutcome::Unavailable("portal".into()));
    first.actions.push_back((Uuid::new_v4(), None));
    let deferred = first.deferred();
    assert_eq!(
        receipt.try_recv().unwrap(),
        Err("journal unavailable".into())
    );
    assert!(test.try_recv().is_ok());
    assert!(deferred.actions.is_empty() && deferred.tests.is_empty());

    handle.retire(retired);
    handle.record(attention_event(replaced, "newer"));
    let merged = deferred.followed_by(take_pending(&shared));
    // A deferred retirement still precedes a later worker's event.
    handle.record(attention_event(retired, "after-retirement"));
    let merged = merged.deferred().followed_by(take_pending(&shared));
    let keys = merged
        .events
        .values()
        .map(|event| event.evidence.key.as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(keys, BTreeSet::from(["kept", "newer", "after-retirement"]));
    assert!(merged.retired.contains(&Target::Session(retired)));
    assert!(merged.acknowledged.contains(&acknowledged));
    assert!(merged.presence_changed);
}

#[test]
fn helper_commit_queue_refuses_overflow_without_coalescing_accepted_events() {
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    let event = attention_event(TerminalId::new(), "one-target");
    let receipts = (0..MAX_PENDING)
        .map(|_| handle.record_committed(event.clone()).unwrap())
        .collect::<Vec<_>>();
    assert!(handle.record_committed(event).unwrap_err().contains("full"));
    assert_eq!(
        shared.pending.lock().unwrap().committed_events.len(),
        MAX_PENDING
    );
    assert!(receipts.iter().all(|receipt| matches!(
        receipt.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    )));
    drop(take_pending(&shared));
    for receipt in receipts {
        assert!(
            receipt
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .is_err()
        );
    }
}

#[test]
fn an_automation_toast_is_withdrawn_again_after_acknowledgement_survives_restart() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("automation.sqlite3");
    let automation = Uuid::new_v4();
    let target = Target::Automation {
        id: automation,
        sequence: 4,
    };
    let resolved = |id, sequence| Ok(id == automation && sequence <= 4);
    let event = Event {
        target: target.clone(),
        source_session: None,
        provider: None,
        directory: None,
        destination: None,
        evidence: crate::notifications::Evidence {
            key: format!("automation:{automation}:lifecycle:4"),
            kind: crate::notifications::Kind::AutomationPaused,
        },
        content: None,
    };
    let mut journal = Journal::open(&path).unwrap();
    let notice = journal.record(event, false).unwrap().unwrap();
    journal.delivered(notice.id).unwrap();
    let mut snapshot = Snapshot {
        notices: journal.list().unwrap(),
        ..Snapshot::default()
    };
    let mut withdrawals = Withdrawals::default();
    reconcile_automation_attention(
        &mut journal,
        &mut snapshot,
        &mut withdrawals,
        false,
        resolved,
    )
    .unwrap();
    let desktop = batching::desktop_id(&target);
    assert!(withdrawals.contains(&desktop));

    // Lose the process-local queue after SQLite committed the acknowledgement.
    drop(journal);
    let mut journal = Journal::open(&path).unwrap();
    snapshot.notices = journal.list().unwrap();
    assert!(snapshot.notices[0].acknowledged);
    let mut withdrawals = Withdrawals::default();
    reconcile_automation_attention(
        &mut journal,
        &mut snapshot,
        &mut withdrawals,
        false,
        resolved,
    )
    .unwrap();
    assert!(withdrawals.is_empty());
    reconcile_automation_attention(
        &mut journal,
        &mut snapshot,
        &mut withdrawals,
        true,
        resolved,
    )
    .unwrap();
    assert_eq!(withdrawals.pop_first().unwrap().id(), desktop);
    assert_eq!(withdrawals.pop_first().unwrap().id(), notice.id);
    assert!(withdrawals.is_empty());
}

/// The news that the run failed stays unread; only what it said of its
/// automation goes, with the toast that said it.
#[test]
fn a_run_notice_drops_a_pause_that_is_over_and_stays_unread() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let mut journal = Journal::open(&path).unwrap();
    let run = RunId::new();
    let event = Event {
        target: Target::AgentRun(run),
        source_session: None,
        provider: None,
        directory: None,
        destination: None,
        evidence: crate::notifications::Evidence {
            key: run.to_string(),
            kind: Kind::Failed,
        },
        content: Some(crate::notifications::Content {
            conversation: "Nightly".into(),
            preview: format!(
                "{} Check its folder.",
                crate::host::model::ITS_AUTOMATION_IS_PAUSED
            ),
            request: None,
        }),
    };
    let notice = journal.record(event, false).unwrap().unwrap();
    journal.delivered(notice.id).unwrap();
    let mut snapshot = Snapshot {
        notices: journal.list().unwrap(),
        ..Snapshot::default()
    };
    let before = snapshot.clone();
    let mut withdrawals = Withdrawals::default();
    drop_past_pauses(&mut journal, &mut snapshot, &mut withdrawals, |_| Ok(false)).unwrap();
    assert_eq!(snapshot, before);
    assert!(withdrawals.is_empty());

    drop_past_pauses(&mut journal, &mut snapshot, &mut withdrawals, |asked| {
        Ok(asked == run)
    })
    .unwrap();
    assert!(withdrawals.contains(&batching::desktop_id(&notice.event.target)));
    drop(journal);
    let mut journal = Journal::open(&path).unwrap();
    let kept = journal.list().unwrap();
    assert_eq!(kept, snapshot.notices);
    assert_eq!(kept.len(), 1);
    assert!(!kept[0].acknowledged);
    assert_eq!(kept[0].event.evidence.kind, Kind::Failed);
    let content = kept[0].event.content.as_ref().unwrap();
    assert_eq!(content.conversation, "Nightly");
    assert_eq!(content.preview, "");
    assert!(!journal.group_withdrawals().unwrap().is_empty());
}

#[test]
fn failed_automation_acknowledgement_retries_even_with_no_portal_work() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite3");
    let mut journal = Journal::open(&path).unwrap();
    let id = Uuid::new_v4();
    let event = Event {
        target: Target::Automation { id, sequence: 1 },
        source_session: None,
        provider: None,
        directory: None,
        destination: None,
        evidence: crate::notifications::Evidence {
            key: format!("automation:{id}:lifecycle:1"),
            kind: crate::notifications::Kind::AutomationPaused,
        },
        content: None,
    };
    let notice = journal.record(event, false).unwrap().unwrap();
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("CREATE TRIGGER refuse_ack BEFORE UPDATE OF acknowledged ON notices BEGIN SELECT raise(ABORT, 'temporarily cannot write'); END;").unwrap();
    let mut snapshot = Snapshot {
        notices: vec![notice.clone()],
        ..Default::default()
    };
    let mut withdrawals = Withdrawals::default();
    let mut retry = AutomationRetry::default();
    let now = Instant::now();
    let mut delivery = [(notice.event.target(), notice.clone())].into();
    let result = discard_resolved_delivery(
        &mut journal,
        &mut snapshot,
        &mut withdrawals,
        &mut delivery,
        &notice,
    );
    assert!(
        delivery.is_empty(),
        "no obsolete due delivery may drive immediate retries"
    );
    assert!(result.is_err());
    retry.update(result, &mut snapshot, now);
    assert_eq!(retry.deadline(), Some(now + RETRY_DELAY));
    assert!(!snapshot.notices[0].acknowledged);
    assert!(withdrawals.is_empty());

    db.execute_batch("DROP TRIGGER refuse_ack").unwrap();
    let result = reconcile_automation_attention(
        &mut journal,
        &mut snapshot,
        &mut withdrawals,
        false,
        |_, _| Ok(true),
    );
    retry.update(result, &mut snapshot, now + RETRY_DELAY);
    assert_eq!(retry.deadline(), None);
    assert!(snapshot.notices[0].acknowledged);
    assert!(snapshot.diagnostic.is_none());
    assert!(!withdrawals.is_empty());
}

#[test]
fn a_returning_automation_reserves_its_withdrawal_even_with_a_full_old_backlog() {
    let root = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&root.path().join("attention.sqlite3")).unwrap();
    let id = Uuid::new_v4();
    let target = Target::Automation { id, sequence: 6 };
    let event = Event {
        target: target.clone(),
        source_session: None,
        provider: None,
        directory: None,
        destination: None,
        evidence: crate::notifications::Evidence {
            key: format!("automation:{id}:lifecycle:6"),
            kind: crate::notifications::Kind::AutomationPaused,
        },
        content: None,
    };
    let current = journal.record(event, false).unwrap().unwrap();
    journal
        .remember_notice_withdrawal(&target, Uuid::new_v4())
        .unwrap();
    let old = (0..MAX_PENDING).map(|index| Uuid::from_u128(index as u128));
    let mut withdrawals = Withdrawals::default();
    withdrawals.protect(old.clone());
    for id in old {
        withdrawals.group(id);
    }
    let mut snapshot = Snapshot::default();
    restore(
        &mut journal,
        &Preferences::default(),
        &mut snapshot,
        &mut withdrawals,
    )
    .unwrap();
    assert_eq!(snapshot.notices, [current]);
    assert!(withdrawals.contains(&batching::desktop_id(&target)));
}

#[test]
fn replacing_a_resolved_automation_notice_keeps_its_toast_withdrawal_after_restart() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("automation.sqlite3");
    let id = Uuid::new_v4();
    let event = |sequence| Event {
        target: Target::Automation { id, sequence },
        source_session: None,
        provider: None,
        directory: None,
        destination: None,
        evidence: crate::notifications::Evidence {
            key: format!("automation:{id}:lifecycle:{sequence}"),
            kind: crate::notifications::Kind::AutomationPaused,
        },
        content: None,
    };
    let mut journal = Journal::open(&path).unwrap();
    let previous = journal.record(event(4), false).unwrap().unwrap();
    journal.delivered(previous.id).unwrap();
    let newer = event(6);
    let group = batching::desktop_id(&newer.target);
    protect_automation_toast(
        &mut journal,
        id,
        &newer.target,
        |sequence| Ok(sequence <= 5),
    )
    .unwrap();
    let replacement = journal.record(newer, false).unwrap().unwrap();
    assert!(
        journal
            .list()
            .unwrap()
            .iter()
            .all(|notice| notice.id != previous.id)
    );
    drop(journal);

    let mut journal = Journal::open(&path).unwrap();
    let mut snapshot = Snapshot::default();
    let mut withdrawals = Withdrawals::default();
    restore(
        &mut journal,
        &Preferences::default(),
        &mut snapshot,
        &mut withdrawals,
    )
    .unwrap();
    assert_eq!(snapshot.notices, [replacement]);
    assert!(action_notice(&snapshot, group).is_none());
    assert!(action_notice(&snapshot, previous.id).is_none());
    let mut removed = BTreeSet::new();
    while let Some(entry) = withdrawals.pop_first() {
        removed.insert(entry.id());
        journal.finish_group_withdrawal(entry.id()).unwrap();
    }
    assert_eq!(removed, [group, previous.id].into());
    assert!(journal.group_withdrawals().unwrap().is_empty());
}

#[test]
fn helper_commit_retirement_fails_prior_evidence_but_preserves_a_later_worker() {
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    let session = TerminalId::new();
    let old = handle
        .record_committed(attention_event(session, "old"))
        .unwrap();
    handle.retire(session);
    assert!(old.recv_timeout(Duration::from_secs(1)).unwrap().is_err());
    let later = handle
        .record_committed(attention_event(session, "later"))
        .unwrap();
    let pending = take_pending(&shared);
    assert!(pending.retired.contains(&Target::Session(session)));
    assert_eq!(pending.committed_events.len(), 1);
    assert_eq!(pending.committed_events[0].0.evidence.key, "later");
    assert!(matches!(
        later.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    drop(pending);
    assert!(later.recv_timeout(Duration::from_secs(1)).unwrap().is_err());
}

#[test]
fn helper_commit_stop_remains_closed_during_final_drain_and_inflight_drop_fails() {
    let (shared, receiver) = shared();
    let handle = Handle(shared.clone());
    let event = attention_event(TerminalId::new(), "stopping");
    let waiting = handle.record_committed(event.clone()).unwrap();
    handle.change(|pending| pending.stopped = true);
    let pending = take_pending(&shared);
    assert!(pending.stopped);
    assert!(shared.pending.lock().unwrap().stopped);
    assert!(handle.record_committed(event.clone()).is_err());
    drop(pending);
    assert!(
        waiting
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .is_err()
    );
    shared.pending.lock().unwrap().stopped = false;
    drop(receiver);
    assert!(handle.record_committed(event).is_err());
    assert!(shared.pending.lock().unwrap().committed_events.is_empty());
}

#[test]
fn suppressed_helper_commit_succeeds_and_acknowledged_replay_stays_dismissed() {
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    let event = attention_event(TerminalId::new(), "suppressed-helper");
    let policy = Preferences::default();
    let waiting = handle.record_committed(event.clone()).unwrap();
    let (queued, receipt) = shared
        .pending
        .lock()
        .unwrap()
        .committed_events
        .pop_front()
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("suppressed.sqlite3");
    let mut journal = Journal::open(&path).unwrap();
    let notice = record_attention_committed_policy(
        &mut journal,
        queued,
        true,
        Some(receipt),
        &policy,
        false,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        waiting.recv_timeout(Duration::from_secs(1)).unwrap(),
        Ok(())
    );
    assert!(notice.delivered);
    drop(journal);
    let mut reopened = Journal::open(&path).unwrap();
    assert_eq!(reopened.list().unwrap(), vec![notice.clone()]);
    reopened.acknowledge(notice.id).unwrap();

    let replay = handle.record_committed(event).unwrap();
    let (queued, receipt) = shared
        .pending
        .lock()
        .unwrap()
        .committed_events
        .pop_front()
        .unwrap();
    assert!(
        record_attention_committed_policy(
            &mut reopened,
            queued,
            false,
            Some(receipt),
            &policy,
            false,
        )
        .unwrap()
        .is_none()
    );
    assert_eq!(replay.recv_timeout(Duration::from_secs(1)).unwrap(), Ok(()));
    drop(reopened);
    let mut final_journal = Journal::open(&path).unwrap();
    let notices = final_journal.list().unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].id, notice.id);
    assert!(notices[0].acknowledged);
    assert!(notices[0].delivered);
}

#[test]
fn a_request_is_recorded_with_its_kind_and_nothing_quoted() {
    use crate::notifications::{Content, Evidence, Kind, RequestType};
    let directory = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&directory.path().join("kind.sqlite3")).unwrap();
    let policy = Preferences {
        message_previews: false,
        ..Default::default()
    };
    let mut event = Event::session(
        TerminalId::new(),
        crate::agent::Provider::Claude,
        "/repo".into(),
        Evidence {
            key: "asked".into(),
            kind: Kind::Waiting,
        },
    );
    event.content = Some(Content {
        conversation: "Private conversation".into(),
        preview: "Private question".into(),
        request: Some(RequestType::Question),
    });
    let notice =
        record_attention_committed_policy(&mut journal, event, false, None, &policy, false)
            .unwrap()
            .unwrap();
    let kept = Some(Content {
        request: Some(RequestType::Question),
        ..Default::default()
    });
    assert_eq!(notice.event.content, kept);
    assert_eq!(journal.list().unwrap()[0].event.content, kept);
}

#[test]
fn private_default_strips_ordinary_and_receipted_actor_and_automation_events_before_commit() {
    for previews in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("privacy.sqlite3");
        let mut journal = Journal::open(&path).unwrap();
        let policy = Preferences {
            message_previews: previews,
            ..Default::default()
        };
        for path in ["ordinary", "retained", "automation"] {
            let mut event = Event::session(
                TerminalId::new(),
                crate::agent::Provider::Claude,
                "/repo".into(),
                crate::notifications::Evidence {
                    key: path.into(),
                    kind: crate::notifications::Kind::Succeeded,
                },
            );
            if path == "automation" {
                event.target = Target::AgentRun(crate::model::RunId::new());
            }
            event.content = Some(crate::notifications::Content {
                conversation: "Private conversation".into(),
                preview: "Private response".into(),
                request: None,
            });
            let original = event.clone();
            let (receipt, result) = std::sync::mpsc::channel();
            let receipt = (path != "ordinary").then_some(CommitReceipt::new(receipt));
            let notice = record_attention_committed_policy(
                &mut journal,
                event,
                false,
                receipt,
                &policy,
                false,
            )
            .unwrap()
            .unwrap();
            if path != "ordinary" {
                assert_eq!(result.recv().unwrap(), Ok(()));
            }
            assert_eq!(notice.event.evidence, original.evidence);
            assert_eq!(notice.event.target, original.target);
            assert_eq!(notice.event.content.is_some(), previews);
        }
        drop(journal);
        let mut reopened = Journal::open(&path).unwrap();
        let notices = reopened.list().unwrap();
        assert_eq!(notices.len(), 3);
        assert!(
            notices
                .iter()
                .all(|notice| notice.event.content.is_some() == previews)
        );
        if previews {
            let before = notices
                .iter()
                .map(|notice| (notice.id, notice.acknowledged))
                .collect::<Vec<_>>();
            let mut snapshot = Snapshot {
                notices,
                diagnostic: None,
            };
            let mut withdrawals = Withdrawals::default();
            revoke_previews(&mut snapshot, &mut withdrawals);
            reopened.clear_content().unwrap();
            assert!(
                snapshot
                    .notices
                    .iter()
                    .all(|notice| notice.event.content.is_none())
            );
            assert_eq!(
                snapshot
                    .notices
                    .iter()
                    .map(|notice| (notice.id, notice.acknowledged))
                    .collect::<Vec<_>>(),
                before
            );
            assert!(snapshot.notices.iter().all(|notice| {
                withdrawals.contains(&batching::desktop_id(&notice.event.target))
            }));
            assert!(
                reopened
                    .list()
                    .unwrap()
                    .iter()
                    .all(|notice| notice.event.content.is_none())
            );
        }
    }
}

#[test]
fn helper_attention_receipt_waits_for_the_actual_durable_journal_commit() {
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    let mut event = Event::session(
        TerminalId::new(),
        crate::agent::Provider::Claude,
        "/repo".into(),
        crate::notifications::Evidence {
            key: "stable-helper-turn".into(),
            kind: crate::notifications::Kind::Succeeded,
        },
    );
    event.content = Some(crate::notifications::Content {
        conversation: "Original turn".into(),
        preview: "Immutable response captured before daemon replacement".into(),
        request: None,
    });
    let receipt = handle.record_committed(event.clone()).unwrap();
    assert!(
        matches!(
            receipt.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ),
        "queueing alone never confirms delivery"
    );
    let (queued, reply) = shared
        .pending
        .lock()
        .unwrap()
        .committed_events
        .pop_front()
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let mut journal = Journal::open(&path).unwrap();
    record_attention_committed(&mut journal, queued, false, Some(reply)).unwrap();
    assert_eq!(receipt.recv().unwrap(), Ok(()));
    drop(journal);
    let mut reopened = Journal::open(&path).unwrap();
    assert!(
        reopened
            .list()
            .unwrap()
            .iter()
            .any(|notice| notice.event == event)
    );
    let replay = handle.record_committed(event.clone()).unwrap();
    let (queued, reply) = shared
        .pending
        .lock()
        .unwrap()
        .committed_events
        .pop_front()
        .unwrap();
    record_attention_committed(&mut reopened, queued, false, Some(reply)).unwrap();
    assert_eq!(replay.recv().unwrap(), Ok(()));
    assert_eq!(
        reopened.list().unwrap().len(),
        1,
        "stable evidence replay is idempotent"
    );
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute("DROP TABLE seen", [])
        .unwrap();
    let mut next = event.clone();
    next.evidence.key = "journal-write-fails".into();
    let failed = handle.record_committed(next).unwrap();
    let (queued, reply) = shared
        .pending
        .lock()
        .unwrap()
        .committed_events
        .pop_front()
        .unwrap();
    assert!(record_attention_committed(&mut reopened, queued, false, Some(reply)).is_err());
    assert!(
        failed.recv().unwrap().is_err(),
        "a failed durable write cannot ACK helper delivery"
    );
    shared.pending.lock().unwrap().stopped = true;
    assert!(handle.record_committed(event).is_err());
}

#[test]
fn presence_wakes_the_broker_only_when_a_client_presence_changes() {
    let (shared, mut receiver) = shared();
    let handle = Handle(shared.clone());
    let session = TerminalId::new();
    let mut presence = Presence {
        window: "primary".into(),
        sessions: vec![session],
        ..Presence::default()
    };

    handle.presence(1, None);
    assert!(receiver.try_recv().is_err());

    handle.presence(1, Some(presence.clone()));
    assert!(receiver.try_recv().is_ok());
    assert!(take_pending(&shared).presence_changed);
    handle.presence(1, Some(presence.clone()));
    assert!(receiver.try_recv().is_err());
    assert!(!take_pending(&shared).presence_changed);

    presence.focused = Some(session);
    handle.presence(1, Some(presence));
    assert!(receiver.try_recv().is_ok());
    assert!(take_pending(&shared).presence_changed);

    handle.presence(1, None);
    assert!(receiver.try_recv().is_ok());
    assert!(take_pending(&shared).presence_changed);
    handle.presence(1, None);
    assert!(receiver.try_recv().is_err());
}

#[test]
fn an_unreadable_journal_keeps_the_inbox_snapshot_until_it_can_be_reconciled() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite3");
    let mut journal = Journal::open(&path).unwrap();
    let session = TerminalId::new();
    let lineage = crate::agent_execution::Lineage(session);
    let inbox = Event {
        content: None,
        target: Target::SessionInbox(lineage),
        source_session: Some(session),
        provider: None,
        directory: None,
        destination: None,
        evidence: crate::notifications::Evidence {
            key: crate::model::MessageId::new().to_string(),
            kind: crate::notifications::Kind::MessageReceived,
        },
    };
    journal.record(inbox.clone(), false).unwrap().unwrap();
    // The broker has already listed this journal.
    assert_eq!(journal.list().unwrap().len(), 1);
    let writer = rusqlite::Connection::open(&path).unwrap();
    writer
        .execute("UPDATE notices SET event = 'unreadable'", [])
        .unwrap();
    let other = crate::agent_execution::Lineage(TerminalId::new());
    let arrived = Event {
        target: Target::SessionInbox(other),
        ..inbox.clone()
    };
    let mut pending = Pending {
        inboxes: Some(InboxAttention {
            pending: BTreeSet::from([other]),
            events: BTreeMap::from([(arrived.target(), arrived.clone())]),
        }),
        ..Pending::default()
    };

    assert!(pending.reconcile_inboxes(&mut journal).is_err());
    // New mail is still recorded; only the retirements wait.
    assert_eq!(
        pending.events.keys().collect::<Vec<_>>(),
        [&arrived.target()]
    );
    assert!(
        pending
            .inboxes
            .as_ref()
            .is_some_and(|inboxes| inboxes.events.is_empty())
    );
    assert!(pending.retired.is_empty());

    writer
        .execute(
            "UPDATE notices SET event = ?1",
            [serde_json::to_string(&inbox).unwrap()],
        )
        .unwrap();
    pending.reconcile_inboxes(&mut journal).unwrap();
    assert!(pending.inboxes.is_none());
    assert_eq!(pending.retired, BTreeSet::from([inbox.target()]));
    assert_eq!(pending.events.len(), 1);
}

#[test]
fn inbox_reconciliation_coalesces_independently_from_lifecycle_attention() {
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    let session = TerminalId::new();
    let lineage = crate::agent_execution::Lineage(session);
    let inbox = Event {
        content: None,
        target: Target::SessionInbox(lineage),
        source_session: Some(session),
        provider: None,
        directory: None,
        destination: None,
        evidence: crate::notifications::Evidence {
            key: crate::model::MessageId::new().to_string(),
            kind: crate::notifications::Kind::MessageReceived,
        },
    };
    let lifecycle = Event::session(
        session,
        crate::agent::Provider::Claude,
        "/repo".into(),
        crate::notifications::Evidence {
            key: "finished".into(),
            kind: crate::notifications::Kind::Succeeded,
        },
    );
    handle.record(lifecycle.clone());
    handle.reconcile_inboxes(BTreeSet::from([lineage]), vec![inbox.clone()]);
    handle.reconcile_inboxes(BTreeSet::from([lineage]), vec![]);
    let pending = shared.pending.lock().unwrap();
    assert_eq!(pending.events[&Target::Session(session)], lifecycle);
    assert_eq!(
        pending.inboxes.as_ref().unwrap().pending,
        BTreeSet::from([lineage])
    );
    assert!(pending.inboxes.as_ref().unwrap().events.is_empty());
    drop(pending);
    // A newer batch wins, including a fully drained authoritative inbox.
    handle.reconcile_inboxes(BTreeSet::new(), vec![]);
    assert!(
        shared
            .pending
            .lock()
            .unwrap()
            .inboxes
            .as_ref()
            .unwrap()
            .pending
            .is_empty()
    );
}

#[test]
fn notification_panic_publishes_failure_preserves_attention_and_releases_requesters() {
    let (wake, _receiver) = mpsc::channel(1);
    let handle = Handle(Arc::new(Shared {
        pending: Mutex::default(),
        review_slots: Arc::new(Semaphore::new(MAX_REVIEW_UPDATES)),
        retained_turn_slots: Arc::new(Semaphore::new(MAX_PENDING)),
        presence: Mutex::default(),
        snapshot: Mutex::default(),
        presenters: Mutex::default(),
        device_notices: Mutex::default(),
        restored: std::sync::atomic::AtomicBool::new(true),
        wake,
    }));
    let host = crate::host::service::test_host();
    let notice = Notice {
        id: Uuid::new_v4(),
        event: Event {
            content: None,
            target: Target::Session(TerminalId::new()),
            source_session: None,
            provider: None,
            directory: None,
            destination: None,
            evidence: crate::notifications::Evidence {
                key: "collected-before-panic".into(),
                kind: crate::notifications::Kind::Succeeded,
            },
        },
        delivered: false,
        acknowledged: false,
        window: None,
    };
    handle
        .0
        .snapshot
        .lock()
        .unwrap()
        .notices
        .push(notice.clone());
    let pending_test = handle.test();
    let pending_commit = handle.record_committed(notice.event.clone()).unwrap();
    let shared = Arc::downgrade(&handle.0);
    let thread = std::thread::spawn(move || {
        supervise(&shared, &Arc::downgrade(&host), || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let _guard = host.lock().unwrap();
                    let _reentrant = host.lock().unwrap();
                    unreachable!();
                })
        });
    });
    thread.join().unwrap();
    assert!(pending_commit.recv().unwrap().is_err());
    let snapshot = handle.snapshot();
    assert_eq!(snapshot.notices, vec![notice]);
    assert!(
        snapshot
            .diagnostic
            .unwrap()
            .starts_with("Notifications unavailable:")
    );
    assert!(matches!(
        pending_test.recv_timeout(Duration::from_secs(1)).unwrap(),
        TestOutcome::Unavailable(_)
    ));
    assert!(matches!(
        handle.test().recv_timeout(Duration::from_secs(1)),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
    ));
}

#[test]
fn a_queued_failure_outlasts_the_success_of_overlapping_work() {
    let session = TerminalId::new();
    let target = Target::Session(session);
    let outcome = |target: &Target, kind: Kind| Pending {
        events: [(
            target.clone(),
            Event {
                target: target.clone(),
                ..Event::session(
                    session,
                    crate::agent::Provider::Omp,
                    "/work".into(),
                    crate::notifications::Evidence {
                        key: format!("{kind:?}"),
                        kind,
                    },
                )
            },
        )]
        .into(),
        ..Pending::default()
    };
    let kept = |target: &Target, first, then| {
        outcome(target, first)
            .followed_by(outcome(target, then))
            .events[target]
            .evidence
            .kind
    };
    for later in [Kind::Succeeded, Kind::Cancelled, Kind::Interrupted] {
        assert_eq!(kept(&target, Kind::Failed, later), Kind::Failed);
        assert_eq!(kept(&target, later, Kind::Failed), Kind::Failed);
    }
    assert_eq!(kept(&target, Kind::Failed, Kind::Waiting), Kind::Waiting);
    assert_eq!(
        kept(&target, Kind::Succeeded, Kind::Cancelled),
        Kind::Cancelled
    );
    // A run has one outcome, so a later one corrects it.
    let run = Target::AgentRun(crate::model::RunId::new());
    assert_eq!(kept(&run, Kind::Failed, Kind::Succeeded), Kind::Succeeded);
}

#[test]
fn waiting_resolution_keeps_a_newer_open_request() {
    let session = TerminalId::new();
    let target = Target::Session(session);
    let request = |key: &str| {
        Event::session(
            session,
            crate::agent::Provider::Claude,
            "/work".into(),
            crate::notifications::Evidence {
                key: key.into(),
                kind: Kind::Waiting,
            },
        )
    };
    let pending = |event: Event| Pending {
        events: [(target.clone(), event)].into(),
        ..Pending::default()
    };

    let mut settled = Pending::default();
    let clear = WaitingClear {
        target: target.clone(),
        source_prefix: None,
    };
    settled.clear_waiting(clear.clone());
    let combined = pending(request("old")).followed_by(settled);
    assert!(combined.events.is_empty());
    assert!(combined.cleared_waiting.contains(&clear));

    let combined = combined.followed_by(pending(request("new")));
    assert!(combined.cleared_waiting.contains(&clear));
    assert_eq!(combined.events.get(&target), Some(&request("new")));

    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    let older = handle.record_committed(request("old")).unwrap();
    handle.clear_session_waiting(session);
    let newer = handle.record_committed(request("new")).unwrap();
    let mut pending = take_pending(&shared);
    let old = pending.committed_events.pop_front().unwrap();
    let new = pending.committed_events.pop_front().unwrap();
    assert!(old.1.resolved);
    assert!(!new.1.resolved);

    // The resolved older event can commit after the newer request is
    // available, without replacing it or being advertised as unread.
    let root = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&root.path().join("attention.sqlite")).unwrap();
    for (event, receipt) in [new, old] {
        let resolved = receipt.resolved;
        record_attention_committed_policy(
            &mut journal,
            event,
            false,
            Some(receipt),
            &Preferences::default(),
            resolved,
        )
        .unwrap();
    }
    assert_eq!(older.recv().unwrap(), Ok(()));
    assert_eq!(newer.recv().unwrap(), Ok(()));
    let retained = journal.list().unwrap();
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].event.evidence.key, "new");
    assert!(!retained[0].acknowledged);
}

#[test]
fn terminal_wait_settlement_matches_the_same_boot_and_provider_after_reopen() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite");
    let session = TerminalId::new();
    let boot = BootId::new("fixture-boot");
    let other_boot = BootId::new("new-boot");
    let original = AgentProcessIdentity {
        pid: 37,
        start: 240,
    };
    let replacement = AgentProcessIdentity {
        pid: 37,
        start: 245,
    };
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    let mut event = attention_event(session, "waiting:fixture");
    event.evidence.kind = Kind::Waiting;
    handle.record_terminal_wait(event, &boot, original);
    let mut pending = take_pending(&shared);
    let mut journal = Journal::open(&path).unwrap();
    let notice = journal
        .record(pending.events.pop_first().unwrap().1, false)
        .unwrap()
        .unwrap();
    drop(journal);

    let mut journal = Journal::open(&path).unwrap();
    handle.clear_terminal_waiting(session, &boot, replacement);
    handle.clear_terminal_waiting(session, &other_boot, original);
    let pending = take_pending(&shared);
    commit_waiting_clears(
        &mut journal,
        &pending.cleared_waiting,
        |_, _| unreachable!(),
    )
    .unwrap();
    assert_eq!(
        journal.list().unwrap().as_slice(),
        std::slice::from_ref(&notice)
    );

    shared.snapshot.lock().unwrap().notices = vec![notice.clone()];
    assert_eq!(
        handle.terminal_waits(&boot, &[session]).unwrap(),
        [(session, original)].into()
    );
    assert!(
        handle
            .terminal_waits(&other_boot, &[session])
            .unwrap()
            .is_empty()
    );
    handle.clear_terminal_waiting(session, &boot, original);
    let pending = take_pending(&shared);
    let mut cleared = Vec::new();
    commit_waiting_clears(&mut journal, &pending.cleared_waiting, |_, id| {
        cleared.push(id)
    })
    .unwrap();
    assert_eq!(cleared, [notice.id]);
    assert!(journal.list().unwrap()[0].acknowledged);
    assert!(
        journal
            .group_withdrawals_for(&[])
            .unwrap()
            .contains(&notice.id)
    );
}

#[test]
fn terminal_wait_settlement_preserves_newer_pending_and_replacement_requests() {
    let session = TerminalId::new();
    let target = Target::Session(session);
    let boot = BootId::new("fixture-boot");
    let original = AgentProcessIdentity {
        pid: 37,
        start: 240,
    };
    let replacement = AgentProcessIdentity {
        pid: 38,
        start: 246,
    };
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    let record = |process, key| {
        let mut event = attention_event(session, key);
        event.evidence.kind = Kind::Waiting;
        handle.record_terminal_wait(event, &boot, process);
    };

    record(original, "first");
    let deferred = take_pending(&shared);
    handle.clear_terminal_waiting(session, &boot, replacement);
    let deferred = deferred.followed_by(take_pending(&shared));
    assert_eq!(
        deferred.events[&target].evidence.key,
        terminal_wait_prefix(&boot, original) + "first"
    );

    handle.clear_terminal_waiting(session, &boot, original);
    let deferred = deferred.followed_by(take_pending(&shared));
    assert!(deferred.events.is_empty());

    record(original, "later request");
    let deferred = deferred.followed_by(take_pending(&shared));
    assert_eq!(
        deferred.events[&target].evidence.key,
        terminal_wait_prefix(&boot, original) + "later request"
    );

    let previous = deferred.events[&target].clone();
    record(replacement, "replacement");
    let next = shared.pending.lock().unwrap().events[&target].clone();
    handle.clear_terminal_waiting(session, &boot, original);
    let broker = Arc::downgrade(&shared);
    assert!(session_settlement_admitted(&broker, &previous));
    assert!(!session_settlement_admitted(&broker, &next));
    let pending = deferred.followed_by(take_pending(&shared));
    assert_eq!(
        pending.events[&target].evidence.key,
        terminal_wait_prefix(&boot, replacement) + "replacement"
    );
}

#[test]
fn shutdown_commits_waiting_clears_even_after_taking_the_broker_batch() {
    let root = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&root.path().join("attention.sqlite")).unwrap();
    let (first, second) = (TerminalId::new(), TerminalId::new());
    for session in [first, second] {
        let mut event = attention_event(session, "question");
        event.evidence.kind = Kind::Waiting;
        journal.record(event, false).unwrap().unwrap();
    }
    let (wake, _receiver) = mpsc::channel(1);
    let shared = Arc::new(Shared {
        pending: Mutex::default(),
        review_slots: Arc::new(Semaphore::new(MAX_REVIEW_UPDATES)),
        retained_turn_slots: Arc::new(Semaphore::new(MAX_PENDING)),
        presence: Mutex::default(),
        snapshot: Mutex::default(),
        presenters: Mutex::default(),
        device_notices: Mutex::default(),
        restored: std::sync::atomic::AtomicBool::new(true),
        wake,
    });
    let handle = Handle(shared.clone());
    handle.clear_session_waiting(first);
    let mut batch = take_pending(&shared);
    handle.clear_session_waiting(second);
    handle.change(|pending| pending.stopped = true);

    assert!(settle_attention_at_shutdown(
        &Arc::downgrade(&shared),
        &mut journal,
        &mut batch,
    ));
    let notices = journal.list().unwrap();
    assert_eq!(notices.len(), 2);
    assert!(notices.iter().all(|notice| notice.acknowledged));
}

#[test]
fn journal_retry_preserves_direct_and_retained_waiting_settlements_across_batches() {
    let root = tempfile::tempdir().unwrap();
    let (handle, mut bridge) =
        JournalTestBridge::new(&root.path().join("attention.sqlite")).unwrap();
    let waiting = |session, key| {
        let mut event = attention_event(session, key);
        event.evidence.kind = Kind::Waiting;
        event
    };
    let direct = TerminalId::new();
    let retained = waiting(TerminalId::new(), "retained");
    let before_direct = bridge
        .journal
        .record(waiting(direct, "direct"), false)
        .unwrap()
        .unwrap();
    let before_retained = bridge
        .journal
        .record(retained.clone(), false)
        .unwrap()
        .unwrap();

    let deferred = Pending {
        cleared_waiting: (0..MAX_PENDING)
            .map(|_| WaitingClear::native(Target::Session(TerminalId::new())))
            .collect(),
        ..Pending::default()
    };
    handle.clear_session_waiting(direct);
    let receipt = handle
        .record_retained(retained, Uuid::new_v4(), 1, true)
        .unwrap();
    let merged = deferred.followed_by(take_pending(&handle.0));
    assert_eq!(merged.cleared_waiting.len(), MAX_PENDING + 2);
    assert_eq!(
        receipt.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    );
    *handle.0.pending.lock().unwrap() = merged;

    bridge.commit_next(&Preferences::default(), false).unwrap();
    receipt.try_recv().unwrap().unwrap();
    for prior in [before_direct, before_retained] {
        assert!(
            bridge
                .list()
                .unwrap()
                .iter()
                .any(|notice| notice.id == prior.id && notice.acknowledged)
        );
    }
}

#[test]
fn a_sandbox_approval_keeps_the_notice_when_queued_with_an_earlier_request() {
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    let session = TerminalId::new();
    let waiting = |key| {
        let mut event = attention_event(session, key);
        event.evidence.kind = Kind::Waiting;
        event
    };
    let receipt = handle
        .record_retained(waiting("request"), Uuid::new_v4(), 1, false)
        .unwrap();
    handle.record(waiting("sandbox:approval"));

    let root = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&root.path().join("attention.sqlite")).unwrap();
    let mut pending = take_pending(&shared);
    while let Some((event, commit)) = pending.next_event() {
        record_attention_committed(&mut journal, event, false, commit).unwrap();
    }
    receipt.try_recv().unwrap().unwrap();
    let notices = journal.list().unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].event.evidence.key, "sandbox:approval");
    assert!(!notices[0].acknowledged);
}

/// An agent may go on, or finish, while what it asked to save is undecided. The
/// person is told once.
#[test]
fn a_saved_request_waits_until_it_is_decided() {
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    let root = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&root.path().join("attention.sqlite")).unwrap();
    let session = TerminalId::new();
    let mut deliver = || {
        let mut pending = take_pending(&shared);
        commit_waiting_clears(&mut journal, &pending.cleared_waiting, |_, _| {}).unwrap();
        pending.flush_started_turns(&mut journal).unwrap();
        while let Some((event, commit)) = pending.next_event() {
            record_attention_committed(&mut journal, event, false, commit).unwrap();
        }
        let notices = journal.list().unwrap();
        assert_eq!(notices.len(), 1);
        notices.into_iter().next().unwrap()
    };
    let of = |key: String, kind| {
        let mut event = attention_event(session, "");
        event.evidence = crate::notifications::Evidence { key, kind };
        event
    };
    let asks = |id| {
        let mut event = attention_event(session, "");
        event.evidence = crate::notifications::Evidence::saved_request(id);
        event
    };
    let request = Uuid::new_v4();

    handle.record(asks(request));
    let told = deliver();
    handle.clear_session_waiting(session);
    assert!(
        !deliver().acknowledged,
        "its agent working on decides nothing"
    );
    for turn in ["finished", "finished again"] {
        handle.record(attention_event(session, turn));
        let kept = deliver();
        assert_eq!(kept.id, told.id, "told of once");
        assert!(!kept.acknowledged);
    }
    handle.session_started_turn(session, BTreeSet::new());
    assert!(!session_settlement_admitted(
        &Arc::downgrade(&shared),
        &told.event
    ));
    assert!(!deliver().acknowledged, "another turn decides nothing");

    handle.settle_saved_request(vec![session], Uuid::new_v4());
    assert!(!deliver().acknowledged, "another was decided");
    handle.settle_saved_request(vec![TerminalId::new(), session], request);
    assert!(deliver().acknowledged);
    handle.record(attention_event(session, "after the decision"));
    assert_eq!(deliver().event.evidence.kind, Kind::Succeeded);

    // Finishing in the same batch keeps the request too, and a failure takes
    // its place, which deciding the request then leaves.
    let another = Uuid::new_v4();
    handle.record(asks(another));
    handle.record(attention_event(session, "finished at once"));
    handle.session_started_turn(session, BTreeSet::new());
    let queued = deliver();
    assert_eq!(queued.event.evidence.kind, Kind::Waiting);
    assert!(!queued.acknowledged);
    handle.record(of("broke".into(), Kind::Failed));
    handle.settle_saved_request(vec![session], another);
    let failed = deliver();
    assert_eq!(failed.event.evidence.kind, Kind::Failed);
    assert!(!failed.acknowledged);
}

#[test]
fn a_wait_settled_during_delivery_cannot_be_announced_after_the_portal_await() {
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    let session = TerminalId::new();
    let mut waiting = attention_event(session, "pending");
    waiting.evidence.kind = Kind::Waiting;
    let reference = Arc::downgrade(&shared);
    assert!(!session_settlement_admitted(&reference, &waiting));

    handle.clear_session_waiting(session);
    assert!(session_settlement_admitted(&reference, &waiting));
    assert!(!session_settlement_admitted(
        &reference,
        &attention_event(session, "done")
    ));
}

#[test]
fn a_failed_waiting_clear_is_retried_before_a_later_request_commits() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite");
    let session = TerminalId::new();
    let target = Target::Session(session);
    let request = |key: &str| {
        let mut event = attention_event(session, key);
        event.evidence.kind = Kind::Waiting;
        event
    };
    let mut store = journal::Reopening::open(Some(path.clone()), Instant::now());
    let journal = store.journal().unwrap();
    let old = journal.record(request("old"), false).unwrap().unwrap();
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_ack BEFORE UPDATE ON notices
             WHEN NEW.acknowledged=1 BEGIN SELECT RAISE(FAIL, 'fixture write failure'); END;",
    )
    .unwrap();
    let mut pending = Pending::default();
    pending.clear_waiting(WaitingClear {
        target: target.clone(),
        source_prefix: None,
    });
    let failure = commit_waiting_clears(journal, &pending.cleared_waiting, |_, _| {}).unwrap_err();
    let next = store.retry_failed_write(failure, Instant::now());
    let mut newer = Pending::default();
    newer.events.insert(target.clone(), request("new"));
    let deferred = pending.deferred().followed_by(newer);

    db.execute_batch("DROP TRIGGER fail_ack").unwrap();
    assert!(store.reopen_if_due(next).is_some());
    let journal = store.journal().unwrap();
    let mut cleared = Vec::new();
    commit_waiting_clears(journal, &deferred.cleared_waiting, |_, id| cleared.push(id)).unwrap();
    assert_eq!(cleared, [old.id]);
    let new = journal
        .record(deferred.events[&target].clone(), false)
        .unwrap()
        .unwrap();
    assert_eq!(journal.list().unwrap(), [new]);
}

#[test]
fn a_current_waiting_group_is_reserved_ahead_of_the_durable_backlog() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite3");
    let mut journal = Journal::open(&path).unwrap();
    let target = Target::Session(TerminalId::new());
    let notice = journal
        .record(
            Event {
                target: target.clone(),
                source_session: None,
                provider: None,
                directory: None,
                destination: None,
                evidence: crate::notifications::Evidence {
                    key: "current waiting".into(),
                    kind: Kind::Waiting,
                },
                content: None,
            },
            false,
        )
        .unwrap()
        .unwrap();
    rusqlite::Connection::open(path).unwrap().execute(
        "WITH RECURSIVE rows(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM rows WHERE n<?1) INSERT INTO portal_group_withdrawals SELECT printf('00000000-0000-0000-0000-%012x', n) FROM rows",
        [MAX_PENDING],
    ).unwrap();
    let current = batching::desktop_id(&target);
    journal
        .remember_notice_withdrawal(&target, Uuid::new_v4())
        .unwrap();
    let mut withdrawals = Withdrawals::default();
    let mut snapshot = Snapshot::default();
    restore(
        &mut journal,
        &Preferences::default(),
        &mut snapshot,
        &mut withdrawals,
    )
    .unwrap();
    assert_eq!(snapshot.notices, [notice]);
    assert!(withdrawals.contains(&current));
}

#[test]
fn shutdown_reopens_a_recovered_journal_before_the_waiting_retry_deadline() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite");
    let session = TerminalId::new();
    let mut store = journal::Reopening::open(Some(path), Instant::now());
    let mut event = attention_event(session, "question");
    event.evidence.kind = Kind::Waiting;
    store.journal().unwrap().record(event, false).unwrap();
    let failed = Instant::now();
    store.retry_failed_write("temporary fixture failure".into(), failed);
    assert!(store.reopen_if_due(failed).is_none());
    let journal = store.journal_for_shutdown().unwrap();
    let clear = WaitingClear {
        target: Target::Session(session),
        source_prefix: None,
    };
    commit_waiting_clears(journal, &[clear].into(), |_, _| {}).unwrap();
    assert!(journal.list().unwrap()[0].acknowledged);
}

#[test]
fn a_resolved_waiting_toast_is_withdrawn_after_a_new_request_overwrites_it() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite");
    let mut journal = Journal::open(&path).unwrap();
    let session = TerminalId::new();
    let request = |key: &str| {
        let mut event = attention_event(session, key);
        event.evidence.kind = Kind::Waiting;
        event
    };
    let prior = journal.record(request("old"), false).unwrap().unwrap();
    journal.delivered(prior.id).unwrap();
    let target = Target::Session(session);
    assert_eq!(
        journal.acknowledge_waiting(&target, |_| true).unwrap(),
        Some(prior.id)
    );
    let newer = journal.record(request("new"), false).unwrap().unwrap();
    drop(journal);

    let mut journal = Journal::open(&path).unwrap();
    let mut snapshot = Snapshot::default();
    let mut withdrawals = Withdrawals::default();
    restore(
        &mut journal,
        &Preferences::default(),
        &mut snapshot,
        &mut withdrawals,
    )
    .unwrap();
    assert_eq!(snapshot.notices, [newer]);
    let group = batching::desktop_id(&target);
    let mut expected = [group, prior.id];
    expected.sort();
    for id in expected {
        assert_eq!(withdrawals.pop_first().unwrap().id(), id);
        journal.finish_group_withdrawal(id).unwrap();
    }
    assert!(withdrawals.pop_first().is_none());
    assert!(journal.group_withdrawals().unwrap().is_empty());
}

#[test]
fn retirement_coalescing_preserves_only_later_worker_evidence() {
    let (wake, _receiver) = mpsc::channel(1);
    let handle = Handle(Arc::new(Shared {
        pending: Mutex::default(),
        review_slots: Arc::new(Semaphore::new(MAX_REVIEW_UPDATES)),
        retained_turn_slots: Arc::new(Semaphore::new(MAX_PENDING)),
        presence: Mutex::default(),
        snapshot: Mutex::default(),
        presenters: Mutex::default(),
        device_notices: Mutex::default(),
        restored: std::sync::atomic::AtomicBool::new(true),
        wake,
    }));
    let session = TerminalId::new();
    let event = |key: &str| Event {
        content: None,
        target: crate::notifications::Target::Session(session),
        source_session: Some(session),
        provider: Some(crate::agent::Provider::Codex),
        directory: Some("/fixture".into()),
        destination: None,
        evidence: crate::notifications::Evidence {
            key: key.into(),
            kind: crate::notifications::Kind::Succeeded,
        },
    };
    handle.record(event("old"));
    handle.retire(session);
    assert!(handle.0.pending.lock().unwrap().events.is_empty());
    handle.record(event("new"));
    let pending = handle.0.pending.lock().unwrap();
    assert!(pending.retired.contains(&Target::Session(session)));
    assert_eq!(
        pending.events[&Target::Session(session)].evidence.key,
        "new"
    );
}

#[test]
fn every_test_requester_is_answered_or_released() {
    let (wake, _receiver) = mpsc::channel(1);
    let handle = Handle(Arc::new(Shared {
        pending: Mutex::default(),
        review_slots: Arc::new(Semaphore::new(MAX_REVIEW_UPDATES)),
        retained_turn_slots: Arc::new(Semaphore::new(MAX_PENDING)),
        presence: Mutex::default(),
        snapshot: Mutex::default(),
        presenters: Mutex::default(),
        device_notices: Mutex::default(),
        restored: std::sync::atomic::AtomicBool::new(true),
        wake,
    }));
    let first = handle.test();
    let second = handle.test();
    let pending = std::mem::take(&mut *handle.0.pending.lock().unwrap());
    answer_tests(&pending.tests, &TestOutcome::Sent);
    assert_eq!(first.recv(), Ok(TestOutcome::Sent));
    assert_eq!(second.recv(), Ok(TestOutcome::Sent));

    // A broker that stops with a test still queued releases its waiter
    // instead of leaving the request to time out.
    let orphaned = handle.test();
    drop(std::mem::take(&mut *handle.0.pending.lock().unwrap()));
    assert!(orphaned.recv().is_err());
}

#[tokio::test]
async fn a_pending_desktop_notification_test_does_not_hold_daemon_admission() {
    use crate::terminal_ipc::{ClientRequest, ServerResponse};

    let host = crate::host::service::test_host();
    let (shared, mut wake) = shared();
    let gate = {
        let mut state = host.lock().unwrap();
        state.register_client(1);
        host.services()
            .set_notifications(Some(Handle(Arc::clone(&shared))));
        Arc::clone(&state.control_gate)
    };
    let requester = thread::spawn(move || {
        crate::host::client::process_request(&host, 1, ClientRequest::SendTestNotification)
            .map(|(response, _, _)| response)
    });

    tokio::time::timeout(Duration::from_secs(5), wake.recv())
        .await
        .expect("the test notification was not queued")
        .expect("the notification broker stopped");
    let pending = take_pending(&shared);
    assert_eq!(pending.tests.len(), 1);
    let exclusive = gate
        .exclusive_until(Instant::now() + Duration::from_secs(2))
        .is_some();
    answer_tests(&pending.tests, &TestOutcome::Sent);

    assert!(matches!(
        requester.join().unwrap(),
        Ok(ServerResponse::NotificationTest {
            outcome: TestOutcome::Sent
        })
    ));
    assert!(exclusive, "a notification reply held daemon admission");
}

#[test]
fn portal_retry_wakes_without_another_ui_or_agent_event() {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(async {
            let (_sender, mut receiver) = mpsc::channel(1);
            assert!(
                tokio::time::timeout(
                    Duration::from_secs(1),
                    wait_for_work(&mut receiver, Some(Instant::now()))
                )
                .await
                .unwrap()
            );
            // The deadline, not a synthetic producer message, woke the broker.
            assert!(receiver.try_recv().is_err());
        });
}

fn shared() -> (Arc<Shared>, mpsc::Receiver<()>) {
    let (wake, receiver) = mpsc::channel(1);
    let shared = Arc::new(Shared {
        pending: Mutex::default(),
        review_slots: Arc::new(Semaphore::new(MAX_REVIEW_UPDATES)),
        retained_turn_slots: Arc::new(Semaphore::new(MAX_PENDING)),
        presence: Mutex::default(),
        snapshot: Mutex::default(),
        presenters: Mutex::default(),
        device_notices: Mutex::default(),
        restored: std::sync::atomic::AtomicBool::new(true),
        wake,
    });
    (shared, receiver)
}

#[test]
fn a_failed_turn_boundary_retries_before_admitting_its_later_outcome() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite");
    let now = Instant::now();
    let mut store = journal::Reopening::open(Some(path.clone()), now);
    let session = TerminalId::new();
    let prior = store
        .journal()
        .unwrap()
        .record(attention_event(session, "earlier"), false)
        .unwrap()
        .unwrap();
    let control = rusqlite::Connection::open(&path).unwrap();
    control.execute_batch("CREATE TRIGGER refuse_turn_clear BEFORE UPDATE OF acknowledged ON notices BEGIN SELECT RAISE(FAIL, 'write refused'); END;").unwrap();
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    handle.session_started_turn(session, BTreeSet::new());
    handle.record(attention_event(session, "later"));
    let mut pending = take_pending(&shared);
    let error = pending
        .flush_started_turns(store.journal().unwrap())
        .unwrap_err();
    assert!(error.contains("write refused"));
    store.suspend(error, now);
    let deferred = pending.deferred();
    assert_eq!(store.reopen_if_due(now), None);
    assert_eq!(deferred.started_turns, [session].into());
    assert_eq!(deferred.events.len(), 1);
    control
        .execute_batch("DROP TRIGGER refuse_turn_clear;")
        .unwrap();
    assert!(store.reopen_if_due(store.retry_at().unwrap()).is_some());

    let mut pending = deferred.followed_by(take_pending(&shared));
    let journal = store.journal().unwrap();
    assert_eq!(
        pending.flush_started_turns(journal).unwrap(),
        [(session.to_string(), prior.id.to_string())]
    );
    assert!(pending.started_turns.is_empty());
    let outcome = pending.events.remove(&Target::Session(session)).unwrap();
    let current = journal.record(outcome, false).unwrap().unwrap();
    assert_eq!(journal.list().unwrap(), [current]);
}

#[test]
fn confirmed_turn_withdrawal_survives_replacement_before_portal_delivery() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite");
    let mut journal = Journal::open(&path).unwrap();
    let session = TerminalId::new();
    let old = journal
        .record(attention_event(session, "old"), false)
        .unwrap()
        .unwrap();
    journal.acknowledge_sessions(&[session].into()).unwrap();
    let later = journal
        .record(attention_event(session, "later"), false)
        .unwrap()
        .unwrap();
    drop(journal);
    let mut journal = Journal::open(&path).unwrap();
    assert!(journal.list().unwrap().contains(&later));
    let withdrawals = journal.group_withdrawals_for(&[]).unwrap();
    assert!(withdrawals.contains(&old.id));
    assert!(withdrawals.contains(&batching::desktop_id(&old.event.target())));
}

#[test]
fn a_turn_started_during_delivery_suppresses_only_its_earlier_notice() {
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    let source = TerminalId::new();
    let predecessor = TerminalId::new();
    let earlier = attention_event(predecessor, "previous");
    let unrelated = attention_event(TerminalId::new(), "unrelated");
    let reference = Arc::downgrade(&shared);
    assert!(!session_settlement_admitted(&reference, &earlier));

    handle.session_started_turn(source, [predecessor].into());
    assert!(session_settlement_admitted(&reference, &earlier));
    assert!(!session_settlement_admitted(&reference, &unrelated));
}

#[test]
fn retained_turn_before_the_portal_send_defers_only_its_lineage() {
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    let session = TerminalId::new();
    let predecessor = TerminalId::new();
    let unrelated = attention_event(TerminalId::new(), "unrelated");
    let reference = Arc::downgrade(&shared);
    let prior = attention_event(predecessor, "earlier");
    let previous = attention_event(session, "previous");
    assert!(!retained_turn_pending(&reference, &prior));

    let receipt = handle
        .commit_retained_turn(session, Uuid::new_v4(), 1, 2, [predecessor].into(), || ())
        .unwrap();
    assert!(retained_turn_pending(&reference, &prior));
    assert!(retained_turn_pending(&reference, &previous));
    assert!(!retained_turn_pending(&reference, &unrelated));
    assert!(!session_settlement_admitted(&reference, &prior));
    let batch = take_pending(&shared);
    assert_eq!(batch.retained_turns.len(), 1);
    assert!(!retained_turn_pending(&reference, &prior));
    assert_eq!(
        receipt.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    );
}

#[test]
fn retained_turn_keeps_its_delivery_fence_across_failed_and_suspended_writes() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite");
    let now = Instant::now();
    let mut store = journal::Reopening::open(Some(path.clone()), now);
    let session = TerminalId::new();
    let predecessor = TerminalId::new();
    let prior = store
        .journal()
        .unwrap()
        .record(attention_event(predecessor, "old"), false)
        .unwrap()
        .unwrap();
    let unrelated = store
        .journal()
        .unwrap()
        .record(attention_event(TerminalId::new(), "unrelated"), false)
        .unwrap()
        .unwrap();
    let control = rusqlite::Connection::open(&path).unwrap();
    control.execute_batch("CREATE TRIGGER refuse_retained_turn BEFORE INSERT ON retained_attention_turns BEGIN SELECT RAISE(FAIL, 'write refused'); END;").unwrap();
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    let actor = Uuid::new_v4();
    let (started, starts) = std::sync::mpsc::channel();
    let receipt = handle
        .commit_retained_turn(session, actor, 1, 2, [predecessor].into(), move || {
            started.send(()).unwrap();
        })
        .unwrap();

    let mut pending = take_pending(&shared);
    let error = pending
        .flush_retained_turns(store.journal().unwrap(), false, |_| panic!("uncommitted"))
        .unwrap_err();
    assert!(error.contains("write refused"));
    assert!(starts.try_recv().is_err());
    store.retry_failed_write(error, now);
    let mut pending = pending.deferred().followed_by(take_pending(&shared));
    assert!(store.journal().is_err());
    assert_eq!(
        shared.retained_turn_slots.available_permits(),
        MAX_PENDING - 1
    );
    assert_eq!(
        receipt.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    );

    let mut delivery = BTreeMap::from([
        (prior.event.target(), prior.clone()),
        (unrelated.event.target(), unrelated.clone()),
    ]);
    let mut withdrawals = Withdrawals::default();
    control
        .execute_batch("DROP TRIGGER refuse_retained_turn;")
        .unwrap();
    assert!(store.reopen_if_due(store.retry_at().unwrap()).is_some());
    let journal = store.journal().unwrap();
    pending
        .flush_retained_turns(journal, false, |rows| {
            withdraw_sessions(&mut withdrawals, &mut delivery, rows);
        })
        .unwrap();
    assert_eq!(receipt.try_recv(), Ok(Ok(())));
    assert_eq!(starts.try_iter().count(), 1);
    assert_eq!(shared.retained_turn_slots.available_permits(), MAX_PENDING);
    assert_eq!(
        delivery,
        BTreeMap::from([(unrelated.event.target(), unrelated.clone())])
    );
    let notices = journal.list().unwrap();
    assert!(
        notices
            .iter()
            .any(|notice| notice.id == prior.id && notice.acknowledged)
    );
    assert!(notices.contains(&unrelated));

    let newer = journal
        .record(attention_event(predecessor, "new"), false)
        .unwrap()
        .unwrap();
    let retry = handle
        .commit_retained_turn(session, actor, 1, 2, [predecessor].into(), || {
            panic!("a turn started twice")
        })
        .unwrap();
    take_pending(&shared)
        .flush_retained_turns(journal, false, |_| {
            panic!("duplicate turn withdrew a newer notice")
        })
        .unwrap();
    assert_eq!(retry.try_recv(), Ok(Ok(())));
    assert!(journal.list().unwrap().contains(&newer));
}

#[test]
fn a_detached_retained_turn_settles_during_ordinary_shutdown() {
    let root = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&root.path().join("attention.sqlite")).unwrap();
    let session = TerminalId::new();
    let prior = journal
        .record(attention_event(session, "old"), false)
        .unwrap()
        .unwrap();
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    drop(
        handle
            .commit_retained_turn(session, Uuid::new_v4(), 1, 2, BTreeSet::new(), || ())
            .unwrap(),
    );
    let mut pending = take_pending(&shared).deferred();
    handle.change(|pending| pending.stopped = true);
    assert!(settle_attention_at_shutdown(
        &Arc::downgrade(&shared),
        &mut journal,
        &mut pending,
    ));
    let notices = journal.list().unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].id, prior.id);
    assert!(notices[0].acknowledged);
    assert_eq!(shared.retained_turn_slots.available_permits(), MAX_PENDING);
}

#[test]
fn retirement_settles_older_retained_markers_before_releasing_their_replay_fence() {
    let root = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&root.path().join("attention.sqlite")).unwrap();
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    let session = TerminalId::new();
    let predecessor = TerminalId::new();
    let old_actor = Uuid::new_v4();
    journal
        .acknowledge_retained_turn(session, old_actor, 1, 2, &[predecessor].into())
        .unwrap();
    let latest = journal
        .record(attention_event(predecessor, "later"), false)
        .unwrap()
        .unwrap();

    let queued = handle
        .commit_retained_turn(session, old_actor, 1, 2, [predecessor].into(), || ())
        .unwrap();
    let deferred = take_pending(&shared).deferred();
    let shared_duplicate = handle
        .commit_retained_turn(session, old_actor, 1, 2, [predecessor].into(), || ())
        .unwrap();
    // A first genuine start from another retiring actor also has to
    // commit even though the original actor no longer owns a pane.
    let another_session = TerminalId::new();
    let another_predecessor = TerminalId::new();
    let previous = journal
        .record(attention_event(another_predecessor, "previous"), false)
        .unwrap()
        .unwrap();
    let first_turn = handle
        .commit_retained_turn(
            another_session,
            Uuid::new_v4(),
            1,
            2,
            [another_predecessor].into(),
            || (),
        )
        .unwrap();
    handle.retire(another_session);
    handle.retire(session);
    let replacement = handle
        .commit_retained_turn(session, Uuid::new_v4(), 1, 2, BTreeSet::new(), || ())
        .unwrap();

    let mut pending = deferred.followed_by(take_pending(&shared));
    pending
        .flush_retained_turns(&mut journal, true, |_| {})
        .unwrap();
    for finished in [queued, shared_duplicate, first_turn] {
        assert_eq!(finished.try_recv(), Ok(Ok(())));
    }
    assert_eq!(
        replacement.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    );
    for target in std::mem::take(&mut pending.retired) {
        journal.retire(target).unwrap();
    }
    pending
        .flush_retained_turns(&mut journal, false, |_| {})
        .unwrap();
    assert_eq!(replacement.try_recv(), Ok(Ok(())));
    let rows = journal.list().unwrap();
    assert!(rows.contains(&latest));
    assert!(
        rows.iter()
            .any(|notice| notice.id == previous.id && notice.acknowledged)
    );
}

#[test]
fn shutdown_finishes_every_retirement_still_in_the_broker_batch() {
    let root = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&root.path().join("attention.sqlite")).unwrap();
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    let notices: Vec<_> = [TerminalId::new(), TerminalId::new(), TerminalId::new()]
        .into_iter()
        .map(|session| {
            let notice = journal
                .record(attention_event(session, "prior"), false)
                .unwrap()
                .unwrap();
            handle.retire(session);
            notice
        })
        .collect();
    let mut pending = take_pending(&shared);
    assert!(
        pending
            .commit_next_retirement(&mut journal)
            .unwrap()
            .is_some()
    );
    assert_eq!(pending.retired.len(), 2);
    handle.change(|pending| pending.stopped = true);
    assert!(settle_attention_at_shutdown(
        &Arc::downgrade(&shared),
        &mut journal,
        &mut pending,
    ));
    assert!(pending.retired.is_empty());
    assert!(journal.list().unwrap().is_empty());
    let withdrawals = journal.group_withdrawals_for(&[]).unwrap();
    for notice in notices {
        assert!(withdrawals.contains(&notice.id));
        assert!(withdrawals.contains(&batching::desktop_id(&notice.event.target())));
    }
}

#[test]
fn a_direct_outcome_retries_when_its_notice_insert_fails_after_turn_settlement() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite");
    let mut journal = Journal::open(&path).unwrap();
    let session = TerminalId::new();
    let earlier = journal
        .record(attention_event(session, "old"), false)
        .unwrap()
        .unwrap();
    let mut pending = Pending::default();
    pending.start_turns([session].into());
    pending.flush_started_turns(&mut journal).unwrap();
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER refuse_new_notice BEFORE INSERT ON notices
            BEGIN SELECT raise(ABORT, 'transient fixture error'); END;",
    )
    .unwrap();

    assert!(
        record_session_outcome(
            &mut journal,
            &mut pending,
            attention_event(session, "new"),
            false,
            &Preferences::default(),
        )
        .is_err()
    );
    assert!(
        journal
            .list()
            .unwrap()
            .iter()
            .any(|notice| notice.id == earlier.id && notice.acknowledged)
    );
    db.execute_batch("DROP TRIGGER refuse_new_notice").unwrap();
    let mut pending = pending.deferred().followed_by(Pending::default());
    let event = pending.events.remove(&Target::Session(session)).unwrap();
    let outcome = record_session_outcome(
        &mut journal,
        &mut pending,
        event,
        false,
        &Preferences::default(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(outcome.event.evidence.key, "new");
    assert!(!outcome.acknowledged);
    assert!(pending.events.is_empty());
}

#[test]
fn a_confirmed_turn_survives_a_full_deferred_batch_without_hiding_its_outcome() {
    let root = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&root.path().join("attention.sqlite")).unwrap();
    let session = TerminalId::new();
    let previous = journal
        .record(attention_event(session, "previous"), false)
        .unwrap()
        .unwrap();
    let deferred = Pending {
        started_turns: (0..MAX_PENDING).map(|_| TerminalId::new()).collect(),
        events: (0..MAX_PENDING)
            .map(|_| attention_event(TerminalId::new(), "unrelated"))
            .map(|event| (event.target(), event))
            .collect(),
        ..Pending::default()
    };
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    handle.session_started_turn(session, BTreeSet::new());
    handle.record(attention_event(session, "new"));
    let mut merged = deferred.followed_by(take_pending(&shared));

    merged.flush_started_turns(&mut journal).unwrap();
    assert!(
        journal
            .list()
            .unwrap()
            .iter()
            .any(|notice| { notice.id == previous.id && notice.acknowledged })
    );
    let new = merged.events.remove(&Target::Session(session)).unwrap();
    let next = journal.record(new, false).unwrap().unwrap();
    assert!(!next.acknowledged);
}

#[test]
fn shutdown_flushes_local_and_queued_confirmed_turns() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite");
    let mut journal = Journal::open(&path).unwrap();
    let first = TerminalId::new();
    let second = TerminalId::new();
    journal
        .record(attention_event(first, "old one"), false)
        .unwrap();
    journal
        .record(attention_event(second, "old two"), false)
        .unwrap();
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    handle.session_started_turn(first, BTreeSet::new());
    let mut in_flight = take_pending(&shared);
    handle.session_started_turn(second, BTreeSet::new());
    shared.pending.lock().unwrap().stopped = true;
    assert!(settle_attention_at_shutdown(
        &Arc::downgrade(&shared),
        &mut journal,
        &mut in_flight,
    ));
    assert!(
        journal
            .list()
            .unwrap()
            .iter()
            .all(|notice| notice.acknowledged)
    );
}

#[test]
fn shutdown_records_the_outcome_that_follows_an_accepted_turn() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite");
    let mut journal = Journal::open(&path).unwrap();
    let session = TerminalId::new();
    journal
        .record(attention_event(session, "old"), false)
        .unwrap();
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    handle.record(attention_event(session, "earlier queued"));
    let mut in_flight = take_pending(&shared);
    handle.session_started_turn(session, BTreeSet::new());
    handle.record(attention_event(session, "new"));
    shared.pending.lock().unwrap().stopped = true;

    assert!(settle_attention_at_shutdown(
        &Arc::downgrade(&shared),
        &mut journal,
        &mut in_flight
    ));
    drop(journal);
    let notices = Journal::open(&path).unwrap().list().unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].event.evidence.key, "new");
    assert!(!notices[0].acknowledged);
}

#[test]
fn shutdown_replacement_keeps_the_preexisting_toast_withdrawal() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite");
    let mut journal = Journal::open(&path).unwrap();
    let session = TerminalId::new();
    let previous = journal
        .record(attention_event(session, "old delivered"), false)
        .unwrap()
        .unwrap();
    journal.delivered(previous.id).unwrap();

    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    handle.record(attention_event(session, "new"));
    shared.pending.lock().unwrap().stopped = true;
    assert!(settle_attention_at_shutdown(
        &Arc::downgrade(&shared),
        &mut journal,
        &mut Pending::default(),
    ));
    drop(journal);
    let mut reopened = Journal::open(&path).unwrap();
    let withdrawals = reopened.group_withdrawals_for(&[]).unwrap();
    assert!(withdrawals.contains(&previous.id));
    assert!(withdrawals.contains(&batching::desktop_id(&previous.event.target())));
    let notices = reopened.list().unwrap();
    assert_eq!(notices[0].event.evidence.key, "new");
    assert!(!notices[0].acknowledged);
}

#[test]
fn a_started_turn_discards_earlier_pending_attention_but_keeps_its_new_outcome() {
    let (shared, _receiver) = shared();
    let handle = Handle(shared.clone());
    let (session, predecessor, unrelated) =
        (TerminalId::new(), TerminalId::new(), TerminalId::new());
    handle.record(attention_event(session, "earlier"));
    handle.record(attention_event(predecessor, "prior-owner"));
    handle.record(attention_event(unrelated, "unrelated"));
    let receipt = handle
        .record_retained(
            attention_event(predecessor, "prior-helper"),
            Uuid::new_v4(),
            4,
            false,
        )
        .unwrap();
    let deferred = take_pending(&shared);
    handle.session_started_turn(session, [predecessor].into());
    handle.record(attention_event(session, "this-turn"));
    let mut pending = deferred.followed_by(take_pending(&shared));
    assert_eq!(pending.started_turns, [session, predecessor].into());
    assert!(!pending.events.contains_key(&Target::Session(predecessor)));
    assert!(pending.events.contains_key(&Target::Session(unrelated)));
    assert_eq!(
        pending.events[&Target::Session(session)].evidence.key,
        "this-turn"
    );
    let root = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&root.path().join("attention.sqlite")).unwrap();
    let (event, commit) = pending.committed_events.pop_front().unwrap();
    assert!(
        record_attention_committed(&mut journal, event.clone(), false, Some(commit))
            .unwrap()
            .is_none()
    );
    assert_eq!(receipt.recv().unwrap(), Ok(()));
    journal
        .record(attention_event(unrelated, "new-event"), false)
        .unwrap();
    assert!(journal.record(event, false).unwrap().is_none());

    handle.session_started_turn(session, BTreeSet::new());
    let pending = pending.followed_by(take_pending(&shared));
    assert!(!pending.events.contains_key(&Target::Session(session)));
}

#[test]
fn duplicate_click_deliveries_activate_once_and_keep_a_token() {
    let (shared, mut receiver) = shared();
    let id = Uuid::new_v4();
    // A signal without a token followed by an application action with one.
    shared.activate(id, None);
    shared.activate(id, Some("token".into()));
    shared.activate(id, Some("later".into()));
    assert!(receiver.try_recv().is_ok());
    assert_eq!(
        Vec::from(shared.pending.lock().unwrap().actions.clone()),
        [(id, Some("token".to_owned()))]
    );
    for index in 0..MAX_ACTIONS * 2 {
        shared.activate(Uuid::from_u128(index as u128), None);
    }
    assert_eq!(shared.pending.lock().unwrap().actions.len(), MAX_ACTIONS);
}

#[test]
fn withdrawal_backlog_is_bounded_and_coalesced() {
    let mut queue = Withdrawals::default();
    for index in 0..MAX_PENDING + 10 {
        queue_withdrawal(&mut queue, Uuid::from_u128(index as u128));
    }
    assert_eq!(queue.len(), MAX_PENDING);
    let existing = Uuid::from_u128(MAX_PENDING as u128);
    queue_withdrawal(&mut queue, existing);
    assert_eq!(queue.len(), MAX_PENDING);
}

#[test]
fn preview_revocation_withdraws_rich_notice_even_when_sqlite_cannot_rewrite_it() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attention.sqlite3");
    let mut journal = journal::Journal::open(&path).unwrap();
    let mut event = Event::session(
        TerminalId::new(),
        crate::agent::Provider::Codex,
        "/repo".into(),
        crate::notifications::Evidence {
            key: "rich-response".into(),
            kind: crate::notifications::Kind::Succeeded,
        },
    );
    event.content = Some(crate::notifications::Content {
        conversation: "Private conversation".into(),
        preview: "Private response".into(),
        request: None,
    });
    let notice = journal.record(event, false).unwrap().unwrap();
    let mut snapshot = Snapshot {
        notices: journal.list().unwrap(),
        diagnostic: None,
    };
    let blocker = rusqlite::Connection::open(&path).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut withdrawals = Withdrawals::default();
    revoke_previews(&mut snapshot, &mut withdrawals);
    assert!(
        journal.clear_content().is_err(),
        "fixture must prevent the privacy rewrite"
    );
    assert!(withdrawals.contains(&batching::desktop_id(&notice.event.target)));
    assert!(snapshot.notices[0].event.content.is_none());
    assert_eq!(snapshot.notices[0].id, notice.id);
    assert!(!snapshot.notices[0].acknowledged);
    blocker.execute_batch("ROLLBACK").unwrap();
    assert!(
        journal.list().unwrap()[0].event.content.is_some(),
        "desktop/UI revocation must not rely on persisted content being cleared"
    );
}

#[test]
fn grouped_delivery_routes_latest_notice_and_waits_for_older_withdrawal() {
    let make = |session, key: &str| Notice {
        id: Uuid::new_v4(),
        event: Event::session(
            session,
            crate::agent::Provider::Codex,
            "/repo".into(),
            crate::notifications::Evidence {
                key: key.into(),
                kind: crate::notifications::Kind::Waiting,
            },
        ),
        delivered: false,
        acknowledged: false,
        window: None,
    };
    let session = TerminalId::new();
    let old = make(session, "old");
    let current = make(session, "current");
    let other = make(TerminalId::new(), "other");
    let snapshot = Snapshot {
        notices: vec![current.clone(), other.clone()],
        diagnostic: None,
    };
    let group = batching::desktop_id(&old.event.target);
    assert_eq!(action_notice(&snapshot, group).unwrap().id, current.id);
    assert_eq!(
        action_notice(&snapshot, current.id).unwrap().id,
        current.id,
        "legacy portal UUIDs still route"
    );
    assert!(
        action_notice(&snapshot, old.id).is_none(),
        "an obsolete journal UUID is never retargeted"
    );
    let delivery = BTreeMap::from([
        (current.event.target(), current.clone()),
        (other.event.target(), other.clone()),
    ]);
    let now = Instant::now();
    let mut schedule = batching::Schedule::default();
    for target in delivery.keys() {
        schedule.update(target.clone(), crate::notifications::Kind::Waiting, now);
    }
    let mut withdrawals = Withdrawals::default();
    withdraw_notice(&mut withdrawals, &old);
    let due = now + Duration::from_secs(1);
    let batch = delivery_batch(
        &delivery,
        &schedule,
        &withdrawals,
        &VecDeque::new(),
        due,
        |_| true,
    );
    assert_eq!(batch.len(), 1);
    assert_eq!(
        batch[0].id, other.id,
        "unrelated conversations must not wait for this withdrawal"
    );
    withdrawals.remove_group(&group);
    assert_eq!(
        delivery_batch(
            &delivery,
            &schedule,
            &withdrawals,
            &VecDeque::new(),
            due,
            |_| true
        )
        .len(),
        2,
        "new delivery must follow withdrawal, otherwise cleanup would delete its replacement"
    );
}

#[test]
fn automation_click_checks_the_exact_witness_even_if_projection_is_stale() {
    let id = Uuid::new_v4();
    let sequence = 18;
    let notice = Notice {
        id: Uuid::new_v4(),
        event: Event {
            target: Target::Automation { id, sequence },
            source_session: None,
            provider: None,
            directory: None,
            destination: None,
            evidence: crate::notifications::Evidence {
                key: format!("automation:{id}:lifecycle:{sequence}"),
                kind: crate::notifications::Kind::AutomationBlocked,
            },
            content: None,
        },
        acknowledged: false,
        delivered: true,
        window: None,
    };
    let snapshot = Snapshot {
        notices: vec![notice.clone()],
        ..Snapshot::default()
    };
    let still_visible = action_notice(&snapshot, notice.id).unwrap();
    for state in [
        Ok(true),
        Err("automation registry unavailable".into()),
        Ok(false),
    ] {
        let mut routed = false;
        let actual = action_if_current(
            still_visible,
            |current, witness| {
                assert_eq!((current, witness), (id, sequence));
                state.clone()
            },
            || {
                routed = true;
            },
        );
        assert_eq!(routed, state == Ok(false));
        assert_eq!(actual, state.map(|resolved| (!resolved).then_some(())));
    }
}

#[test]
fn no_run_commit_privacy_and_exact_group_activation_survive_reopen() {
    use crate::notifications::{Content, Evidence, Kind};
    for previews in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("no-run.sqlite3");
        let mut journal = Journal::open(&path).unwrap();
        let policy = Preferences {
            message_previews: previews,
            ..Default::default()
        };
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
            content: Some(Content {
                conversation: "PRIVATE_AUTOMATION_TITLE".into(),
                preview: "PRIVATE_AUTOMATION_REASON".into(),
                request: None,
            }),
        };
        let (shared, _wake) = shared();
        let handle = Handle(shared.clone());
        let mut committed = Vec::new();
        for event in [
            make(17, Kind::AutomationPaused),
            make(18, Kind::AutomationBlocked),
        ] {
            let exact = event.target.clone();
            let reply = handle.record_committed(event).unwrap();
            assert!(matches!(
                reply.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));
            let (queued, receipt) = shared
                .pending
                .lock()
                .unwrap()
                .committed_events
                .pop_front()
                .unwrap();
            let notice = record_attention_committed_policy(
                &mut journal,
                queued,
                false,
                Some(receipt),
                &policy,
                false,
            )
            .unwrap()
            .unwrap();
            assert_eq!(reply.recv_timeout(Duration::from_secs(1)).unwrap(), Ok(()));
            assert_eq!(notice.event.target, exact);
            assert_eq!(notice.event.content.is_some(), previews);
            committed.push(notice);
        }
        let old = &committed[0];
        let current = &committed[1];
        assert_eq!(
            batching::desktop_id(&old.event.target),
            batching::desktop_id(&current.event.target)
        );
        assert_ne!(old.event.target, current.event.target);
        drop(journal);
        let mut reopened = Journal::open(&path).unwrap();
        let snapshot = Snapshot {
            notices: reopened.list().unwrap(),
            diagnostic: None,
        };
        assert_eq!(snapshot.notices, vec![current.clone()]);
        let serialized = serde_json::to_string(&snapshot).unwrap();
        assert_eq!(serialized.contains("PRIVATE_AUTOMATION_TITLE"), previews);
        assert_eq!(serialized.contains("PRIVATE_AUTOMATION_REASON"), previews);
        assert!(
            action_notice(&snapshot, batching::desktop_id(&old.event.target)).is_none(),
            "a group-only click cannot select an automation lifecycle receipt"
        );
        assert!(
            action_notice(&snapshot, old.id).is_none(),
            "old journal UUID cannot silently activate a new lifecycle receipt"
        );
        assert_eq!(
            action_notice(&snapshot, current.id).unwrap().event.target,
            current.event.target
        );
        reopened.acknowledge(old.id).unwrap();
        assert!(
            !reopened.list().unwrap()[0].acknowledged,
            "old exact ACK does not consume successor attention"
        );
    }
}

#[test]
fn a_new_daemon_tells_once_of_what_the_last_one_put_on_no_desktop() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite3");
    let mut journal = Journal::open(&path).unwrap();
    let mut record = |key: &str| {
        journal
            .record(attention_event(TerminalId::new(), key), false)
            .unwrap()
            .unwrap()
    };
    let untold = record("untold");
    let read_meanwhile = record("read meanwhile");
    let shown = record("shown");
    let read = record("read");
    journal.delivered(shown.id).unwrap();
    journal.acknowledge(read.id).unwrap();
    // The daemon is killed here.
    drop(journal);

    let mut journal = Journal::open(&path).unwrap();
    let mut snapshot = Snapshot {
        notices: journal.list().unwrap(),
        ..Snapshot::default()
    };
    let (shared, _receiver) = shared();
    let shared = Arc::downgrade(&shared);
    let now = Instant::now();
    let due = now + presenters::RETURN;
    let mut catch_up = CatchUp::default();
    assert_eq!(catch_up.deadline(), None);
    catch_up.read(&journal, &shared, &mut snapshot, due);
    assert_eq!(catch_up.deadline(), Some(due));
    assert_eq!(catch_up.take_due(now), None, "its windows are coming back");

    // One of them showed the person this one, and one is news of this daemon.
    journal.acknowledge(read_meanwhile.id).unwrap();
    journal
        .record(attention_event(TerminalId::new(), "new"), false)
        .unwrap();
    snapshot.notices = journal.list().unwrap();
    let found = catch_up.take_due(due).unwrap();
    let mut delivery = BTreeMap::new();
    let mut schedule = batching::Schedule::default();
    queue_untold(&found, &snapshot, &mut delivery, &mut schedule, due);
    assert_eq!(
        delivery
            .values()
            .map(|notice| notice.id)
            .collect::<Vec<_>>(),
        [untold.id]
    );
    assert!(schedule.due(&untold.event.target).is_some());

    // The journal opening again later finds nothing more.
    catch_up.read(&journal, &shared, &mut snapshot, due);
    assert_eq!(catch_up.deadline(), None);
    assert_eq!(catch_up.take_due(due), None);
}

/// Otherwise the next daemon would tell of it.
#[tokio::test]
async fn a_notice_nobody_wants_on_the_desktop_any_more_counts_as_told() {
    with_deaf_desktop(async |handle, _| {
        handle.record(attention_event(TerminalId::new(), "finished"));
        let delivered = || Some(handle.snapshot().notices.first()?.delivered);
        assert!(!until(delivered).await, "the desktop doesn't answer");
        handle.reload(Some(Preferences {
            enabled: false,
            ..Default::default()
        }));
        until(|| delivered().filter(|delivered| *delivered)).await;
        assert!(!handle.snapshot().notices[0].acknowledged);
    })
    .await;
}

#[test]
fn a_notice_that_unreadable_settings_held_back_is_left_to_the_next_daemon() {
    let root = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&root.path().join("attention.sqlite3")).unwrap();
    let event = attention_event(TerminalId::new(), "finished");
    let notice = journal.record(event, false).unwrap().unwrap();
    for settings_known in [false, true] {
        let mut delivery = BTreeMap::from([(notice.event.target(), notice.clone())]);
        drop_unwanted(&mut journal, &mut delivery, settings_known, |_| false).unwrap();
        assert!(delivery.is_empty());
        assert_eq!(journal.list().unwrap()[0].delivered, settings_known);
    }
}

#[test]
fn what_the_settings_no_longer_allow_leaves_the_desktop_and_stays_unread() {
    let event = attention_event(TerminalId::new(), "finished");
    let root = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&root.path().join("attention.sqlite3")).unwrap();
    let notice = journal.record(event, false).unwrap().unwrap();
    journal.delivered(notice.id).unwrap();
    let snapshot = Snapshot {
        notices: journal.list().unwrap(),
        ..Snapshot::default()
    };
    let mut policy = Preferences::default();
    let mut withdrawals = Withdrawals::default();
    retract_refused(&policy, &snapshot, &mut withdrawals, |_| false);
    assert!(withdrawals.is_empty());
    policy.success = false;
    retract_refused(&policy, &snapshot, &mut withdrawals, |_| false);
    assert!(withdrawals.contains(&batching::desktop_id(&notice.event.target)));
    assert!(!journal.list().unwrap()[0].acknowledged);
}

/// The last daemon ended between the decision and the notice's settlement.
#[test]
fn a_request_decided_before_a_restart_leaves_no_unread_notice() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite3");
    let mut journal = Journal::open(&path).unwrap();
    let mut ask = || {
        let request = Uuid::new_v4();
        let mut event = attention_event(TerminalId::new(), "");
        event.evidence = saved_request_evidence(request);
        (request, journal.record(event, false).unwrap().unwrap())
    };
    let (_, decided) = ask();
    let (waiting, undecided) = ask();
    drop(journal);

    let mut journal = Journal::open(&path).unwrap();
    let mut snapshot = Snapshot {
        notices: journal.list().unwrap(),
        ..Snapshot::default()
    };
    let mut withdrawals = Withdrawals::default();
    settle_decided_requests(&mut journal, &mut snapshot, &mut withdrawals, |request| {
        Ok(request == waiting)
    })
    .unwrap();
    assert!(withdrawals.contains(&batching::desktop_id(&decided.event.target)));
    assert!(!withdrawals.contains(&batching::desktop_id(&undecided.event.target)));
    let unread = |notices: &[Notice]| {
        let unread = notices.iter().filter(|notice| !notice.acknowledged);
        unread.map(|notice| notice.id).collect::<Vec<_>>()
    };
    assert_eq!(unread(&snapshot.notices), [undecided.id]);
    assert_eq!(unread(&journal.list().unwrap()), [undecided.id]);

    // The conversation has gone on in another session since it was told of.
    let sessions = [TerminalId::new(), undecided.event.source_session.unwrap()];
    let told = |request| journal.has_told(&sessions, &saved_request_evidence(request));
    assert_eq!(told(waiting), Ok(true));
    assert_eq!(told(Uuid::new_v4()), Ok(false));
}

#[tokio::test]
async fn broker_clears_stale_sandbox_waiting_once_at_first_open_and_preserves_live_ones() {
    use std::{
        future::{Future, poll_fn},
        pin::pin,
        task::Poll,
    };

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("attention.sqlite3");
    let waiting = |session, key: &str| {
        let mut event = attention_event(session, key);
        event.evidence.kind = Kind::Waiting;
        event
    };
    let (stale_first, stale_second, provider, saved, finished) = {
        let mut journal = Journal::open(&path).unwrap();
        let stale_first = journal
            .record(
                waiting(TerminalId::new(), "sandbox:cagents:sandbox:stale-1"),
                false,
            )
            .unwrap()
            .unwrap();
        let stale_second = journal
            .record(
                waiting(
                    TerminalId::new(),
                    "sandbox:cagents:sandbox:stale-2:reannounced",
                ),
                false,
            )
            .unwrap()
            .unwrap();
        let provider = journal
            .record(waiting(TerminalId::new(), "turn-1:waiting:4"), false)
            .unwrap()
            .unwrap();
        let saved = journal
            .record(
                waiting(TerminalId::new(), &saved_request_key(Uuid::new_v4())),
                false,
            )
            .unwrap()
            .unwrap();
        let finished = journal
            .record(attention_event(TerminalId::new(), "turn-2:done"), false)
            .unwrap()
            .unwrap();
        (stale_first, stale_second, provider, saved, finished)
    };

    let (shared, receiver) = shared();
    let handle = Handle(shared.clone());
    let mut broker = pin!(run(
        Arc::downgrade(&shared),
        Weak::new(),
        receiver,
        Default::default(),
        Some(path.clone()),
        || Ok(Preferences {
            enabled: false,
            ..Default::default()
        }),
        async |_, _, _| Err("Fixture desktop does not answer".into()),
    ));
    assert!(futures_util::poll!(broker.as_mut()).is_pending());

    let snapshot = handle.snapshot();
    let notice = |id: Uuid| {
        snapshot
            .notices
            .iter()
            .find(|notice| notice.id == id)
            .expect("restored notice must remain listed")
    };
    assert!(notice(stale_first.id).acknowledged);
    assert!(notice(stale_first.id).delivered);
    assert!(notice(stale_second.id).acknowledged);
    assert!(notice(stale_second.id).delivered);
    assert!(!notice(provider.id).acknowledged);
    assert!(!notice(saved.id).acknowledged);
    assert!(!notice(finished.id).acknowledged);

    let withdrawals = Journal::open_reader(&path)
        .unwrap()
        .group_withdrawals_for(&[])
        .unwrap();
    for stale in [&stale_first, &stale_second] {
        assert!(withdrawals.contains(&stale.id));
        assert!(withdrawals.contains(&batching::desktop_id(&stale.event.target)));
    }
    assert!(!withdrawals.contains(&provider.id));
    assert!(!withdrawals.contains(&saved.id));

    // A new live sandbox approval created after startup records normally.
    let live_sandbox_session = TerminalId::new();
    handle.record(waiting(
        live_sandbox_session,
        "sandbox:cagents:sandbox:live-after-start",
    ));
    assert!(futures_util::poll!(broker.as_mut()).is_pending());
    assert!(handle.snapshot().notices.iter().any(|notice| {
        notice.event.target == Target::Session(live_sandbox_session) && !notice.acknowledged
    }));

    // Trigger a mid-run transient journal write failure so the broker closes
    // and later reopens via `reopen_if_due`. Live sandbox waits from this
    // daemon's lifetime must survive that reopen.
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER refuse_new_notice BEFORE INSERT ON seen
             BEGIN SELECT raise(ABORT, 'temporarily cannot write'); END;",
    )
    .unwrap();
    let reopened_session = TerminalId::new();
    handle.record(attention_event(reopened_session, "after-reopen"));
    assert!(futures_util::poll!(broker.as_mut()).is_pending());
    assert!(
        handle
            .snapshot()
            .diagnostic
            .as_deref()
            .is_some_and(|message| message.contains("temporarily cannot write"))
    );
    db.execute_batch("DROP TRIGGER refuse_new_notice").unwrap();
    drop(db);

    let snapshot = tokio::time::timeout(
        Duration::from_secs(10),
        poll_fn(|context| {
            assert!(broker.as_mut().poll(context).is_pending());
            let snapshot = handle.snapshot();
            if snapshot
                .notices
                .iter()
                .any(|notice| notice.event.target == Target::Session(reopened_session))
            {
                Poll::Ready(snapshot)
            } else {
                Poll::Pending
            }
        }),
    )
    .await
    .expect("mid-run journal reopen must recover and record deferred work");
    assert!(snapshot.notices.iter().any(|notice| {
        notice.event.target == Target::Session(live_sandbox_session) && !notice.acknowledged
    }));
    let committed = Journal::committed_notices(&path).unwrap();
    assert!(committed.iter().any(|notice| {
        notice.event.target == Target::Session(live_sandbox_session) && !notice.acknowledged
    }));

    handle.change(|pending| pending.stopped = true);
    assert!(futures_util::poll!(broker.as_mut()).is_ready());
}

#[tokio::test]
async fn broker_clears_stale_sandbox_waiting_on_first_delayed_reopen_without_dropping_new_ones() {
    use std::{
        future::{Future, poll_fn},
        pin::pin,
        task::Poll,
    };

    let root = tempfile::tempdir().unwrap();
    let recovered = root.path().join("recovered");
    let data = root.path().join("data");
    let path = data.join("attention.sqlite3");
    let waiting = |session, key: &str| {
        let mut event = attention_event(session, key);
        event.evidence.kind = Kind::Waiting;
        event
    };
    let (stale_sandbox, provider_waiting) = {
        let mut journal = Journal::open(&recovered.join("attention.sqlite3")).unwrap();
        let stale = journal
            .record(
                waiting(TerminalId::new(), "sandbox:cagents:sandbox:pre-crash"),
                false,
            )
            .unwrap()
            .unwrap();
        let provider = journal
            .record(waiting(TerminalId::new(), "turn:waiting:1"), false)
            .unwrap()
            .unwrap();
        (stale, provider)
    };
    // Block initial open with a regular file where the data directory belongs.
    std::fs::write(&data, b"").unwrap();

    let (shared, receiver) = shared();
    let handle = Handle(shared.clone());
    let mut broker = pin!(run(
        Arc::downgrade(&shared),
        Weak::new(),
        receiver,
        Default::default(),
        Some(path.clone()),
        || Ok(Preferences {
            enabled: false,
            ..Default::default()
        }),
        async |_, _, _| Err("Fixture desktop does not answer".into()),
    ));
    assert!(futures_util::poll!(broker.as_mut()).is_pending());
    assert!(handle.snapshot().diagnostic.is_some());
    assert!(handle.snapshot().notices.is_empty());

    // Queue a live sandbox approval while the journal is still unavailable.
    let live_sandbox_session = TerminalId::new();
    handle.record(waiting(
        live_sandbox_session,
        "sandbox:cagents:sandbox:live-while-reopening",
    ));
    assert!(futures_util::poll!(broker.as_mut()).is_pending());

    std::fs::remove_file(&data).unwrap();
    std::fs::rename(recovered, data).unwrap();
    let snapshot = tokio::time::timeout(
        Duration::from_secs(10),
        poll_fn(|context| {
            assert!(broker.as_mut().poll(context).is_pending());
            let snapshot = handle.snapshot();
            if snapshot
                .notices
                .iter()
                .any(|notice| notice.event.target == Target::Session(live_sandbox_session))
            {
                Poll::Ready(snapshot)
            } else {
                Poll::Pending
            }
        }),
    )
    .await
    .expect("delayed first journal reopen must settle stale sandbox waits and record live work");

    fn find(notices: &[Notice], id: Uuid) -> &Notice {
        notices
            .iter()
            .find(|notice| notice.id == id)
            .expect("pre-existing notice must remain listed")
    }
    assert!(find(&snapshot.notices, stale_sandbox.id).acknowledged);
    assert!(find(&snapshot.notices, stale_sandbox.id).delivered);
    assert!(!find(&snapshot.notices, provider_waiting.id).acknowledged);
    assert!(snapshot.notices.iter().any(|notice| {
        notice.event.target == Target::Session(live_sandbox_session)
            && notice.event.evidence.key == "sandbox:cagents:sandbox:live-while-reopening"
            && !notice.acknowledged
    }));

    let committed = Journal::committed_notices(&path).unwrap();
    assert!(find(&committed, stale_sandbox.id).acknowledged);
    assert!(!find(&committed, provider_waiting.id).acknowledged);
    assert!(committed.iter().any(|notice| {
        notice.event.target == Target::Session(live_sandbox_session) && !notice.acknowledged
    }));
    let withdrawals = Journal::open_reader(&path)
        .unwrap()
        .group_withdrawals_for(&[])
        .unwrap();
    assert!(withdrawals.contains(&stale_sandbox.id));
    assert!(withdrawals.contains(&batching::desktop_id(&stale_sandbox.event.target)));
    assert!(!withdrawals.contains(&provider_waiting.id));

    handle.change(|pending| pending.stopped = true);
    assert!(futures_util::poll!(broker.as_mut()).is_ready());
}

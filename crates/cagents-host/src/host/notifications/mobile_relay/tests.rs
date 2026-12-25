use std::{
    cell::Cell,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    time::SystemTime,
};

use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;
use crate::{
    agent::Provider,
    mobile::pairing::{NotificationTopicError, Pairing, PublicKey, Request},
    notifications::{Content, Evidence},
};

struct Fixture {
    _root: TempDir,
    journal: Journal,
    keys: AuthorizedKeys,
    settings: Settings,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let keys = AuthorizedKeys::in_home(root.path());
        let pairing = Pairing::start(
            keys.clone(),
            Path::new("/fixture/cagents"),
            root.path(),
            SystemTime::now(),
        )
        .unwrap();
        let key = PublicKey::ed25519(&[7; 32]);
        pairing
            .allow(
                &Request {
                    key: key.clone(),
                    name: "Fixture phone".into(),
                },
                "/fixture/cagents daemon bridge --mobile",
            )
            .unwrap();
        let generation = keys.prepare_notification_phone(&key).unwrap();
        let journal = Journal::open(&root.path().join("agent-attention.sqlite3")).unwrap();
        Self {
            _root: root,
            journal,
            keys,
            settings: Settings {
                enabled: true,
                phone: Some(key.fingerprint()),
                phone_generation: Some(generation),
                ..Settings::default()
            },
        }
    }

    fn record(&mut self, kind: Kind) -> crate::notifications::Notice {
        let mut event = Event::session(
            TerminalId::new(),
            Provider::Claude,
            PathBuf::from("/private/workspace"),
            Evidence {
                key: "private-evidence".into(),
                kind,
            },
        );
        event.content = Some(Content {
            conversation: "Private title".into(),
            preview: "Private conversation text".into(),
            request: None,
        });
        self.journal.record(event, false).unwrap().unwrap()
    }

    fn save_settings(&mut self, path: &Path) {
        self.settings = Settings::update(path, |settings| {
            *settings = self.settings.clone();
            Ok(())
        })
        .unwrap();
    }
}

/// An isolated HTTP peer for the production POST codec. Only tests can use
/// this transport, whose origin is always the listener's loopback address.
fn endpoint(status: &'static str, headers: &'static str) -> (Url, JoinHandle<Value>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let response = thread::spawn(move || {
        let stop = Instant::now() + HTTP_TIMEOUT;
        let (mut stream, _) = loop {
            match listener.accept() {
                Ok(peer) => break peer,
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < stop =>
                {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("fixture did not receive a POST: {error}"),
            }
        };
        stream.set_read_timeout(Some(HTTP_TIMEOUT)).unwrap();
        let mut input = BufReader::new(&mut stream);
        let mut line = String::new();
        input.read_line(&mut line).unwrap();
        assert_eq!(line, "POST / HTTP/1.1\r\n");
        let mut size = None;
        loop {
            line.clear();
            assert_ne!(input.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                size = Some(value.trim().parse().unwrap());
            }
        }
        let mut bytes = vec![0; size.unwrap()];
        input.read_exact(&mut bytes).unwrap();
        write!(
            stream,
            "HTTP/1.1 {status}\r\n{headers}Content-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    });
    (url, response)
}

fn local_http() -> Http {
    Http(ureq::Agent::new_with_config(Http::configuration().build()))
}

#[test]
fn delivers_one_minimal_alert_for_the_latest_unread_conversation() {
    let mut fixture = Fixture::new();
    let config = fixture._root.path().join("settings.json");
    fixture.save_settings(&config);
    fixture.record(Kind::Waiting); // startup backlog
    let now = Instant::now();
    let mut delivery = Delivery::default();
    let never = |_| panic!("unexpected delivery");
    let settings = &fixture.settings.clone();
    delivery
        .poll(|| now, &mut fixture.journal, settings, never)
        .unwrap();

    fixture.record(Kind::Waiting);
    delivery
        .poll(|| now, &mut fixture.journal, settings, never)
        .unwrap();
    let latest = fixture.record(Kind::Failed);
    let dismissed = fixture.record(Kind::Waiting);
    fixture.journal.acknowledge(dismissed.id).unwrap();
    fixture.record(Kind::Succeeded); // completion is another opt-in
    fixture.record(Kind::Interrupted);
    let (server, response) = endpoint("200 OK", "");
    let (phone, generation) = fixture.settings.selected_phone().unwrap();
    let topic = fixture
        .keys
        .notification_topic(phone, generation, &fixture.settings.server)
        .unwrap();
    delivery
        .poll(
            || now + COALESCE,
            &mut fixture.journal,
            &fixture.settings,
            |alert| {
                publish(
                    &config,
                    &fixture.settings,
                    &fixture.keys,
                    alert,
                    |_, topic, alert| local_http().post(&server, topic, alert),
                )
            },
        )
        .unwrap();
    assert_eq!(
        response.join().unwrap(),
        json!({
            "topic": topic,
            "title": "Cagents",
            "message": GENERIC,
            "click": format!("cagents://conversation/{}", latest.event.source_session.unwrap()),
        })
    );
    delivery
        .poll(
            || now + COALESCE + MIN_INTERVAL,
            &mut fixture.journal,
            settings,
            never,
        )
        .unwrap();
    assert!(
        fixture
            .journal
            .list()
            .unwrap()
            .iter()
            .any(|note| note.id == latest.id && !note.acknowledged)
    );

    fixture.settings.detail = Detail::Titles;
    fixture.settings.finished = true;
    fixture.save_settings(&config);
    let alert =
        Alert::from_event(fixture.record(Kind::Succeeded).event, &fixture.settings).unwrap();
    let (server, response) = endpoint("200 OK", "");
    publish(
        &config,
        &fixture.settings,
        &fixture.keys,
        alert,
        |_, topic, alert| local_http().post(&server, topic, alert),
    )
    .unwrap();
    let payload = response.join().unwrap();
    assert_eq!(payload["title"], "Private title");
    assert_eq!(payload["message"], GENERIC);
    assert!(!payload.to_string().contains("Private conversation text"));
}

#[test]
fn bounds_retries_rechecks_acknowledgement_and_waits_out_a_rate_limit() {
    let mut fixture = Fixture::new();
    let now = Instant::now();
    let mut delivery = Delivery::default();
    let never = |_| panic!("unexpected delivery");
    let settings = fixture.settings.clone();
    delivery
        .poll(|| now, &mut fixture.journal, &settings, never)
        .unwrap();
    fixture.record(Kind::Waiting);
    delivery
        .poll(|| now, &mut fixture.journal, &settings, never)
        .unwrap();
    let http = local_http();
    let mut at = now + COALESCE;
    for _ in 0..MAX_ATTEMPTS {
        let (server, response) = endpoint("503 Service Unavailable", "");
        delivery
            .poll(
                || at,
                &mut fixture.journal,
                &settings,
                |alert| http.post(&server, "fixture", alert),
            )
            .unwrap();
        response.join().unwrap();
        delivery
            .poll(
                || at + Duration::from_secs(1),
                &mut fixture.journal,
                &settings,
                never,
            )
            .unwrap();
        at = delivery.ready_at(at, &settings.server);
    }
    delivery
        .poll(|| at, &mut fixture.journal, &settings, never)
        .unwrap();

    let note = fixture.record(Kind::Failed);
    delivery
        .poll(|| at, &mut fixture.journal, &settings, never)
        .unwrap();
    let (server, response) = endpoint("429 Too Many Requests", "Retry-After: 45\r\n");
    let clock = Cell::new(at + COALESCE);
    let completed = clock.get() + HTTP_TIMEOUT;
    delivery
        .poll(
            || clock.get(),
            &mut fixture.journal,
            &settings,
            |alert| {
                let outcome = http.post(&server, "fixture", alert);
                clock.set(completed);
                outcome
            },
        )
        .unwrap();
    response.join().unwrap();
    let retry_at = completed + Duration::from_secs(45);
    assert_eq!(delivery.ready_at(completed, &settings.server), retry_at);
    let new_notice = fixture.record(Kind::Failed);
    delivery
        .poll(
            || completed + Duration::from_secs(30),
            &mut fixture.journal,
            &settings,
            never,
        )
        .unwrap();
    delivery
        .poll(
            || retry_at - Duration::from_secs(1),
            &mut fixture.journal,
            &settings,
            never,
        )
        .unwrap();
    let (server, response) = endpoint("200 OK", "");
    delivery
        .poll(
            || retry_at,
            &mut fixture.journal,
            &settings,
            |alert| http.post(&server, "fixture", alert),
        )
        .unwrap();
    assert_eq!(
        response.join().unwrap()["click"],
        format!(
            "cagents://conversation/{}",
            new_notice.event.source_session.unwrap(),
        )
    );
    assert!(
        fixture
            .journal
            .list()
            .unwrap()
            .iter()
            .any(|current| current.id == note.id && !current.acknowledged)
    );

    let at = at + Duration::from_secs(60);
    let note = fixture.record(Kind::Failed);
    delivery
        .poll(|| at, &mut fixture.journal, &settings, never)
        .unwrap();
    let (server, response) = endpoint("503 Service Unavailable", "");
    delivery
        .poll(
            || at + COALESCE,
            &mut fixture.journal,
            &settings,
            |alert| http.post(&server, "fixture", alert),
        )
        .unwrap();
    response.join().unwrap();
    fixture.journal.acknowledge(note.id).unwrap();
    delivery
        .poll(
            || at + COALESCE + MIN_INTERVAL,
            &mut fixture.journal,
            &settings,
            never,
        )
        .unwrap();
}

#[test]
fn an_alert_outlasts_a_lost_network_and_is_sent_once() {
    let mut fixture = Fixture::new();
    let start = Instant::now();
    let settings = fixture.settings.clone();
    let mut delivery = Delivery::default();
    let http = local_http();
    // Nothing listens there any more, so no connection is made.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let nowhere = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    drop(listener);
    delivery
        .poll(
            || start,
            &mut fixture.journal,
            &settings,
            |_| panic!("unexpected delivery"),
        )
        .unwrap();
    fixture.record(Kind::Waiting);
    let tried = Cell::new(0);
    // The network is away for ten minutes.
    for second in 0..600 {
        delivery
            .poll(
                || start + Duration::from_secs(second),
                &mut fixture.journal,
                &settings,
                |alert| {
                    tried.set(tried.get() + 1);
                    http.post(&nowhere, "fixture", alert)
                },
            )
            .unwrap();
    }
    assert!((10..20).contains(&tried.get()), "{} tries", tried.get());
    let sent = Cell::new(0);
    for second in 600..1200 {
        delivery
            .poll(
                || start + Duration::from_secs(second),
                &mut fixture.journal,
                &settings,
                |_| {
                    sent.set(sent.get() + 1);
                    Ok(())
                },
            )
            .unwrap();
    }
    assert_eq!(sent.get(), 1);
}

#[test]
fn relay_cooldown_follows_the_origin_across_settings_changes() {
    let mut delivery = Delivery::default();
    let now = Instant::now();
    let first = Url::parse("https://relay.example.org").unwrap();
    let second = Url::parse("https://other.example.org").unwrap();
    let retry = Duration::from_secs(45);
    delivery.throttle(&first, now, retry);
    delivery.reset();

    let second_ready = now + MIN_INTERVAL;
    assert_eq!(delivery.ready_at(now, &second), second_ready);
    delivery.throttle(&second, second_ready, Duration::ZERO);
    delivery.reset();
    assert_eq!(delivery.ready_at(second_ready, &first), now + retry);
}

#[test]
fn worker_starts_off_and_rechecks_opt_out_before_a_test() {
    let mut fixture = Fixture::new();
    let root = fixture._root.path();
    let settings = root.join("settings.json");
    let journal = root.join("agent-attention.sqlite3");
    let (tests, commands) = bounded(1);
    let (stop, stopping) = bounded(1);
    let handle = Handle(tests);
    let worker_settings = settings.clone();
    let (server, response) = endpoint("200 OK", "");
    let keys = fixture.keys.clone();
    let worker = thread::spawn(move || {
        let http = local_http();
        run(
            &worker_settings,
            &journal,
            commands,
            stopping,
            |settings, alert| {
                publish(
                    &worker_settings,
                    settings,
                    &keys,
                    alert,
                    |_, topic, alert| http.post(&server, topic, alert),
                )
            },
        );
    });
    let test = || handle.test().unwrap().recv_timeout(HTTP_TIMEOUT).unwrap();
    assert!(matches!(test(), TestOutcome::Unavailable(_)));
    let write = |settings_value: &Settings| {
        let mut file = tempfile::NamedTempFile::new_in(root).unwrap();
        serde_json::to_writer(&mut file, settings_value).unwrap();
        file.persist(&settings).unwrap();
    };
    write(&fixture.settings);
    assert_eq!(test(), TestOutcome::Sent);
    let payload = response.join().unwrap();
    assert_eq!(payload["title"], "Cagents");
    assert_eq!(payload["message"], "Mobile notifications are working");
    assert!(payload.get("click").is_none());
    fixture.settings.enabled = false;
    write(&fixture.settings);
    assert!(matches!(test(), TestOutcome::Unavailable(message) if message.contains("Enable")));
    stop.send(()).unwrap();
    worker.join().unwrap();
}

#[test]
fn worker_refuses_a_test_after_its_loaded_settings_are_disabled() {
    let mut fixture = Fixture::new();
    let config = fixture._root.path().join("settings.json");
    fixture.save_settings(&config);
    let journal = fixture._root.path().join("agent-attention.sqlite3");
    let (tests, commands) = bounded(1);
    let (stop, stopping) = bounded(1);
    let worker = thread::spawn(move || {
        let posted = Cell::new(false);
        run(&config, &journal, commands, stopping, |settings, alert| {
            // The worker has admitted the test but has not resolved its
            // destination. Disable delivery without removing the pairing.
            assert!(settings.enabled);
            Settings::update(&config, |settings| {
                settings.enabled = false;
                Ok(())
            })
            .unwrap();
            publish(&config, settings, &fixture.keys, alert, |_, _, _| {
                posted.set(true);
                Ok(())
            })
        });
        posted.into_inner()
    });
    let handle = Handle(tests);
    let outcome = handle.test().unwrap().recv_timeout(HTTP_TIMEOUT).unwrap();
    stop.send(()).unwrap();
    assert!(
        !worker.join().unwrap(),
        "stale settings reached the relay transport"
    );
    assert_eq!(
        outcome,
        TestOutcome::Unavailable("Mobile notification settings changed".into())
    );
}

#[test]
fn publish_refuses_saved_consent_after_the_same_phone_pairs_again() {
    let mut fixture = Fixture::new();
    let config = fixture._root.path().join("settings.json");
    fixture.save_settings(&config);
    let phone = fixture.keys.phones().unwrap().pop().unwrap();
    fixture.keys.remove_phone(&phone.key).unwrap();
    fixture
        .keys
        .add_phone(
            &phone.key,
            &phone.name,
            "/fixture/cagents daemon bridge --mobile",
        )
        .unwrap();
    let generation = fixture.keys.prepare_notification_phone(&phone.key).unwrap();
    assert_ne!(fixture.settings.phone_generation, Some(generation));

    let alert = Alert::from_event(fixture.record(Kind::Waiting).event, &fixture.settings).unwrap();
    let failure = publish(
        &config,
        &fixture.settings,
        &fixture.keys,
        alert,
        |_, _, _| panic!("the old selection reached the relay transport"),
    )
    .unwrap_err();
    assert_eq!(
        failure.message,
        NotificationTopicError::ConsentOutdated.message()
    );
}

#[test]
fn refuses_redirects_without_resending_the_topic() {
    let (server, response) = endpoint(
        "307 Temporary Redirect",
        "Location: http://127.0.0.1:1/refused\r\n",
    );
    let result = local_http().post(
        &server,
        "fixture",
        Alert {
            message: GENERIC,
            title: None,
            click: None,
        },
    );
    assert!(matches!(result, Err(Failure { retry: None, .. })));
    response.join().unwrap();
}

#[test]
fn resolver_refuses_a_connection_to_a_local_address() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let server = Url::parse(&format!("https://{}", listener.local_addr().unwrap())).unwrap();
    let result = Http::new().post(
        &server,
        "fixture",
        Alert {
            message: GENERIC,
            title: None,
            click: None,
        },
    );
    assert!(result.is_err());
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[test]
fn an_opt_out_and_reenable_discards_a_pending_retry() {
    let mut fixture = Fixture::new();
    let root = fixture._root.path();
    let config = root.join("settings.json");
    let journal = root.join("agent-attention.sqlite3");
    Settings::update(&config, |settings| {
        *settings = fixture.settings.clone();
        Ok(())
    })
    .unwrap();
    let (tests, commands) = bounded(1);
    let (stop, stopping) = bounded(1);
    let (sent, received) = bounded(4);
    let worker_config = config.clone();
    let worker = thread::spawn(move || {
        run(&worker_config, &journal, commands, stopping, |_, alert| {
            sent.try_send(alert.message).unwrap();
            if alert.message == GENERIC {
                return Err(Failure {
                    message: "fixture outage",
                    retry: Some(Duration::ZERO),
                    unreached: false,
                });
            }
            Ok(())
        });
    });
    // The explicit test answers after the daemon has read its initial journal
    // checkpoint. The following notice is fresh for this worker.
    let reply = Handle(tests.clone()).test().unwrap();
    assert_eq!(
        reply.recv_timeout(Duration::from_secs(20)).unwrap(),
        TestOutcome::Sent
    );
    assert_eq!(
        received.try_recv().unwrap(),
        "Mobile notifications are working"
    );
    fixture.record(Kind::Waiting);
    assert_eq!(
        received.recv_timeout(Duration::from_secs(20)).unwrap(),
        GENERIC
    );
    for enabled in [false, true] {
        Settings::update(&config, |settings| {
            settings.enabled = enabled;
            Ok(())
        })
        .unwrap();
    }
    assert_eq!(
        received.recv_timeout(MIN_INTERVAL + POLL * 2),
        Err(crossbeam_channel::RecvTimeoutError::Timeout)
    );
    stop.send(()).unwrap();
    worker.join().unwrap();
}

#[test]
fn settings_watch_wakes_for_initial_creation_and_atomic_opt_out() {
    let root = tempfile::tempdir().unwrap();
    let config = root
        .path()
        .join("config")
        .join("cagents")
        .join("notify.json");
    assert!(!Settings::load(&config).unwrap().enabled);
    let (wake, changes) = bounded(1);
    let failed = Arc::new(AtomicBool::new(false));
    let watching = watch_settings(&config, &wake, &failed).expect("watch the existing ancestor");

    Settings::update(&config, |settings| {
        settings.enabled = true;
        Ok(())
    })
    .unwrap();
    changes.recv_timeout(Duration::from_secs(20)).unwrap();
    assert!(Settings::load(&config).unwrap().enabled);

    // The worker reattaches to the newly created settings directory after
    // the ancestor wakes it. Use a fresh channel to discard that first edge.
    drop(watching);
    let (wake, changes) = bounded(1);
    let _watching = watch_settings(&config, &wake, &failed).expect("watch the settings directory");
    fs::set_permissions(&config, fs::Permissions::from_mode(0o644)).unwrap();
    changes.recv_timeout(Duration::from_secs(20)).unwrap();
    assert!(Settings::load(&config).is_err());
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    changes.recv_timeout(Duration::from_secs(20)).unwrap();
    assert!(Settings::load(&config).unwrap().enabled);

    Settings::update(&config, |settings| {
        settings.enabled = false;
        Ok(())
    })
    .unwrap();
    changes.recv_timeout(Duration::from_secs(20)).unwrap();
    assert!(!Settings::load(&config).unwrap().enabled);
}

#[test]
fn a_new_daemon_alerts_for_what_the_last_one_had_yet_to() {
    let mut fixture = Fixture::new();
    let settings = fixture.settings.clone();
    let covered_path = fixture._root.path().join("phone-relay.json");
    let now = Instant::now();
    let never = |_| panic!("unexpected delivery");
    assert_eq!(load_covered(&covered_path), None);
    fixture.record(Kind::Waiting); // what there was when alerts were turned on
    let mut delivery = Delivery::default();
    delivery
        .poll(|| now, &mut fixture.journal, &settings, never)
        .unwrap();
    let waiting = fixture.record(Kind::Waiting);
    delivery
        .poll(|| now, &mut fixture.journal, &settings, never)
        .unwrap();
    save_covered(&covered_path, delivery.covered().as_ref());

    // The daemon is killed before the alert goes.
    let restarted = || Delivery {
        resume: load_covered(&covered_path),
        ..Delivery::default()
    };
    let mut delivery = restarted();
    assert!(delivery.resume.is_some());
    for _ in 0..2 {
        delivery
            .poll(|| now, &mut fixture.journal, &settings, never)
            .unwrap();
    }
    let sent = Cell::new(None);
    delivery
        .poll(
            || now + COALESCE,
            &mut fixture.journal,
            &settings,
            |alert| {
                sent.set(alert.click);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(
        sent.take(),
        Some(format!(
            "cagents://conversation/{}",
            waiting.event.source_session.unwrap()
        ))
    );
    save_covered(&covered_path, delivery.covered().as_ref());

    // Another start has nothing left to send.
    let mut delivery = restarted();
    for at in [now, now, now + COALESCE] {
        delivery
            .poll(|| at, &mut fixture.journal, &settings, never)
            .unwrap();
    }
    // Pre-lineage files written as a bare ordinal still load cleanly.
    write_private(&covered_path, b"7").unwrap();
    assert_eq!(
        load_covered(&covered_path),
        Some(Covered {
            through: 7,
            lineage: None,
        })
    );
    save_covered(&covered_path, None);
    assert_eq!(load_covered(&covered_path), None);
}

/// A journal whose unread-event read fails after `latest_ordinal` succeeds,
/// as a busy database can during a poll.
struct UnreadEventsFail<'a>(&'a mut Journal);

impl Attention for UnreadEventsFail<'_> {
    fn lineage(&mut self) -> rusqlite::Result<Option<String>> {
        self.0.lineage()
    }

    fn latest_ordinal(&mut self) -> rusqlite::Result<i64> {
        self.0.latest_ordinal()
    }

    fn sequence_watermark(&mut self) -> rusqlite::Result<i64> {
        self.0.sequence_watermark()
    }

    fn old_through(&mut self, after: i64) -> rusqlite::Result<i64> {
        self.0.old_through(after)
    }

    fn unread_events_since(&mut self, _: i64, _: i64) -> rusqlite::Result<Vec<String>> {
        Err(rusqlite::Error::QueryReturnedNoRows)
    }
}

/// A journal whose `old_through` read fails on the first startup pass.
struct OldThroughFail<'a>(&'a mut Journal);

impl Attention for OldThroughFail<'_> {
    fn lineage(&mut self) -> rusqlite::Result<Option<String>> {
        self.0.lineage()
    }

    fn latest_ordinal(&mut self) -> rusqlite::Result<i64> {
        self.0.latest_ordinal()
    }

    fn sequence_watermark(&mut self) -> rusqlite::Result<i64> {
        self.0.sequence_watermark()
    }

    fn old_through(&mut self, _: i64) -> rusqlite::Result<i64> {
        Err(rusqlite::Error::QueryReturnedNoRows)
    }

    fn unread_events_since(&mut self, after: i64, through: i64) -> rusqlite::Result<Vec<String>> {
        self.0.unread_events_since(after, through)
    }
}

fn record_notice(journal: &mut Journal, kind: Kind) -> crate::notifications::Notice {
    let event = Event::session(
        TerminalId::new(),
        Provider::Claude,
        PathBuf::from("/private/workspace"),
        Evidence {
            key: "evidence".into(),
            kind,
        },
    );
    journal.record(event, false).unwrap().unwrap()
}

/// Corrupts the secondary `attention_notices_ordinal` index page and notes the
/// damage so `Journal::open_or_repair` salvages all surviving rows and lineage
/// onto a new inode.
fn corrupt_ordinal_index(path: &Path) {
    let db = rusqlite::Connection::open(path).unwrap();
    db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    let page: usize = db
        .query_row(
            "SELECT rootpage FROM sqlite_schema WHERE name = 'attention_notices_ordinal'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    drop(db);
    let mut bytes = fs::read(path).unwrap();
    let page_size = usize::from(u16::from_be_bytes([bytes[16], bytes[17]]));
    let offset = (page - 1) * page_size;
    bytes[offset..offset + 512].fill(0xff);
    fs::write(path, &bytes).unwrap();
    crate::damaged_database::note(path);
}

/// Replaces the main journal file with corrupt bytes and removes any
/// uncheckpointed WAL/SHM sidecars so SQLite cannot read page 1 from a
/// lingering WAL held across an open read-only connection.
fn corrupt_unrecoverable(path: &Path, payload: &[u8]) {
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let _ = fs::remove_file(PathBuf::from(sidecar));
    }
    fs::write(path, payload).unwrap();
}

#[test]
fn reopens_and_delivers_after_live_journal_replacement() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("agent-attention.sqlite3");
    let settings = Settings {
        enabled: true,
        ..Settings::default()
    };
    let start = Instant::now();
    let mut delivery = Delivery::default();
    let mut reader = Reader::default();

    // Ordinal 1 is startup backlog, ordinal 2 is delivered.
    let mut writer = Journal::open(&path).unwrap();
    record_notice(&mut writer, Kind::Waiting);
    let opened = reader.at(&path).unwrap();
    assert!(!opened.replaced);
    delivery
        .poll(
            || start,
            opened.journal,
            &settings,
            |_| panic!("startup backlog must not deliver"),
        )
        .unwrap();
    record_notice(&mut writer, Kind::Waiting);
    let opened = reader.at(&path).unwrap();
    assert!(!opened.replaced);
    delivery
        .poll(
            || start,
            opened.journal,
            &settings,
            |_| panic!("still coalescing"),
        )
        .unwrap();
    let sent = Cell::new(0usize);
    let first_sent_at = start + COALESCE;
    let opened = reader.at(&path).unwrap();
    assert!(!opened.replaced);
    delivery
        .poll(
            || first_sent_at,
            opened.journal,
            &settings,
            |_| {
                sent.set(sent.get() + 1);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(sent.get(), 1);
    assert_eq!(delivery.through, Some(2));

    // 1. Salvaged replacement (same lineage, `latest >= through`): corrupt an
    // index page so `open_or_repair` swaps the inode while retaining all rows.
    drop(writer);
    corrupt_ordinal_index(&path);
    let mut writer = Journal::open_or_repair(&path).unwrap();
    let opened = reader.at(&path).unwrap();
    assert!(opened.replaced);
    assert!(!opened.lineage_changed);
    assert!(opened.journal.latest_ordinal().unwrap() >= 2);
    delivery.journal_replaced(opened.lineage_changed);

    // Already-delivered notices must not duplicate after salvaged replacement.
    let after_salvage = first_sent_at + MIN_INTERVAL;
    delivery
        .poll(
            || after_salvage,
            opened.journal,
            &settings,
            |_| panic!("salvaged notices must not re-deliver"),
        )
        .unwrap();
    let opened = reader.at(&path).unwrap();
    assert!(!opened.replaced);
    delivery
        .poll(
            || after_salvage + COALESCE,
            opened.journal,
            &settings,
            |_| panic!("salvaged notices must not re-deliver"),
        )
        .unwrap();

    // New ordinal 3 on the salvaged journal delivers normally.
    record_notice(&mut writer, Kind::Failed);
    let third_at = after_salvage + COALESCE + MIN_INTERVAL;
    let opened = reader.at(&path).unwrap();
    assert!(!opened.replaced);
    delivery
        .poll(
            || third_at,
            opened.journal,
            &settings,
            |_| panic!("coalescing ordinal 3"),
        )
        .unwrap();
    let opened = reader.at(&path).unwrap();
    assert!(!opened.replaced);
    delivery
        .poll(
            || third_at + COALESCE,
            opened.journal,
            &settings,
            |_| {
                sent.set(sent.get() + 1);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(sent.get(), 2);
    assert_eq!(delivery.through, Some(3));
    drop(writer);

    // 2. Empty rebuild (`latest < through`) with transient errors both before
    // reopen (`Reader::reset`) and mid-poll (`unread_events_since` failure):
    // `Reader` retains the pre-replace inode and lineage across `reset`,
    // `Delivery` keeps replacement latched across the failed poll, and ordinal
    // 1 on the rebuilt journal delivers once reads succeed.
    reader.reset();
    corrupt_unrecoverable(&path, b"unrecoverable corrupt header");
    assert!(reader.at(&path).is_err());
    reader.reset();

    let mut rebuilt = Journal::open_or_repair(&path).unwrap();
    // Notice arrives at ordinal 1 before the next poll (1 < through == 3).
    record_notice(&mut rebuilt, Kind::Waiting);

    let rebuilt_at = third_at + COALESCE + MIN_INTERVAL;
    let opened = reader.at(&path).unwrap();
    assert!(opened.replaced);
    assert!(opened.lineage_changed);
    assert_eq!(opened.journal.latest_ordinal().unwrap(), 1);
    delivery.journal_replaced(opened.lineage_changed);
    assert!(
        delivery
            .poll(
                || rebuilt_at,
                &mut UnreadEventsFail(opened.journal),
                &settings,
                |_| panic!("failed read must not deliver"),
            )
            .is_err()
    );
    // Just as `run()` does after a read error: close connection, keep identity.
    reader.reset();

    // Reopening the same rebuilt inode reports `replaced == false`, yet the
    // latched replacement flag still resets `through` and delivers ordinal 1.
    let opened = reader.at(&path).unwrap();
    assert!(!opened.replaced);
    delivery
        .poll(
            || rebuilt_at,
            opened.journal,
            &settings,
            |_| panic!("coalescing ordinal 1"),
        )
        .unwrap();
    assert_eq!(delivery.through, Some(0));
    let opened = reader.at(&path).unwrap();
    assert!(!opened.replaced);
    delivery
        .poll(
            || rebuilt_at + COALESCE,
            opened.journal,
            &settings,
            |_| {
                sent.set(sent.get() + 1);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(sent.get(), 3);
    assert_eq!(delivery.through, Some(1));

    // 3. Empty rebuild polled while still empty (`latest == 0 < through`):
    // advance `through` to 2, rebuild empty, verify `through` resets to 0,
    // and then deliver ordinal 1 when it arrives.
    record_notice(&mut rebuilt, Kind::Waiting);
    let second_rebuilt_at = rebuilt_at + COALESCE + MIN_INTERVAL;
    let opened = reader.at(&path).unwrap();
    delivery
        .poll(
            || second_rebuilt_at,
            opened.journal,
            &settings,
            |_| panic!("coalescing ordinal 2"),
        )
        .unwrap();
    let opened = reader.at(&path).unwrap();
    delivery
        .poll(
            || second_rebuilt_at + COALESCE,
            opened.journal,
            &settings,
            |_| {
                sent.set(sent.get() + 1);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(sent.get(), 4);
    assert_eq!(delivery.through, Some(2));
    drop(rebuilt);

    corrupt_unrecoverable(&path, b"second corrupt header");
    let mut rebuilt_empty = Journal::open_or_repair(&path).unwrap();
    let opened = reader.at(&path).unwrap();
    assert!(opened.replaced);
    assert!(opened.lineage_changed);
    assert_eq!(opened.journal.latest_ordinal().unwrap(), 0);
    delivery.journal_replaced(opened.lineage_changed);
    let empty_at = second_rebuilt_at + COALESCE + MIN_INTERVAL;
    delivery
        .poll(
            || empty_at,
            opened.journal,
            &settings,
            |_| panic!("empty rebuilt journal must not deliver"),
        )
        .unwrap();
    assert_eq!(delivery.through, Some(0));

    record_notice(&mut rebuilt_empty, Kind::Waiting);
    let opened = reader.at(&path).unwrap();
    assert!(!opened.replaced);
    delivery
        .poll(
            || empty_at,
            opened.journal,
            &settings,
            |_| panic!("coalescing rebuilt ordinal 1"),
        )
        .unwrap();
    let opened = reader.at(&path).unwrap();
    delivery
        .poll(
            || empty_at + COALESCE,
            opened.journal,
            &settings,
            |_| {
                sent.set(sent.get() + 1);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(sent.get(), 5);
    assert_eq!(delivery.through, Some(1));
}

#[test]
fn empty_rebuild_with_ordinals_at_or_above_through_delivers_new_alerts() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("agent-attention.sqlite3");
    let settings = Settings {
        enabled: true,
        ..Settings::default()
    };
    let start = Instant::now();
    let sent = Cell::new(0usize);
    let never = |_| panic!("unexpected delivery");
    let count = |_| {
        sent.set(sent.get() + 1);
        Ok(())
    };
    let mut delivery = Delivery::default();
    let mut reader = Reader::default();

    let mut writer = Journal::open(&path).unwrap();
    record_notice(&mut writer, Kind::Waiting); // ordinal 1 (backlog)
    let opened = reader.at(&path).unwrap();
    delivery
        .poll(|| start, opened.journal, &settings, never)
        .unwrap();
    record_notice(&mut writer, Kind::Waiting); // ordinal 2
    let opened = reader.at(&path).unwrap();
    delivery
        .poll(|| start, opened.journal, &settings, never)
        .unwrap();
    let first_sent = start + COALESCE;
    let opened = reader.at(&path).unwrap();
    delivery
        .poll(|| first_sent, opened.journal, &settings, count)
        .unwrap();
    assert_eq!(sent.get(), 1);
    assert_eq!(delivery.through, Some(2));
    drop(writer);

    // Case 1: empty rebuild where `latest == through` (2 new notices before poll).
    corrupt_unrecoverable(&path, b"corrupt header equal through");
    let mut rebuilt = Journal::open_or_repair(&path).unwrap();
    record_notice(&mut rebuilt, Kind::Waiting);
    record_notice(&mut rebuilt, Kind::Waiting);
    let equal_at = first_sent + MIN_INTERVAL;
    let opened = reader.at(&path).unwrap();
    assert!(opened.replaced);
    assert!(opened.lineage_changed);
    assert_eq!(opened.journal.latest_ordinal().unwrap(), 2);
    delivery.journal_replaced(opened.lineage_changed);
    delivery
        .poll(|| equal_at, opened.journal, &settings, never)
        .unwrap();
    assert_eq!(delivery.through, Some(0));
    let opened = reader.at(&path).unwrap();
    delivery
        .poll(|| equal_at + COALESCE, opened.journal, &settings, count)
        .unwrap();
    assert_eq!(sent.get(), 2);
    assert_eq!(delivery.through, Some(2));
    drop(rebuilt);

    // Case 2: empty rebuild where `latest > through` (3 > 2) and the trailing
    // ordinal 3 is non-alertable (`Interrupted`), while ordinals 1 and 2 wait.
    corrupt_unrecoverable(&path, b"corrupt header above through");
    let mut rebuilt = Journal::open_or_repair(&path).unwrap();
    record_notice(&mut rebuilt, Kind::Waiting);
    record_notice(&mut rebuilt, Kind::Waiting);
    record_notice(&mut rebuilt, Kind::Interrupted);
    let above_at = equal_at + COALESCE + MIN_INTERVAL;
    let opened = reader.at(&path).unwrap();
    assert!(opened.replaced);
    assert!(opened.lineage_changed);
    assert_eq!(opened.journal.latest_ordinal().unwrap(), 3);
    delivery.journal_replaced(opened.lineage_changed);
    delivery
        .poll(|| above_at, opened.journal, &settings, never)
        .unwrap();
    assert_eq!(delivery.through, Some(0));
    let opened = reader.at(&path).unwrap();
    delivery
        .poll(|| above_at + COALESCE, opened.journal, &settings, count)
        .unwrap();
    assert_eq!(sent.get(), 3);
    assert_eq!(delivery.through, Some(3));
}

#[test]
fn salvaged_replacement_after_tail_retirement_does_not_redeliver() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("agent-attention.sqlite3");
    let settings = Settings {
        enabled: true,
        ..Settings::default()
    };
    let start = Instant::now();
    let sent = Cell::new(0usize);
    let never = |_| panic!("unexpected delivery");
    let count = |_| {
        sent.set(sent.get() + 1);
        Ok(())
    };
    let mut delivery = Delivery::default();
    let mut reader = Reader::default();

    let mut writer = Journal::open(&path).unwrap();
    record_notice(&mut writer, Kind::Waiting); // ordinal 1 (backlog)
    let opened = reader.at(&path).unwrap();
    delivery
        .poll(|| start, opened.journal, &settings, never)
        .unwrap();

    record_notice(&mut writer, Kind::Waiting); // ordinal 2 (stays unread)
    let opened = reader.at(&path).unwrap();
    delivery
        .poll(|| start, opened.journal, &settings, never)
        .unwrap();
    let second_sent = start + COALESCE;
    let opened = reader.at(&path).unwrap();
    delivery
        .poll(|| second_sent, opened.journal, &settings, count)
        .unwrap();
    assert_eq!(sent.get(), 1);

    let third = record_notice(&mut writer, Kind::Waiting); // ordinal 3
    let third_at = second_sent + MIN_INTERVAL;
    let opened = reader.at(&path).unwrap();
    delivery
        .poll(|| third_at, opened.journal, &settings, never)
        .unwrap();
    let third_sent = third_at + COALESCE;
    let opened = reader.at(&path).unwrap();
    delivery
        .poll(|| third_sent, opened.journal, &settings, count)
        .unwrap();
    assert_eq!(sent.get(), 2);
    assert_eq!(delivery.through, Some(3));

    // Retire the highest-ordinal session so `latest_ordinal` drops to 2 (< 3)
    // while `sequence_watermark` stays 3, then salvage onto a new inode.
    writer.retire(third.event.target()).unwrap();
    drop(writer);
    corrupt_ordinal_index(&path);
    let mut writer = Journal::open_or_repair(&path).unwrap();

    let after_salvage = third_sent + MIN_INTERVAL;
    let opened = reader.at(&path).unwrap();
    assert!(opened.replaced);
    assert!(!opened.lineage_changed);
    assert_eq!(opened.journal.latest_ordinal().unwrap(), 2);
    assert_eq!(opened.journal.sequence_watermark().unwrap(), 3);
    delivery.journal_replaced(opened.lineage_changed);
    delivery
        .poll(
            || after_salvage,
            opened.journal,
            &settings,
            |_| panic!("unread ordinal 2 must not re-deliver after salvage"),
        )
        .unwrap();
    let opened = reader.at(&path).unwrap();
    delivery
        .poll(
            || after_salvage + COALESCE,
            opened.journal,
            &settings,
            |_| panic!("unread ordinal 2 must not re-deliver after salvage"),
        )
        .unwrap();
    assert_eq!(delivery.through, Some(3));

    // Ordinal 4 still delivers normally.
    record_notice(&mut writer, Kind::Failed);
    let fourth_at = after_salvage + COALESCE + MIN_INTERVAL;
    let opened = reader.at(&path).unwrap();
    delivery
        .poll(|| fourth_at, opened.journal, &settings, never)
        .unwrap();
    let opened = reader.at(&path).unwrap();
    delivery
        .poll(|| fourth_at + COALESCE, opened.journal, &settings, count)
        .unwrap();
    assert_eq!(sent.get(), 3);
    assert_eq!(delivery.through, Some(4));
}

#[test]
fn first_pass_failure_then_live_rebuild_delivers_rebuilt_notice() {
    for legacy_saved in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("agent-attention.sqlite3");
        let covered_path = root.path().join("phone-relay.json");
        let settings = Settings {
            enabled: true,
            ..Settings::default()
        };
        let mut writer = Journal::open(&path).unwrap();
        record_notice(&mut writer, Kind::Waiting);
        record_notice(&mut writer, Kind::Waiting);
        let old_lineage = writer.lineage().unwrap();
        assert!(old_lineage.is_some());
        if legacy_saved {
            write_private(&covered_path, b"2").unwrap();
        } else {
            save_covered(
                &covered_path,
                Some(&Covered {
                    through: 2,
                    lineage: old_lineage,
                }),
            );
        }

        // Restarted worker (`through == None`) fails its first pass after
        // opening the old journal, then the journal is rebuilt live with new
        // ordinal 1 before the second pass.
        let mut delivery = Delivery {
            resume: load_covered(&covered_path),
            ..Delivery::default()
        };
        let mut reader = Reader::default();
        let start = Instant::now();
        let never = |_| panic!("unexpected delivery");
        let opened = reader.at(&path).unwrap();
        assert!(!opened.replaced);
        assert!(
            delivery
                .poll(
                    || start,
                    &mut OldThroughFail(opened.journal),
                    &settings,
                    never,
                )
                .is_err()
        );
        assert_eq!(delivery.through, None);
        reader.reset();
        drop(writer);

        corrupt_unrecoverable(&path, b"unrecoverable header during startup");
        let mut rebuilt = Journal::open_or_repair(&path).unwrap();
        record_notice(&mut rebuilt, Kind::Waiting);

        let opened = reader.at(&path).unwrap();
        assert!(opened.replaced);
        assert!(opened.lineage_changed);
        delivery.journal_replaced(opened.lineage_changed);
        delivery
            .poll(|| start, opened.journal, &settings, never)
            .unwrap();
        assert_eq!(delivery.through, Some(0));

        let opened = reader.at(&path).unwrap();
        delivery
            .poll(|| start, opened.journal, &settings, never)
            .unwrap();
        let sent = Cell::new(0usize);
        let count = |_| {
            sent.set(sent.get() + 1);
            Ok(())
        };
        let opened = reader.at(&path).unwrap();
        delivery
            .poll(|| start + COALESCE, opened.journal, &settings, count)
            .unwrap();
        assert_eq!(sent.get(), 1, "legacy_saved={legacy_saved}");
        assert_eq!(delivery.through, Some(1));
    }
}

#[test]
fn replacement_while_batch_is_active_handles_salvage_and_rebuild() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("agent-attention.sqlite3");
    let settings = Settings {
        enabled: true,
        ..Settings::default()
    };
    let start = Instant::now();
    let sent = Cell::new(0usize);
    let never = |_| panic!("unexpected delivery");
    let count = |_| {
        sent.set(sent.get() + 1);
        Ok(())
    };
    let mut delivery = Delivery::default();
    let mut reader = Reader::default();

    let mut writer = Journal::open(&path).unwrap();
    record_notice(&mut writer, Kind::Waiting); // ordinal 1 (backlog)
    let opened = reader.at(&path).unwrap();
    delivery
        .poll(|| start, opened.journal, &settings, never)
        .unwrap();
    record_notice(&mut writer, Kind::Waiting); // ordinal 2 (delivered)
    let opened = reader.at(&path).unwrap();
    delivery
        .poll(|| start, opened.journal, &settings, never)
        .unwrap();
    let first_sent = start + COALESCE;
    let opened = reader.at(&path).unwrap();
    delivery
        .poll(|| first_sent, opened.journal, &settings, count)
        .unwrap();
    assert_eq!(sent.get(), 1);

    // 1. Start coalescing ordinal 3 so `delivery.batch` is active, then
    // perform a salvaged replacement; the active batch stays intact.
    record_notice(&mut writer, Kind::Waiting); // ordinal 3
    let third_at = first_sent + MIN_INTERVAL;
    let opened = reader.at(&path).unwrap();
    delivery
        .poll(|| third_at, opened.journal, &settings, never)
        .unwrap();
    assert!(delivery.batch.is_some());
    drop(writer);

    corrupt_ordinal_index(&path);
    let mut writer = Journal::open_or_repair(&path).unwrap();
    let opened = reader.at(&path).unwrap();
    assert!(opened.replaced);
    assert!(!opened.lineage_changed);
    delivery.journal_replaced(opened.lineage_changed);
    delivery
        .poll(|| third_at + COALESCE, opened.journal, &settings, count)
        .unwrap();
    assert_eq!(sent.get(), 2);
    assert_eq!(delivery.through, Some(3));

    // 2. Start coalescing ordinal 4 so `delivery.batch` is active, then perform
    // an empty rebuild with rebuilt ordinal 1 and advance past `MAX_AGE`: the
    // stale expired batch from the replaced lineage must not advance `through`.
    record_notice(&mut writer, Kind::Waiting); // ordinal 4
    let fourth_at = third_at + COALESCE + MIN_INTERVAL;
    let opened = reader.at(&path).unwrap();
    delivery
        .poll(|| fourth_at, opened.journal, &settings, never)
        .unwrap();
    assert!(delivery.batch.is_some());
    drop(writer);

    corrupt_unrecoverable(&path, b"corrupt during active batch");
    let mut rebuilt = Journal::open_or_repair(&path).unwrap();
    record_notice(&mut rebuilt, Kind::Waiting); // rebuilt ordinal 1

    let after_expiry = fourth_at + MAX_AGE + Duration::from_secs(1);
    let opened = reader.at(&path).unwrap();
    assert!(opened.replaced);
    assert!(opened.lineage_changed);
    delivery.journal_replaced(opened.lineage_changed);
    delivery
        .poll(|| after_expiry, opened.journal, &settings, never)
        .unwrap();
    assert_eq!(delivery.through, Some(0));
    let opened = reader.at(&path).unwrap();
    delivery
        .poll(|| after_expiry + COALESCE, opened.journal, &settings, count)
        .unwrap();
    assert_eq!(sent.get(), 3);
    assert_eq!(delivery.through, Some(1));
}

#[test]
fn pre_lineage_journal_rebuilt_empty_delivers_rebuilt_notice() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("agent-attention.sqlite3");
    let covered_path = root.path().join("phone-relay.json");
    let settings = Settings {
        enabled: true,
        ..Settings::default()
    };
    let start = Instant::now();
    let sent = Cell::new(0usize);
    let never = |_| panic!("unexpected delivery");
    let count = |_| {
        sent.set(sent.get() + 1);
        Ok(())
    };

    // Create a pre-lineage DB (`attention_lineage` absent) with ordinals 1..=2.
    let mut writer = Journal::open(&path).unwrap();
    record_notice(&mut writer, Kind::Waiting);
    record_notice(&mut writer, Kind::Waiting);
    drop(writer);
    {
        let db = rusqlite::Connection::open(&path).unwrap();
        db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
        db.execute_batch("DROP TABLE attention_lineage").unwrap();
    }

    // 1. Live case: reader opens pre-lineage DB (`lineage == None`), then
    // `open_or_repair` rebuilds it empty with a new `attention_lineage` and
    // ordinal 1 arrives (`watermark == 1 < through == 2`).
    let mut reader = Reader::default();
    let mut delivery = Delivery::default();
    let opened = reader.at(&path).unwrap();
    assert!(!opened.replaced);
    assert!(!opened.lineage_changed);
    assert_eq!(opened.journal.lineage().unwrap(), None);
    delivery
        .poll(|| start, opened.journal, &settings, never)
        .unwrap();
    assert_eq!(delivery.through, Some(2));
    assert_eq!(delivery.lineage, None);

    corrupt_unrecoverable(&path, b"corrupt pre-lineage header");
    let mut rebuilt = Journal::open_or_repair(&path).unwrap();
    record_notice(&mut rebuilt, Kind::Waiting); // rebuilt ordinal 1

    let rebuilt_at = start + MIN_INTERVAL;
    let opened = reader.at(&path).unwrap();
    assert!(opened.replaced);
    assert!(!opened.lineage_changed);
    assert!(opened.journal.lineage().unwrap().is_some());
    delivery.journal_replaced(opened.lineage_changed);
    delivery
        .poll(|| rebuilt_at, opened.journal, &settings, never)
        .unwrap();
    assert_eq!(delivery.through, Some(0));
    assert!(delivery.lineage.is_some());

    let opened = reader.at(&path).unwrap();
    delivery
        .poll(|| rebuilt_at + COALESCE, opened.journal, &settings, count)
        .unwrap();
    assert_eq!(sent.get(), 1);
    assert_eq!(delivery.through, Some(1));

    // 2. Startup case: pre-lineage `phone-relay.json` (`through == 2`,
    // `lineage == None`) starts against the already-rebuilt DB (`watermark == 1`,
    // `current_lineage.is_some()`).
    write_private(&covered_path, b"2").unwrap();
    let mut restarted = Delivery {
        resume: load_covered(&covered_path),
        ..Delivery::default()
    };
    let opened = reader.at(&path).unwrap();
    restarted
        .poll(|| start, opened.journal, &settings, never)
        .unwrap();
    assert_eq!(restarted.through, Some(0));
    let opened = reader.at(&path).unwrap();
    restarted
        .poll(|| start, opened.journal, &settings, never)
        .unwrap();
    let opened = reader.at(&path).unwrap();
    restarted
        .poll(|| start + COALESCE, opened.journal, &settings, count)
        .unwrap();
    assert_eq!(sent.get(), 2);
    assert_eq!(restarted.through, Some(1));
}

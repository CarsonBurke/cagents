use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
};

use p256::ecdsa::{Signature, VerifyingKey, signature::Verifier as _};
use tempfile::TempDir;

use super::{super::phone_watch::Seen, *};
use crate::{
    agent::Provider,
    model::TerminalId,
    notifications::{Evidence, Notice},
};

fn decode(text: &str) -> Vec<u8> {
    BASE64
        .decode(text.split_whitespace().collect::<String>())
        .unwrap()
}

/// RFC 8291, Appendix A: the example message, encrypted with its fixed
/// sender key and salt, is exactly the published result.
#[test]
fn encrypts_the_rfc_8291_example_exactly() {
    let plaintext = decode("V2hlbiBJIGdyb3cgdXAsIEkgd2FudCB0byBiZSBhIHdhdGVybWVsb24");
    let sender =
        p256::SecretKey::from_slice(&decode("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw"))
            .unwrap();
    let receiver: [u8; 65] = decode(
        "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcx
         aOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
    )
    .try_into()
    .unwrap();
    let auth: [u8; 16] = decode("BTBZMqHH6r4Tts7J_aSIgg").try_into().unwrap();
    let salt: [u8; 16] = decode("DGv6ra1nlYgDCS1FRnbzlw").try_into().unwrap();
    let body = encrypt(&receiver, &auth, &plaintext, &sender, salt).unwrap();
    let header = decode(
        "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z 9KsN6nGRTbVYI_c7VJSPQTBtkgcy27ml
         mlMoZIIgDll6e3vCYLocInmYWAmS6Tlz AC8wEqKK6PBru3jl7A8",
    );
    let ciphertext = decode(
        "8pfeW0KbunFT06SuDKoJH9Ql87S1QUrd irN6GcG7sFz1y1sqLgVi1VhjVkHsUoEs
         bI_0LpXMuGvnzQ",
    );
    assert_eq!(header.len(), 86);
    assert_eq!(body, [header, ciphertext].concat());
    assert_eq!(decrypt(&body), plaintext);
}

/// The RFC 8291 example's receiver, to which the tests' registrations
/// encrypt.
const RECEIVER_SECRET: &str = "q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94";

/// What the phone reads from a wake encrypted to [`RECEIVER_SECRET`].
fn decrypt(body: &[u8]) -> Vec<u8> {
    use aes_gcm::{Aes128Gcm, KeyInit, aead::Aead};
    use p256::elliptic_curve::sec1::ToSec1Point as _;

    let receiver = p256::SecretKey::from_slice(&decode(RECEIVER_SECRET)).unwrap();
    let auth = decode("BTBZMqHH6r4Tts7J_aSIgg");
    let (salt, rest) = body.split_at(16);
    assert_eq!(rest[4], 65);
    let sender = &rest[5..70];
    let shared = p256::ecdh::diffie_hellman(
        receiver.to_nonzero_scalar(),
        p256::PublicKey::from_sec1_bytes(sender)
            .unwrap()
            .as_affine(),
    );
    let info = [
        &b"WebPush: info\0"[..],
        receiver.public_key().to_sec1_point(false).as_bytes(),
        sender,
    ]
    .concat();
    let mut ikm = [0u8; 32];
    hkdf::Hkdf::<sha2::Sha256>::new(Some(&auth), shared.raw_secret_bytes())
        .expand(&info, &mut ikm)
        .unwrap();
    let content = hkdf::Hkdf::<sha2::Sha256>::new(Some(salt), &ikm);
    let (mut cek, mut nonce) = ([0u8; 16], [0u8; 12]);
    content
        .expand(b"Content-Encoding: aes128gcm\0", &mut cek)
        .unwrap();
    content
        .expand(b"Content-Encoding: nonce\0", &mut nonce)
        .unwrap();
    let mut record = Aes128Gcm::new(&cek.into())
        .decrypt(&nonce.into(), &rest[70..])
        .unwrap();
    assert_eq!(record.pop(), Some(2), "the only record is the last");
    record
}

#[test]
fn the_vapid_authorization_is_a_token_signed_by_the_computers_key() {
    let key = p256::SecretKey::from_slice(&[3; 32]).unwrap();
    let endpoint = Url::parse("https://fcm.googleapis.com/fcm/send/token:abc").unwrap();
    let header = vapid_authorization(&key, &endpoint, 1_000);
    let (token, public) = header
        .strip_prefix("vapid t=")
        .unwrap()
        .split_once(", k=")
        .unwrap();
    let verifying = VerifyingKey::from_sec1_bytes(&decode(public)).unwrap();
    assert_eq!(
        &verifying,
        p256::ecdsa::SigningKey::from(&key).verifying_key()
    );
    let (signed, signature) = token.rsplit_once('.').unwrap();
    let signature = Signature::from_slice(&decode(signature)).unwrap();
    verifying.verify(signed.as_bytes(), &signature).unwrap();
    let (head, claims) = signed.split_once('.').unwrap();
    assert_eq!(decode(head), br#"{"typ":"JWT","alg":"ES256"}"#);
    let claims: serde_json::Value = serde_json::from_slice(&decode(claims)).unwrap();
    assert_eq!(
        claims,
        serde_json::json!({
            "aud": "https://fcm.googleapis.com",
            "exp": 1_000 + 12 * 60 * 60,
            "sub": "mailto:push@cagents.invalid",
        })
    );
}

struct Fixture {
    _root: TempDir,
    journal: Journal,
    phone: Enrolment,
    /// The urgency of each wake sent, in order.
    urgencies: Vec<Urgency>,
    /// The phones watching their notices at each pass.
    watching: Watching,
    began: Instant,
}

/// The time of day a [`Fixture`] began at.
const BEGAN: u64 = 1_800_000_000;

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let journal = Journal::open(&root.path().join("agent-attention.sqlite3")).unwrap();
        Self {
            _root: root,
            journal,
            phone: enrolment("https://fcm.googleapis.com/fcm/send/phone"),
            urgencies: Vec::new(),
            watching: Watching::default(),
            began: Instant::now(),
        }
    }

    fn record(&mut self, kind: Kind) -> Notice {
        record(&mut self.journal, kind)
    }

    /// One pass at `now`, returning the wakes it sent and the registrations
    /// it dropped.
    fn poll(
        &mut self,
        wakes: &mut Wakes,
        now: Instant,
        finished: bool,
        mut answer: impl FnMut(Wake) -> Result<(), Failure>,
    ) -> (Vec<Wake>, Vec<Enrolment>) {
        let mut sent = Vec::new();
        let wall = BEGAN + now.saturating_duration_since(self.began).as_secs();
        let urgencies = &mut self.urgencies;
        let gone = wakes
            .poll(
                now,
                wall,
                &mut self.journal,
                std::slice::from_ref(&self.phone),
                finished,
                &self.watching,
                |_, wake, urgency| {
                    sent.push(wake);
                    urgencies.push(urgency);
                    answer(wake)
                },
            )
            .unwrap();
        (sent, gone)
    }
}

fn record(journal: &mut Journal, kind: Kind) -> Notice {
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

const P256DH: &str =
    "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
const AUTH: &str = "BTBZMqHH6r4Tts7J_aSIgg";

fn enrolment(endpoint: &str) -> Enrolment {
    Enrolment {
        phone: "SHA256:phone".into(),
        generation: uuid::Uuid::nil(),
        endpoint: Url::parse(endpoint).unwrap(),
        p256dh: P256DH.into(),
        auth: AUTH.into(),
        registered_at_ms: 0,
    }
}

fn ok(_: Wake) -> Result<(), Failure> {
    Ok(())
}

#[test]
fn a_burst_of_attention_is_one_high_wake_and_reading_it_one_normal_wake() {
    let mut fixture = Fixture::new();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    // What is there at startup is not news.
    fixture.record(Kind::Waiting);
    assert_eq!(fixture.poll(&mut wakes, start, false, ok).0, []);

    let first = fixture.record(Kind::Waiting);
    let second = fixture.record(Kind::Failed);
    fixture.record(Kind::Interrupted);
    assert_eq!(fixture.poll(&mut wakes, start, false, ok).0, []);
    let woke = start + URGENT_COALESCE;
    assert_eq!(fixture.poll(&mut wakes, woke, false, ok).0, [Wake::Needs]);
    assert_eq!(fixture.urgencies, [Urgency::High]);

    // Another request soon after waits out the least interval.
    let third = fixture.record(Kind::Waiting);
    assert_eq!(fixture.poll(&mut wakes, woke, false, ok).0, []);
    assert_eq!(
        fixture
            .poll(&mut wakes, woke + URGENT_COALESCE, false, ok)
            .0,
        []
    );
    let later = woke + MIN_INTERVAL;
    assert_eq!(fixture.poll(&mut wakes, later, false, ok).0, [Wake::Needs]);

    // Reading them gathers changes for a while, then is one normal wake.
    for notice in [first, second, third] {
        fixture.journal.acknowledge(notice.id).unwrap();
    }
    let read = later + MIN_INTERVAL;
    assert_eq!(fixture.poll(&mut wakes, read, false, ok).0, []);
    assert_eq!(
        fixture
            .poll(
                &mut wakes,
                read + QUIET_COALESCE - URGENT_COALESCE,
                false,
                ok
            )
            .0,
        []
    );
    assert_eq!(
        fixture.poll(&mut wakes, read + QUIET_COALESCE, false, ok).0,
        [Wake::Clear]
    );
    assert_eq!(fixture.urgencies[2], Urgency::Normal);
    // Nothing changed since.
    let quiet = read + QUIET_COALESCE + MIN_INTERVAL * 4;
    assert_eq!(fixture.poll(&mut wakes, quiet, false, ok).0, []);
}

#[test]
fn a_request_answered_before_its_wake_goes_sends_none() {
    let mut fixture = Fixture::new();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    let shown = fixture.record(Kind::Waiting);
    fixture.poll(&mut wakes, start, false, ok);

    let answered = fixture.record(Kind::Waiting);
    assert_eq!(fixture.poll(&mut wakes, start, false, ok).0, []);
    fixture.journal.acknowledge(answered.id).unwrap();
    let due = start + URGENT_COALESCE;
    assert_eq!(fixture.poll(&mut wakes, due, false, ok).0, []);
    assert_eq!(fixture.poll(&mut wakes, due + HOUR, false, ok).0, []);

    // When what was already shown is read meanwhile too, only the clear
    // goes, at normal urgency and once more reading has had time to join it.
    let answered = fixture.record(Kind::Waiting);
    let later = due + HOUR;
    fixture.poll(&mut wakes, later, false, ok);
    fixture.journal.acknowledge(answered.id).unwrap();
    fixture.journal.acknowledge(shown.id).unwrap();
    let read = later + URGENT_COALESCE;
    assert_eq!(fixture.poll(&mut wakes, read, false, ok).0, []);
    assert_eq!(
        fixture.poll(&mut wakes, read + QUIET_COALESCE, false, ok).0,
        [Wake::Clear]
    );
    assert_eq!(fixture.urgencies, [Urgency::Normal]);
}

#[test]
fn startup_attention_read_later_clears_but_never_woken_notices_do_not() {
    let mut fixture = Fixture::new();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    let shown = fixture.record(Kind::Waiting);
    let finished = fixture.record(Kind::Succeeded);
    fixture.poll(&mut wakes, start, false, ok);
    // A finished agent is no wake unless the person asked for those, and
    // reading it is none either.
    fixture.journal.acknowledge(finished.id).unwrap();
    assert_eq!(
        fixture
            .poll(&mut wakes, start + QUIET_COALESCE, false, ok)
            .0,
        []
    );
    // The waiting one may show on the phone from before the daemon started.
    fixture.journal.acknowledge(shown.id).unwrap();
    let read = start + QUIET_COALESCE;
    fixture.poll(&mut wakes, read, false, ok);
    assert_eq!(
        fixture.poll(&mut wakes, read + QUIET_COALESCE, false, ok).0,
        [Wake::Clear]
    );
}

#[test]
fn finished_agents_wake_only_when_asked_for_and_reading_them_clears() {
    let mut fixture = Fixture::new();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    fixture.poll(&mut wakes, start, true, ok);
    fixture.record(Kind::Succeeded);
    fixture.poll(&mut wakes, start, false, ok);
    assert_eq!(
        fixture
            .poll(&mut wakes, start + QUIET_COALESCE, false, ok)
            .0,
        []
    );

    let done = fixture.record(Kind::Succeeded);
    let recorded = start + QUIET_COALESCE;
    fixture.poll(&mut wakes, recorded, true, ok);
    let woke = recorded + QUIET_COALESCE;
    assert_eq!(fixture.poll(&mut wakes, woke, true, ok).0, [Wake::Done]);
    assert_eq!(fixture.urgencies, [Urgency::Normal]);
    // Reading it elsewhere withdraws what the phone showed for it.
    fixture.journal.acknowledge(done.id).unwrap();
    let read = woke + MIN_INTERVAL;
    fixture.poll(&mut wakes, read, true, ok);
    assert_eq!(
        fixture.poll(&mut wakes, read + QUIET_COALESCE, true, ok).0,
        [Wake::Clear]
    );
    assert_eq!(
        (Wake::Done.topic(), Wake::Needs.topic(), Wake::Clear.topic()),
        ("done", "needs", "clear")
    );
}

#[test]
fn a_gone_registration_is_dropped_and_a_rate_limit_waits() {
    let mut fixture = Fixture::new();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    fixture.poll(&mut wakes, start, false, ok);
    fixture.record(Kind::Waiting);
    assert_eq!(fixture.poll(&mut wakes, start, false, ok).0, []);
    let due = start + URGENT_COALESCE;
    let (sent, _) = fixture.poll(&mut wakes, due, false, |_| {
        Err(Failure::Later(Duration::from_secs(120)))
    });
    assert_eq!(sent, [Wake::Needs]);
    // Not again before the push service's wait is over.
    let waiting = due + Duration::from_secs(119);
    assert_eq!(fixture.poll(&mut wakes, waiting, false, ok).0, []);
    let (sent, gone) = fixture.poll(&mut wakes, due + Duration::from_secs(120), false, |_| {
        Err(Failure::Gone)
    });
    assert_eq!(sent, [Wake::Needs]);
    assert_eq!(gone, [fixture.phone.clone()]);
}

/// Attempts `fixture`'s pending wake every minute for two hours, all of
/// them failing, and returns when each went, from `start`.
fn fail_for_two_hours(
    fixture: &mut Fixture,
    wakes: &mut Wakes,
    start: Instant,
    finished: bool,
) -> Vec<Duration> {
    let mut attempts = Vec::new();
    let mut now = start;
    while now < start + 2 * HOUR {
        if !fixture
            .poll(wakes, now, finished, |_| Err(Failure::Retry))
            .0
            .is_empty()
        {
            attempts.push(now - start);
        }
        now += Duration::from_secs(60);
    }
    attempts
}

#[test]
fn a_needs_wake_is_retried_until_it_expires_and_others_a_few_times() {
    let mut fixture = Fixture::new();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    fixture.poll(&mut wakes, start, true, ok);
    fixture.record(Kind::Waiting);
    fixture.poll(&mut wakes, start, true, ok);
    let attempts = fail_for_two_hours(&mut fixture, &mut wakes, start + URGENT_COALESCE, true);
    // Backing off to five minutes, over the hour the push service would
    // have kept it.
    assert!(attempts.len() > 10, "{attempts:?}");
    assert!(attempts.iter().all(|at| *at < HOUR), "{attempts:?}");
    assert!(
        attempts
            .windows(2)
            .all(|pair| pair[1] - pair[0] <= MAX_BACKOFF + Duration::from_secs(60))
    );

    let later = start + 3 * HOUR;
    fixture.record(Kind::Succeeded);
    fixture.poll(&mut wakes, later, true, ok);
    let attempts = fail_for_two_hours(&mut fixture, &mut wakes, later + QUIET_COALESCE, true);
    assert_eq!(attempts.len(), QUIET_ATTEMPTS as usize);
}

#[test]
fn past_an_hourly_budget_needs_wakes_go_at_normal_urgency() {
    let mut fixture = Fixture::new();
    let mut wakes = Wakes::default();
    let mut now = Instant::now();
    fixture.poll(&mut wakes, now, false, ok);
    for _ in 0..HIGH_PER_HOUR + 2 {
        fixture.record(Kind::Waiting);
        fixture.poll(&mut wakes, now, false, ok);
        now += MIN_INTERVAL;
        assert_eq!(fixture.poll(&mut wakes, now, false, ok).0, [Wake::Needs]);
    }
    let high = fixture
        .urgencies
        .iter()
        .filter(|urgency| **urgency == Urgency::High)
        .count();
    assert_eq!(high, HIGH_PER_HOUR);
    assert_eq!(fixture.urgencies.last(), Some(&Urgency::Normal));

    // An hour on, the budget is back.
    now += HOUR;
    fixture.record(Kind::Waiting);
    fixture.poll(&mut wakes, now, false, ok);
    fixture.poll(&mut wakes, now + URGENT_COALESCE, false, ok);
    assert_eq!(fixture.urgencies.last(), Some(&Urgency::High));
}

#[test]
fn a_refused_key_drops_the_wake_without_dropping_the_registration() {
    let mut fixture = Fixture::new();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    fixture.poll(&mut wakes, start, false, ok);
    fixture.record(Kind::Waiting);
    fixture.poll(&mut wakes, start, false, ok);
    let due = start + URGENT_COALESCE;
    let (sent, gone) = fixture.poll(&mut wakes, due, false, |_| Err(Failure::Unauthorized));
    assert_eq!((sent, gone), (vec![Wake::Needs], Vec::new()));
    assert_eq!(fixture.poll(&mut wakes, due + HOUR, false, ok).0, []);
}

/// A journal whose checks for read notices fail, as a busy database can.
struct UnreadChecksFail<'a>(&'a mut Journal);

impl Attention for UnreadChecksFail<'_> {
    fn lineage(&mut self) -> rusqlite::Result<Option<String>> {
        self.0.lineage()
    }

    fn latest_ordinal(&mut self) -> rusqlite::Result<i64> {
        self.0.latest_ordinal()
    }

    fn sequence_watermark(&mut self) -> rusqlite::Result<i64> {
        self.0.sequence_watermark()
    }

    fn unread_notices_since(
        &mut self,
        after: i64,
        through: i64,
    ) -> rusqlite::Result<Vec<(i64, String)>> {
        self.0.unread_notices_since(after, through)
    }

    fn unread_among(&mut self, _: &BTreeSet<i64>) -> rusqlite::Result<BTreeSet<i64>> {
        Err(rusqlite::Error::QueryReturnedNoRows)
    }
}

/// A journal whose `unread_notices_since` read fails, as a busy database can
/// during the initial startup pass.
struct UnreadNoticesFail<'a>(&'a mut Journal);

impl Attention for UnreadNoticesFail<'_> {
    fn lineage(&mut self) -> rusqlite::Result<Option<String>> {
        self.0.lineage()
    }

    fn latest_ordinal(&mut self) -> rusqlite::Result<i64> {
        self.0.latest_ordinal()
    }

    fn sequence_watermark(&mut self) -> rusqlite::Result<i64> {
        self.0.sequence_watermark()
    }

    fn unread_notices_since(&mut self, _: i64, _: i64) -> rusqlite::Result<Vec<(i64, String)>> {
        Err(rusqlite::Error::QueryReturnedNoRows)
    }

    fn unread_among(&mut self, ordinals: &BTreeSet<i64>) -> rusqlite::Result<BTreeSet<i64>> {
        self.0.unread_among(ordinals)
    }
}

#[test]
fn a_pass_that_fails_partway_loses_no_wake() {
    let mut fixture = Fixture::new();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    fixture.poll(&mut wakes, start, false, ok);
    fixture.record(Kind::Waiting);
    fixture.poll(&mut wakes, start, false, ok);
    let (sent, _) = fixture.poll(&mut wakes, start + URGENT_COALESCE, false, ok);
    assert_eq!(sent, [Wake::Needs]);

    // A second request arrives, and the pass that reads it fails after
    // seeing it.
    fixture.record(Kind::Waiting);
    let later = start + Duration::from_secs(60);
    assert!(
        wakes
            .poll(
                later,
                BEGAN,
                &mut UnreadChecksFail(&mut fixture.journal),
                std::slice::from_ref(&fixture.phone),
                false,
                &Watching::default(),
                |_, _, _| panic!("nothing is sent from a failed pass"),
            )
            .is_err()
    );

    fixture.poll(&mut wakes, later, false, ok);
    let (sent, _) = fixture.poll(&mut wakes, later + URGENT_COALESCE, false, ok);
    assert_eq!(sent, [Wake::Needs]);
}

#[test]
fn a_pass_that_fails_while_a_wake_waits_keeps_it_and_the_news() {
    let mut fixture = Fixture::new();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    fixture.poll(&mut wakes, start, false, ok);
    let first = fixture.record(Kind::Waiting);
    fixture.poll(&mut wakes, start, false, ok);
    let second = fixture.record(Kind::Waiting);
    let due = start + URGENT_COALESCE;
    assert!(
        wakes
            .poll(
                due,
                BEGAN,
                &mut UnreadChecksFail(&mut fixture.journal),
                std::slice::from_ref(&fixture.phone),
                false,
                &Watching::default(),
                |_, _, _| panic!("nothing is sent from a failed pass"),
            )
            .is_err()
    );
    assert_eq!(fixture.poll(&mut wakes, due, false, ok).0, [Wake::Needs]);

    // That wake was for both: reading either has something to clear.
    for notice in [first, second] {
        fixture.journal.acknowledge(notice.id).unwrap();
    }
    let read = due + MIN_INTERVAL;
    fixture.poll(&mut wakes, read, false, ok);
    assert_eq!(
        fixture.poll(&mut wakes, read + QUIET_COALESCE, false, ok).0,
        [Wake::Clear]
    );
}

/// A computer under `root` with a phone registered for each of `seeds`.
fn registered(root: &Path, seeds: &[u8]) -> (Paths, AuthorizedKeys) {
    use crate::mobile::{pairing::PublicKey, push::enrol};

    let keys = AuthorizedKeys::in_home(root);
    let paths = Paths {
        settings: root.join("config/mobile-notify.json"),
        enrolments: root.join("config/mobile-push.json"),
        vapid: root.join("config/mobile-push-vapid.key"),
        journal: root.join("agent-attention.sqlite3"),
    };
    for seed in seeds {
        let phone = PublicKey::ed25519(&[*seed; 32]);
        keys.add_phone(&phone, "Phone", "/fixture/cagents daemon bridge --mobile")
            .unwrap();
        enrol(
            &keys,
            &paths.enrolments,
            &phone,
            Url::parse("https://fcm.googleapis.com/fcm/send/phone").unwrap(),
            P256DH,
            AUTH,
            0,
        )
        .unwrap();
    }
    (paths, keys)
}

#[test]
fn a_stopping_worker_wakes_no_further_phone_and_leaves_it_to_the_next_daemon() {
    let root = tempfile::tempdir().unwrap();
    let (paths, keys) = registered(root.path(), &[7, 8]);
    let owed = root.path().join("phone-wakes.json");
    let mut journal = Journal::open(&paths.journal).unwrap();
    let (stop, stopping) = bounded(1);
    let (sent, woken) = crossbeam_channel::unbounded();
    let worker = thread::spawn(move || {
        run(
            &paths,
            &keys,
            stopping,
            Duration::from_millis(20),
            |_| Watching::default(),
            |phone, _, _| {
                // The daemon is told to stop during the first request.
                let _ = stop.try_send(());
                let _ = sent.send(phone.phone.clone());
                Ok(())
            },
        );
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    let first = loop {
        record(&mut journal, Kind::Waiting);
        if let Ok(phone) = woken.recv_timeout(Duration::from_millis(500)) {
            break phone;
        }
        assert!(Instant::now() < deadline, "no phone was woken");
    };
    worker.join().unwrap();
    assert_eq!(woken.try_iter().count(), 0);
    let left = Owed::load(&owed).unwrap().phones;
    assert_eq!(left.len(), 1);
    assert!(!left.contains_key(&first));
}

#[test]
fn the_worker_keeps_reading_after_the_journal_fails_to_open() {
    let root = tempfile::tempdir().unwrap();
    let (paths, keys) = registered(root.path(), &[7]);
    let journal_path = paths.journal.clone();
    let (stop, stopping) = bounded(1);
    let (sent, woken) = crossbeam_channel::unbounded();
    let worker = thread::spawn(move || {
        run(
            &paths,
            &keys,
            stopping,
            Duration::from_millis(20),
            |_| Watching::default(),
            |_, wake, _| {
                let _ = sent.send(wake);
                Ok(())
            },
        );
    });
    // The journal doesn't exist yet, so the first reads fail.
    thread::sleep(Duration::from_millis(200));
    let mut journal = Journal::open(&journal_path).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let woke = loop {
        record(&mut journal, Kind::Waiting);
        if let Ok(wake) = woken.recv_timeout(Duration::from_millis(500)) {
            break Some(wake);
        }
        if Instant::now() > deadline {
            break None;
        }
    };
    stop.send(()).unwrap();
    worker.join().unwrap();
    assert_eq!(woke, Some(Wake::Needs));
}

/// A one-request HTTP peer that records the request's headers and body.
fn endpoint(
    status: &'static str,
    headers: &'static str,
) -> (Url, JoinHandle<(Vec<String>, Vec<u8>)>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = Url::parse(&format!(
        "http://{}/fcm/send/token",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let peer = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        let mut input = BufReader::new(&mut stream);
        let mut lines = Vec::new();
        let mut size = 0;
        loop {
            let mut line = String::new();
            input.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                size = value.trim().parse().unwrap();
            }
            lines.push(line.trim_end().to_owned());
        }
        let mut body = vec![0; size];
        input.read_exact(&mut body).unwrap();
        write!(
            stream,
            "HTTP/1.1 {status}\r\n{headers}Content-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        (lines, body)
    });
    (url, peer)
}

fn local_agent() -> ureq::Agent {
    ureq::Agent::new_with_config(mobile_relay::Http::configuration().build())
}

#[test]
fn a_wake_is_its_class_and_a_random_marker_encrypted_with_its_urgency_and_topic() {
    let root = tempfile::tempdir().unwrap();
    let key = VapidKey::load_or_create(&root.path().join("vapid.key")).unwrap();
    let (url, peer) = endpoint("201 Created", "");
    let phone = enrolment(url.as_str());
    post(
        &local_agent(),
        &key,
        &phone,
        Wake::Needs,
        Urgency::High,
        1_000,
    )
    .unwrap();
    let (lines, body) = peer.join().unwrap();
    let header = |name: &str| {
        lines
            .iter()
            .find_map(|line| {
                let (key, value) = line.split_once(": ")?;
                key.eq_ignore_ascii_case(name).then(|| value.to_owned())
            })
            .unwrap_or_else(|| panic!("no {name} header"))
    };
    assert_eq!(lines[0], "POST /fcm/send/token HTTP/1.1");
    assert_eq!(header("content-encoding"), "aes128gcm");
    assert_eq!(header("urgency"), "high");
    assert_eq!(header("ttl"), "3600");
    assert_eq!(header("topic"), "needs");
    assert!(header("authorization").ends_with(&format!(", k={}", key.public())));
    // Salt, record size, the sender's key, then the class and marker, its
    // delimiter and the 16-byte tag.
    assert_eq!(body.len(), 16 + 4 + 1 + 65 + 24 + 1 + 16);
    assert_eq!(&body[16..21], &[0, 0, 16, 0, 65]);
    let plaintext = String::from_utf8(decrypt(&body)).unwrap();
    let (kind, marker) = plaintext.split_once(':').unwrap();
    assert_eq!(kind, "n");
    assert_eq!(BASE64.decode(marker).unwrap().len(), 16);
    assert_eq!(
        [Wake::Done.kind(), Wake::Clear.kind()],
        ["d", "c"],
        "the phone's names for the other classes"
    );
}

#[test]
fn the_push_services_answers_are_read_as_failures() {
    let root = tempfile::tempdir().unwrap();
    let key = VapidKey::load_or_create(&root.path().join("vapid.key")).unwrap();
    for (status, headers, expected) in [
        ("410 Gone", "", Failure::Gone),
        ("404 Not Found", "", Failure::Gone),
        (
            "429 Too Many Requests",
            "Retry-After: 30\r\n",
            Failure::Later(Duration::from_secs(30)),
        ),
        ("503 Service Unavailable", "", Failure::Retry),
        (
            "503 Service Unavailable",
            "Retry-After: 90\r\n",
            Failure::Later(Duration::from_secs(90)),
        ),
        // The computer's clock says 1,000 seconds past the epoch.
        (
            "503 Service Unavailable",
            "Retry-After: Thu, 01 Jan 1970 00:18:40 GMT\r\n",
            Failure::Later(Duration::from_secs(120)),
        ),
        (
            "429 Too Many Requests",
            "Retry-After: Thu, 01 Jan 1970 00:10:00 GMT\r\n",
            Failure::Later(Duration::ZERO),
        ),
        (
            "429 Too Many Requests",
            "Retry-After: soon\r\n",
            Failure::Later(Duration::from_secs(60)),
        ),
        ("401 Unauthorized", "", Failure::Unauthorized),
        ("403 Forbidden", "", Failure::Unauthorized),
        ("400 Bad Request", "", Failure::Refused),
    ] {
        let (url, peer) = endpoint(status, headers);
        let result = post(
            &local_agent(),
            &key,
            &enrolment(url.as_str()),
            Wake::Clear,
            Urgency::Normal,
            1_000,
        );
        peer.join().unwrap();
        assert_eq!(result, Err(expected), "{status}");
    }
}

#[test]
fn closing_an_agent_the_phone_was_woken_for_clears_it() {
    let mut fixture = Fixture::new();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    fixture.poll(&mut wakes, start, false, ok);
    let waiting = fixture.record(Kind::Waiting);
    fixture.poll(&mut wakes, start, false, ok);
    let woke = start + URGENT_COALESCE;
    assert_eq!(fixture.poll(&mut wakes, woke, false, ok).0, [Wake::Needs]);

    // Closing the agent retires its notice rather than reading it.
    fixture.journal.retire(waiting.event.target()).unwrap();
    let closed = woke + MIN_INTERVAL;
    assert_eq!(fixture.poll(&mut wakes, closed, false, ok).0, []);
    assert_eq!(
        fixture
            .poll(&mut wakes, closed + QUIET_COALESCE, false, ok)
            .0,
        [Wake::Clear]
    );
}

#[test]
fn an_agent_asking_soon_after_a_close_carries_its_clear() {
    // A clear waits 30 s for company; a "needs you" wake that comes first
    // takes it along, since every wake has the phone check all of its
    // notifications again.
    let mut fixture = Fixture::new();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    fixture.poll(&mut wakes, start, false, ok);
    let waiting = fixture.record(Kind::Waiting);
    fixture.poll(&mut wakes, start, false, ok);
    let woke = start + URGENT_COALESCE;
    assert_eq!(fixture.poll(&mut wakes, woke, false, ok).0, [Wake::Needs]);

    fixture.journal.retire(waiting.event.target()).unwrap();
    let closed = woke + MIN_INTERVAL;
    assert_eq!(fixture.poll(&mut wakes, closed, false, ok).0, []);
    let asked = closed + Duration::from_secs(13);
    fixture.record(Kind::Waiting);
    assert_eq!(fixture.poll(&mut wakes, asked, false, ok).0, []);
    assert_eq!(
        fixture
            .poll(&mut wakes, asked + URGENT_COALESCE, false, ok)
            .0,
        [Wake::Needs]
    );
    // Nothing is left to send at the clear's own time.
    assert_eq!(
        fixture
            .poll(
                &mut wakes,
                closed + QUIET_COALESCE + MIN_INTERVAL,
                false,
                ok
            )
            .0,
        []
    );
}

#[test]
fn a_request_answered_in_time_leaves_the_quiet_wake_it_joined_its_own_time() {
    let mut fixture = Fixture::new();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    fixture.poll(&mut wakes, start, true, ok);
    fixture.record(Kind::Succeeded);
    fixture.poll(&mut wakes, start, true, ok);
    let asked = start + Duration::from_secs(5);
    let waiting = fixture.record(Kind::Waiting);
    fixture.poll(&mut wakes, asked, true, ok);
    fixture.journal.acknowledge(waiting.id).unwrap();
    assert_eq!(
        fixture
            .poll(&mut wakes, asked + URGENT_COALESCE, true, ok)
            .0,
        []
    );

    // The next request gathers its own burst, and takes the other along.
    let again = asked + Duration::from_secs(10);
    fixture.record(Kind::Waiting);
    assert_eq!(fixture.poll(&mut wakes, again, true, ok).0, []);
    assert_eq!(
        fixture
            .poll(&mut wakes, again + URGENT_COALESCE, true, ok)
            .0,
        [Wake::Needs]
    );

    // With no further request, the finished agent's goes at its own time.
    let later = again + HOUR;
    fixture.record(Kind::Succeeded);
    fixture.poll(&mut wakes, later, true, ok);
    let waiting = fixture.record(Kind::Waiting);
    fixture.poll(&mut wakes, later, true, ok);
    fixture.journal.acknowledge(waiting.id).unwrap();
    let early = later + QUIET_COALESCE - Duration::from_secs(1);
    assert_eq!(fixture.poll(&mut wakes, early, true, ok).0, []);
    assert_eq!(
        fixture.poll(&mut wakes, later + QUIET_COALESCE, true, ok).0,
        [Wake::Done]
    );
}

/// The push service has been unreachable for most of an hour when another
/// agent asks, whether or not the first request was answered meanwhile.
#[test]
fn a_request_joining_a_failing_wake_is_tried_for_its_own_hour() {
    for answered in [false, true] {
        let mut fixture = Fixture::new();
        let mut wakes = Wakes::default();
        let start = Instant::now();
        fixture.poll(&mut wakes, start, false, ok);
        let first = fixture.record(Kind::Waiting);
        fixture.poll(&mut wakes, start, false, ok);
        let down = |_| Err(Failure::Retry);
        let tried = fixture.poll(&mut wakes, start + URGENT_COALESCE, false, down);
        assert_eq!(tried.0, [Wake::Needs]);

        if answered {
            fixture.journal.acknowledge(first.id).unwrap();
        }
        fixture.record(Kind::Waiting);
        let joined = start + HOUR - Duration::from_secs(60);
        fixture.poll(&mut wakes, joined, false, down);
        let attempts = fail_for_two_hours(&mut fixture, &mut wakes, joined, false);
        let last = *attempts.last().unwrap();
        assert!(
            last > HOUR / 2 && last < HOUR,
            "answered {answered}: {attempts:?}"
        );
    }
}

const PHONE: &str = "SHA256:phone";

#[test]
fn a_watching_phone_is_not_woken_and_is_woken_for_what_stays_unread_once_it_stops() {
    let mut fixture = Fixture::new();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    fixture.poll(&mut wakes, start, true, ok);

    fixture.watching = Watching::of([(PHONE, Seen::Now)]);
    let answered = fixture.record(Kind::Waiting);
    fixture.record(Kind::Succeeded);
    let mut now = start;
    for _ in 0..10 {
        assert_eq!(fixture.poll(&mut wakes, now, true, ok).0, []);
        now += MIN_INTERVAL;
    }
    // The person answers one in the app; the other stays unread.
    fixture.journal.acknowledge(answered.id).unwrap();
    fixture.poll(&mut wakes, now, true, ok);

    // The app goes to the background: one wake, for the finished agent it
    // only showed on its screen.
    fixture.watching = Watching::of([(PHONE, Seen::Until(now))]);
    now += Duration::from_secs(1);
    assert_eq!(fixture.poll(&mut wakes, now, true, ok).0, []);
    assert_eq!(
        fixture.poll(&mut wakes, now + QUIET_COALESCE, true, ok).0,
        [Wake::Done]
    );
    // And nothing more for it.
    let later = now + QUIET_COALESCE + HOUR;
    assert_eq!(fixture.poll(&mut wakes, later, true, ok).0, []);
}

#[test]
fn a_wake_waiting_when_the_phone_starts_watching_waits_for_the_watch_to_end() {
    let mut fixture = Fixture::new();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    fixture.poll(&mut wakes, start, false, ok);
    fixture.record(Kind::Waiting);
    fixture.poll(&mut wakes, start, false, ok);
    // The app opens before the wake is due.
    fixture.watching = Watching::of([(PHONE, Seen::Now)]);
    assert_eq!(fixture.poll(&mut wakes, start + HOUR, false, ok).0, []);

    let ended = start + 2 * HOUR;
    fixture.watching = Watching::of([(PHONE, Seen::Until(ended))]);
    fixture.poll(&mut wakes, ended, false, ok);
    assert_eq!(
        fixture
            .poll(&mut wakes, ended + URGENT_COALESCE, false, ok)
            .0,
        [Wake::Needs]
    );
}

#[test]
fn nothing_read_while_watching_ends_in_a_wake() {
    let mut fixture = Fixture::new();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    fixture.poll(&mut wakes, start, false, ok);
    fixture.watching = Watching::of([(PHONE, Seen::Now)]);
    let waiting = fixture.record(Kind::Waiting);
    fixture.poll(&mut wakes, start, false, ok);
    fixture.journal.acknowledge(waiting.id).unwrap();
    fixture.poll(&mut wakes, start + MIN_INTERVAL, false, ok);
    let ended = start + 2 * MIN_INTERVAL;
    fixture.watching = Watching::of([(PHONE, Seen::Until(ended))]);
    for pass in 0..10 {
        let now = ended + MIN_INTERVAL * pass;
        assert_eq!(fixture.poll(&mut wakes, now, false, ok).0, []);
    }
}

#[test]
fn a_notice_the_phone_reads_itself_wakes_it_to_clear_nothing() {
    let mut fixture = Fixture::new();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    fixture.poll(&mut wakes, start, false, ok);
    let waiting = fixture.record(Kind::Waiting);
    fixture.poll(&mut wakes, start, false, ok);
    let woke = start + URGENT_COALESCE;
    assert_eq!(fixture.poll(&mut wakes, woke, false, ok).0, [Wake::Needs]);

    // The person opens the alert and answers it in the app.
    fixture.watching = Watching::of([(PHONE, Seen::Now)]);
    let opened = woke + MIN_INTERVAL;
    fixture.poll(&mut wakes, opened, false, ok);
    fixture.journal.acknowledge(waiting.id).unwrap();
    fixture.poll(&mut wakes, opened + Duration::from_secs(1), false, ok);
    let closed = opened + Duration::from_secs(2);
    fixture.watching = Watching::of([(PHONE, Seen::Until(closed))]);
    for pass in 0..5 {
        let now = closed + QUIET_COALESCE * pass;
        assert_eq!(fixture.poll(&mut wakes, now, false, ok).0, []);
    }
}

#[test]
fn a_notice_read_as_the_watch_ends_is_withdrawn_by_the_phone() {
    // Read in the same pass the watch is seen to end, it was read while
    // the phone could still see it.
    let mut fixture = Fixture::new();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    fixture.poll(&mut wakes, start, false, ok);
    let waiting = fixture.record(Kind::Waiting);
    fixture.poll(&mut wakes, start, false, ok);
    let woke = start + URGENT_COALESCE;
    assert_eq!(fixture.poll(&mut wakes, woke, false, ok).0, [Wake::Needs]);
    let later = woke + MIN_INTERVAL;
    fixture.journal.acknowledge(waiting.id).unwrap();
    fixture.watching = Watching::of([(PHONE, Seen::Until(later))]);
    fixture.poll(&mut wakes, later + Duration::from_secs(1), false, ok);
    assert_eq!(fixture.poll(&mut wakes, later + HOUR, false, ok).0, []);
}

#[test]
fn a_clear_wakes_only_the_phones_that_were_woken_for_the_notice() {
    let mut fixture = Fixture::new();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    let first = fixture.phone.clone();
    let mut second = enrolment("https://fcm.googleapis.com/fcm/send/second");
    second.phone = "SHA256:second".into();
    let phones = [first.clone(), second.clone()];
    let poll = |wakes: &mut Wakes, journal: &mut Journal, now: Instant, fail_second: bool| {
        let mut sent = Vec::new();
        wakes
            .poll(
                now,
                BEGAN,
                journal,
                &phones,
                false,
                &Watching::default(),
                |phone, wake, _| {
                    sent.push((phone.phone.clone(), wake));
                    if fail_second && phone.phone == "SHA256:second" {
                        Err(Failure::Refused)
                    } else {
                        Ok(())
                    }
                },
            )
            .unwrap();
        sent
    };
    poll(&mut wakes, &mut fixture.journal, start, false);
    let waiting = fixture.record(Kind::Waiting);
    poll(&mut wakes, &mut fixture.journal, start, true);
    // The second phone's push service refuses its wake, so it never shows.
    let woke = start + URGENT_COALESCE;
    assert_eq!(
        poll(&mut wakes, &mut fixture.journal, woke, true),
        [
            (first.phone.clone(), Wake::Needs),
            (second.phone.clone(), Wake::Needs)
        ]
    );
    fixture.journal.acknowledge(waiting.id).unwrap();
    let read = woke + MIN_INTERVAL;
    poll(&mut wakes, &mut fixture.journal, read, false);
    assert_eq!(
        poll(
            &mut wakes,
            &mut fixture.journal,
            read + QUIET_COALESCE,
            false
        ),
        [(first.phone.clone(), Wake::Clear)]
    );
}

/// The wakes of a daemon started after the one with `wakes` stopped.
fn restarted(wakes: &Wakes) -> Wakes {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("phone-wakes.json");
    wakes.owed().unwrap().save(&path).unwrap();
    Wakes {
        owed: Owed::load(&path),
        ..Wakes::default()
    }
}

#[test]
fn a_new_daemon_sends_the_wakes_the_last_one_had_yet_to() {
    let mut fixture = Fixture::new();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    fixture.poll(&mut wakes, start, false, ok);
    let delivered = fixture.record(Kind::Waiting);
    fixture.poll(&mut wakes, start, false, ok);
    let woke = start + URGENT_COALESCE;
    assert_eq!(fixture.poll(&mut wakes, woke, false, ok).0, [Wake::Needs]);

    // One is waiting to go as the daemon stops, and one came after its last
    // pass.
    fixture.record(Kind::Waiting);
    fixture.poll(&mut wakes, woke, false, ok);
    let mut wakes = restarted(&wakes);
    fixture.record(Kind::Failed);

    let later = woke + MIN_INTERVAL;
    assert_eq!(fixture.poll(&mut wakes, later, false, ok).0, []);
    assert_eq!(fixture.poll(&mut wakes, later, false, ok).0, []);
    let due = later + QUIET_COALESCE;
    assert_eq!(fixture.poll(&mut wakes, due, false, ok).0, [Wake::Needs]);

    // Neither goes again after another restart, nor does the first, which
    // still clears once it is read.
    let mut wakes = restarted(&wakes);
    let later = due + MIN_INTERVAL;
    fixture.poll(&mut wakes, later, false, ok);
    let quiet = later + QUIET_COALESCE;
    assert_eq!(fixture.poll(&mut wakes, quiet, false, ok).0, []);
    fixture.journal.acknowledge(delivered.id).unwrap();
    fixture.poll(&mut wakes, quiet, false, ok);
    assert_eq!(
        fixture
            .poll(&mut wakes, quiet + QUIET_COALESCE, false, ok)
            .0,
        [Wake::Clear]
    );
}

#[test]
fn a_wake_left_by_the_last_daemon_does_not_go_once_it_is_read() {
    let mut fixture = Fixture::new();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    fixture.poll(&mut wakes, start, false, ok);
    let waiting = fixture.record(Kind::Waiting);
    fixture.poll(&mut wakes, start, false, ok);
    let mut wakes = restarted(&wakes);
    fixture.poll(&mut wakes, start, false, ok);
    fixture.journal.acknowledge(waiting.id).unwrap();
    assert_eq!(
        fixture
            .poll(&mut wakes, start + QUIET_COALESCE, false, ok)
            .0,
        []
    );
    assert_eq!(wakes.owed().unwrap().phones, BTreeMap::new());
}

/// Its app showed the notice only on its screen, so it is owed a wake until it
/// connects again.
#[test]
fn a_phone_that_watched_as_the_daemon_stopped_is_woken_unless_it_watches_again() {
    for returns in [false, true] {
        let mut fixture = Fixture::new();
        let mut wakes = Wakes::default();
        let start = Instant::now();
        fixture.poll(&mut wakes, start, false, ok);
        fixture.watching = Watching::of([(PHONE, Seen::Now)]);
        fixture.record(Kind::Waiting);
        fixture.poll(&mut wakes, start, false, ok);
        let mut wakes = restarted(&wakes);
        fixture.watching = Watching::default();
        fixture.poll(&mut wakes, start, false, ok);
        if returns {
            fixture.watching = Watching::of([(PHONE, Seen::Now)]);
        }
        let due = start + QUIET_COALESCE;
        let sent = fixture.poll(&mut wakes, due, false, ok).0;
        assert_eq!(sent, if returns { vec![] } else { vec![Wake::Needs] });
    }
}

/// A daemon that was away for longer than a wake is worth sends none, and one
/// that was away for less tries only for the time that was left.
#[test]
fn a_wake_left_by_the_last_daemon_keeps_its_age() {
    for (kind, ttl) in [
        (Kind::Waiting, Wake::Needs.ttl()),
        (Kind::Succeeded, Wake::Done.ttl()),
    ] {
        let mut fixture = Fixture::new();
        let mut wakes = Wakes::default();
        let start = Instant::now();
        fixture.poll(&mut wakes, start, true, ok);
        let notice = fixture.record(kind);
        fixture.poll(&mut wakes, start, true, ok);

        let days = start + 48 * HOUR;
        let mut late = restarted(&wakes);
        fixture.poll(&mut late, days, true, ok);
        let due = days + QUIET_COALESCE;
        assert_eq!(fixture.poll(&mut late, due, true, ok).0, []);
        assert_eq!(late.owed().unwrap().phones, BTreeMap::new());
        // It never showed, so reading it has nothing to clear.
        fixture.journal.acknowledge(notice.id).unwrap();
        fixture.poll(&mut late, due, true, ok);
        let cleared = due + QUIET_COALESCE;
        assert_eq!(fixture.poll(&mut late, cleared, true, ok).0, []);

        let mut fixture = Fixture::new();
        let mut wakes = Wakes::default();
        fixture.poll(&mut wakes, start, true, ok);
        fixture.record(kind);
        fixture.poll(&mut wakes, start, true, ok);
        let soon = start + ttl - Duration::from_secs(10 * 60);
        let mut soon_after = restarted(&wakes);
        fixture.poll(&mut soon_after, soon, true, ok);
        let attempts =
            fail_for_two_hours(&mut fixture, &mut soon_after, soon + QUIET_COALESCE, true);
        assert!(!attempts.is_empty());
        assert!(
            attempts.iter().all(|at| *at < Duration::from_secs(10 * 60)),
            "{attempts:?}"
        );
    }
}

/// The phone still shows it, and the last daemon ended before it saw it read.
#[test]
fn a_notice_read_as_the_daemon_ended_still_leaves_the_phone() {
    let mut fixture = Fixture::new();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    fixture.poll(&mut wakes, start, false, ok);
    let notice = fixture.record(Kind::Waiting);
    fixture.poll(&mut wakes, start, false, ok);
    let woke = start + URGENT_COALESCE;
    assert_eq!(fixture.poll(&mut wakes, woke, false, ok).0, [Wake::Needs]);

    let mut wakes = restarted(&wakes);
    fixture.journal.acknowledge(notice.id).unwrap();
    let later = woke + MIN_INTERVAL;
    assert_eq!(fixture.poll(&mut wakes, later, false, ok).0, []);
    assert_eq!(fixture.poll(&mut wakes, later, false, ok).0, []);
    let due = later + QUIET_COALESCE;
    assert_eq!(fixture.poll(&mut wakes, due, false, ok).0, [Wake::Clear]);

    // Once is enough.
    let mut wakes = restarted(&wakes);
    let later = due + MIN_INTERVAL;
    fixture.poll(&mut wakes, later, false, ok);
    fixture.poll(&mut wakes, later, false, ok);
    let quiet = later + QUIET_COALESCE;
    assert_eq!(fixture.poll(&mut wakes, quiet, false, ok).0, []);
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
    // 1. Salvaged replacement (same lineage, `latest >= through`): no duplicate
    // wakes for already-considered notices, while later notices still wake.
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("agent-attention.sqlite3");
    let mut writer = Journal::open(&path).unwrap();
    record(&mut writer, Kind::Waiting); // ordinal 1 (startup backlog)
    let mut reader = Reader::default();
    let phone = enrolment("https://fcm.googleapis.com/fcm/send/phone");
    let watching = Watching::default();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    let poll = |wakes: &mut Wakes, reader: &mut Reader, now: Instant| {
        let mut sent = Vec::new();
        let wall = BEGAN + now.saturating_duration_since(start).as_secs();
        let opened = reader.at(&path).unwrap();
        let replaced = opened.replaced;
        if replaced {
            wakes.journal_replaced(opened.lineage_changed);
        }
        wakes
            .poll(
                now,
                wall,
                opened.journal,
                std::slice::from_ref(&phone),
                false,
                &watching,
                |_, wake, _| {
                    sent.push(wake);
                    Ok(())
                },
            )
            .unwrap();
        (sent, replaced)
    };
    assert_eq!(poll(&mut wakes, &mut reader, start), (vec![], false));
    record(&mut writer, Kind::Waiting); // ordinal 2
    assert_eq!(poll(&mut wakes, &mut reader, start), (vec![], false));
    let woke = start + URGENT_COALESCE;
    assert_eq!(
        poll(&mut wakes, &mut reader, woke),
        (vec![Wake::Needs], false)
    );

    // Corrupt a secondary index page so `open_or_repair` salvages all rows and
    // the lineage onto a new inode.
    drop(writer);
    corrupt_ordinal_index(&path);
    let mut writer = Journal::open_or_repair(&path).unwrap();

    let after_salvage = woke + MIN_INTERVAL;
    assert_eq!(
        poll(&mut wakes, &mut reader, after_salvage),
        (vec![], true),
        "salvaged notices at or below `through` must not wake again"
    );
    assert_eq!(
        poll(&mut wakes, &mut reader, after_salvage + QUIET_COALESCE),
        (vec![], false)
    );
    record(&mut writer, Kind::Failed); // ordinal 3
    let next = after_salvage + QUIET_COALESCE + MIN_INTERVAL;
    assert_eq!(poll(&mut wakes, &mut reader, next), (vec![], false));
    assert_eq!(
        poll(&mut wakes, &mut reader, next + URGENT_COALESCE),
        (vec![Wake::Needs], false)
    );
    drop(writer);

    // 2. Empty rebuild (`latest == 0`, lineage changed): resets `through` to 0
    // and clears stale `shown`, emitting one `Wake::Clear` after
    // `QUIET_COALESCE` so the phone withdraws its orphaned notifications.
    corrupt_unrecoverable(&path, b"unrecoverable corrupt header");
    let mut rebuilt = Journal::open_or_repair(&path).unwrap();

    let after_empty = next + URGENT_COALESCE + MIN_INTERVAL;
    assert_eq!(poll(&mut wakes, &mut reader, after_empty), (vec![], true));
    let owed = wakes.owed().unwrap();
    assert_eq!(owed.through, 0);
    assert!(owed.shown.is_empty());
    assert!(
        owed.phones
            .get(&phone.phone)
            .is_some_and(|pending| pending.clear && pending.notices.is_empty())
    );
    assert_eq!(
        poll(&mut wakes, &mut reader, after_empty + QUIET_COALESCE),
        (vec![Wake::Clear], false)
    );
    // Once cleared, nothing more goes while the journal stays empty.
    let after_clear = after_empty + QUIET_COALESCE + MIN_INTERVAL;
    assert_eq!(
        poll(&mut wakes, &mut reader, after_clear + QUIET_COALESCE),
        (vec![], false)
    );

    // Now ordinal 1 arrives in the rebuilt journal and must be delivered.
    record(&mut rebuilt, Kind::Waiting);
    let ordinal_one = after_clear + QUIET_COALESCE + MIN_INTERVAL;
    assert_eq!(poll(&mut wakes, &mut reader, ordinal_one), (vec![], false));
    assert_eq!(
        poll(&mut wakes, &mut reader, ordinal_one + URGENT_COALESCE),
        (vec![Wake::Needs], false)
    );
    // Old ordinal 1 is now in `lane.shown`; add ordinal 2 so `through == 2`.
    record(&mut rebuilt, Kind::Waiting);
    let ordinal_two = ordinal_one + URGENT_COALESCE + MIN_INTERVAL;
    assert_eq!(poll(&mut wakes, &mut reader, ordinal_two), (vec![], false));
    assert_eq!(
        poll(&mut wakes, &mut reader, ordinal_two + URGENT_COALESCE),
        (vec![Wake::Needs], false)
    );
    drop(rebuilt);

    // 3. Empty rebuild where new ordinal 1 arrives BEFORE the first poll while
    // old `{1, 2}` are still in `lane.shown`, with transient read errors both
    // before reopen (`Reader::reset`) and mid-poll (`UnreadChecksFail`): stale
    // ordinals must be cleared, `clear` coalesces into `[Wake::Needs]` with no
    // extra `Wake::Clear`, and acknowledging new ordinal 1 must still clear.
    reader.reset();
    corrupt_unrecoverable(&path, b"second corrupt header");
    assert!(reader.at(&path).is_err());
    reader.reset();

    let mut rebuilt_again = Journal::open_or_repair(&path).unwrap();
    let new_one = record(&mut rebuilt_again, Kind::Waiting);

    let rebuild_at = ordinal_two + URGENT_COALESCE + MIN_INTERVAL;
    let wall = BEGAN + rebuild_at.saturating_duration_since(start).as_secs();
    let opened = reader.at(&path).unwrap();
    assert!(opened.replaced);
    assert!(opened.lineage_changed);
    assert_eq!(opened.journal.latest_ordinal().unwrap(), 1);
    wakes.journal_replaced(opened.lineage_changed);
    assert!(
        wakes
            .poll(
                rebuild_at,
                wall,
                &mut UnreadChecksFail(opened.journal),
                std::slice::from_ref(&phone),
                false,
                &watching,
                |_, _, _| panic!("failed read must not send"),
            )
            .is_err()
    );
    reader.reset();

    // Next pass reopens the same inode (`replaced == false`), yet the latched
    // flag resets stale state and queues new ordinal 1.
    assert_eq!(poll(&mut wakes, &mut reader, rebuild_at), (vec![], false));
    let woke_new_one = rebuild_at + URGENT_COALESCE;
    assert_eq!(
        poll(&mut wakes, &mut reader, woke_new_one),
        (vec![Wake::Needs], false)
    );
    // `clear` coalesced into `Wake::Needs`, so no extra `Wake::Clear` follows.
    let quiet_check = woke_new_one + MIN_INTERVAL + QUIET_COALESCE;
    assert_eq!(poll(&mut wakes, &mut reader, quiet_check), (vec![], false));

    // Acknowledging the rebuilt ordinal 1 clears normally.
    rebuilt_again.acknowledge(new_one.id).unwrap();
    let cleared = quiet_check + MIN_INTERVAL;
    assert_eq!(poll(&mut wakes, &mut reader, cleared), (vec![], false));
    assert_eq!(
        poll(&mut wakes, &mut reader, cleared + QUIET_COALESCE),
        (vec![Wake::Clear], false)
    );
}

#[test]
fn empty_rebuild_with_ordinals_at_or_above_through_wakes_for_new_notices() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("agent-attention.sqlite3");
    let mut writer = Journal::open(&path).unwrap();
    record(&mut writer, Kind::Waiting); // ordinal 1 (backlog)
    let mut reader = Reader::default();
    let phone = enrolment("https://fcm.googleapis.com/fcm/send/phone");
    let watching = Watching::default();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    let poll = |wakes: &mut Wakes, reader: &mut Reader, now: Instant| {
        let mut sent = Vec::new();
        let wall = BEGAN + now.saturating_duration_since(start).as_secs();
        let opened = reader.at(&path).unwrap();
        let replaced = opened.replaced;
        if replaced {
            wakes.journal_replaced(opened.lineage_changed);
        }
        wakes
            .poll(
                now,
                wall,
                opened.journal,
                std::slice::from_ref(&phone),
                false,
                &watching,
                |_, wake, _| {
                    sent.push(wake);
                    Ok(())
                },
            )
            .unwrap();
        (sent, replaced)
    };
    assert_eq!(poll(&mut wakes, &mut reader, start), (vec![], false));
    record(&mut writer, Kind::Waiting); // ordinal 2
    assert_eq!(poll(&mut wakes, &mut reader, start), (vec![], false));
    let woke = start + URGENT_COALESCE;
    assert_eq!(
        poll(&mut wakes, &mut reader, woke),
        (vec![Wake::Needs], false)
    );
    drop(writer);

    // Case 1: empty rebuild where `latest == through` (2 new notices before poll).
    corrupt_unrecoverable(&path, b"corrupt header equal through");
    let mut rebuilt = Journal::open_or_repair(&path).unwrap();
    record(&mut rebuilt, Kind::Waiting);
    record(&mut rebuilt, Kind::Waiting);
    let equal_at = woke + MIN_INTERVAL;
    assert_eq!(poll(&mut wakes, &mut reader, equal_at), (vec![], true));
    let woke_equal = equal_at + URGENT_COALESCE;
    assert_eq!(
        poll(&mut wakes, &mut reader, woke_equal),
        (vec![Wake::Needs], false)
    );
    drop(rebuilt);

    // Case 2: empty rebuild where `latest > through` (3 > 2) and trailing
    // ordinal 3 is non-wakeable (`Interrupted`), while ordinals 1 and 2 wait.
    corrupt_unrecoverable(&path, b"corrupt header above through");
    let mut rebuilt = Journal::open_or_repair(&path).unwrap();
    record(&mut rebuilt, Kind::Waiting);
    record(&mut rebuilt, Kind::Waiting);
    record(&mut rebuilt, Kind::Interrupted);
    let above_at = woke_equal + MIN_INTERVAL;
    assert_eq!(poll(&mut wakes, &mut reader, above_at), (vec![], true));
    let woke_above = above_at + URGENT_COALESCE;
    assert_eq!(
        poll(&mut wakes, &mut reader, woke_above),
        (vec![Wake::Needs], false)
    );
    let quiet_check = woke_above + MIN_INTERVAL + QUIET_COALESCE;
    assert_eq!(poll(&mut wakes, &mut reader, quiet_check), (vec![], false));
}

#[test]
fn salvaged_replacement_after_tail_retirement_does_not_rewake() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("agent-attention.sqlite3");
    let mut writer = Journal::open(&path).unwrap();
    record(&mut writer, Kind::Waiting); // ordinal 1 (backlog)
    let mut reader = Reader::default();
    let phone = enrolment("https://fcm.googleapis.com/fcm/send/phone");
    let watching = Watching::default();
    let mut wakes = Wakes::default();
    let start = Instant::now();
    let poll = |wakes: &mut Wakes, reader: &mut Reader, now: Instant| {
        let mut sent = Vec::new();
        let wall = BEGAN + now.saturating_duration_since(start).as_secs();
        let opened = reader.at(&path).unwrap();
        let replaced = opened.replaced;
        if replaced {
            wakes.journal_replaced(opened.lineage_changed);
        }
        wakes
            .poll(
                now,
                wall,
                opened.journal,
                std::slice::from_ref(&phone),
                false,
                &watching,
                |_, wake, _| {
                    sent.push(wake);
                    Ok(())
                },
            )
            .unwrap();
        (sent, replaced)
    };
    assert_eq!(poll(&mut wakes, &mut reader, start), (vec![], false));
    record(&mut writer, Kind::Waiting); // ordinal 2 (stays unread)
    assert_eq!(poll(&mut wakes, &mut reader, start), (vec![], false));
    let second_woke = start + URGENT_COALESCE;
    assert_eq!(
        poll(&mut wakes, &mut reader, second_woke),
        (vec![Wake::Needs], false)
    );

    let third = record(&mut writer, Kind::Waiting); // ordinal 3
    let third_at = second_woke + MIN_INTERVAL;
    assert_eq!(poll(&mut wakes, &mut reader, third_at), (vec![], false));
    let third_woke = third_at + URGENT_COALESCE;
    assert_eq!(
        poll(&mut wakes, &mut reader, third_woke),
        (vec![Wake::Needs], false)
    );
    // Acknowledge and retire ordinal 3 so `latest_ordinal` drops to 2 (< 3)
    // while `sequence_watermark` stays 3.
    writer.acknowledge(third.id).unwrap();
    let acked = third_woke + MIN_INTERVAL;
    assert_eq!(poll(&mut wakes, &mut reader, acked), (vec![], false));
    let cleared = acked + QUIET_COALESCE;
    assert_eq!(
        poll(&mut wakes, &mut reader, cleared),
        (vec![Wake::Clear], false)
    );
    writer.retire(third.event.target()).unwrap();
    drop(writer);

    corrupt_ordinal_index(&path);
    let mut writer = Journal::open_or_repair(&path).unwrap();

    let after_salvage = cleared + MIN_INTERVAL;
    assert_eq!(poll(&mut wakes, &mut reader, after_salvage), (vec![], true));
    assert_eq!(
        poll(&mut wakes, &mut reader, after_salvage + QUIET_COALESCE),
        (vec![], false)
    );

    // Ordinal 4 wakes normally.
    record(&mut writer, Kind::Failed);
    let fourth_at = after_salvage + QUIET_COALESCE + MIN_INTERVAL;
    assert_eq!(poll(&mut wakes, &mut reader, fourth_at), (vec![], false));
    assert_eq!(
        poll(&mut wakes, &mut reader, fourth_at + URGENT_COALESCE),
        (vec![Wake::Needs], false)
    );
}

#[test]
fn first_pass_failure_then_live_rebuild_wakes_rebuilt_notice_and_clears_empty() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("agent-attention.sqlite3");
    let owed_path = root.path().join("phone-wakes.json");
    let mut writer = Journal::open(&path).unwrap();
    let phone = enrolment("https://fcm.googleapis.com/fcm/send/phone");
    let watching = Watching::default();
    let start = Instant::now();
    let mut wakes = Wakes::default();

    // Daemon 1 wakes for ordinals 1..2 and persists `phone-wakes.json`.
    record(&mut writer, Kind::Waiting);
    wakes
        .poll(
            start,
            BEGAN,
            &mut writer,
            std::slice::from_ref(&phone),
            false,
            &watching,
            |_, _, _| panic!("backlog"),
        )
        .unwrap();
    record(&mut writer, Kind::Waiting);
    wakes
        .poll(
            start,
            BEGAN,
            &mut writer,
            std::slice::from_ref(&phone),
            false,
            &watching,
            |_, _, _| panic!("coalescing"),
        )
        .unwrap();
    let woke = start + URGENT_COALESCE;
    wakes
        .poll(
            woke,
            BEGAN + URGENT_COALESCE.as_secs(),
            &mut writer,
            std::slice::from_ref(&phone),
            false,
            &watching,
            |_, wake, _| {
                assert_eq!(wake, Wake::Needs);
                Ok(())
            },
        )
        .unwrap();
    let saved_owed = wakes.owed().unwrap();
    assert!(saved_owed.lineage.is_some());
    saved_owed.save(&owed_path).unwrap();

    // 1. Daemon 2 restarts (`through == None`), fails its first pass after
    // opening the old journal, then the journal is rebuilt live with new
    // ordinal 1 before the next pass.
    let mut wakes = Wakes {
        owed: Owed::load(&owed_path),
        ..Wakes::default()
    };
    let mut reader = Reader::default();
    let restart_at = woke + MIN_INTERVAL;
    let wall = BEGAN + restart_at.saturating_duration_since(start).as_secs();
    let opened = reader.at(&path).unwrap();
    assert!(!opened.replaced);
    assert!(
        wakes
            .poll(
                restart_at,
                wall,
                &mut UnreadNoticesFail(opened.journal),
                std::slice::from_ref(&phone),
                false,
                &watching,
                |_, _, _| panic!("failed pass must not send"),
            )
            .is_err()
    );
    assert_eq!(wakes.through, None);
    reader.reset();
    drop(writer);

    corrupt_unrecoverable(&path, b"corrupt header during startup");
    let mut rebuilt = Journal::open_or_repair(&path).unwrap();
    record(&mut rebuilt, Kind::Waiting);

    let opened = reader.at(&path).unwrap();
    assert!(opened.replaced);
    assert!(opened.lineage_changed);
    wakes.journal_replaced(opened.lineage_changed);
    let mut sent = Vec::new();
    wakes
        .poll(
            restart_at,
            wall,
            opened.journal,
            std::slice::from_ref(&phone),
            false,
            &watching,
            |_, wake, _| {
                sent.push(wake);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(sent, []);
    assert_eq!(wakes.through, Some(0));

    // Next pass reads rebuilt ordinal 1 and wakes `[Wake::Needs]`, coalescing
    // the pending `clear` from old `owed.shown`.
    let opened = reader.at(&path).unwrap();
    wakes
        .poll(
            restart_at,
            wall,
            opened.journal,
            std::slice::from_ref(&phone),
            false,
            &watching,
            |_, wake, _| {
                sent.push(wake);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(sent, []);
    let due = restart_at + URGENT_COALESCE;
    let opened = reader.at(&path).unwrap();
    wakes
        .poll(
            due,
            BEGAN + due.saturating_duration_since(start).as_secs(),
            opened.journal,
            std::slice::from_ref(&phone),
            false,
            &watching,
            |_, wake, _| {
                sent.push(wake);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(sent, [Wake::Needs]);
    drop(rebuilt);

    // 2. Restart directly onto an empty rebuilt journal whose lineage differs
    // from `phone-wakes.json`: emits one `Wake::Clear` for `owed.shown`.
    corrupt_unrecoverable(&path, b"corrupt header empty restart");
    let mut empty_rebuilt = Journal::open_or_repair(&path).unwrap();
    let mut wakes = Wakes {
        owed: Owed::load(&owed_path),
        ..Wakes::default()
    };
    let mut sent = Vec::new();
    let mut urgencies = Vec::new();
    for at in [restart_at, restart_at, restart_at + QUIET_COALESCE] {
        let wall = BEGAN + at.saturating_duration_since(start).as_secs();
        wakes
            .poll(
                at,
                wall,
                &mut empty_rebuilt,
                std::slice::from_ref(&phone),
                false,
                &watching,
                |_, wake, urgency| {
                    sent.push(wake);
                    urgencies.push(urgency);
                    Ok(())
                },
            )
            .unwrap();
    }
    assert_eq!(sent, [Wake::Clear]);
    assert_eq!(urgencies, [Urgency::Normal]);
}

#[test]
fn pre_lineage_journal_rebuilt_empty_wakes_rebuilt_notice() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("agent-attention.sqlite3");
    let owed_path = root.path().join("phone-wakes.json");
    let phone = enrolment("https://fcm.googleapis.com/fcm/send/phone");
    let watching = Watching::default();
    let start = Instant::now();

    // Create a pre-lineage DB (`attention_lineage` absent) with ordinals 1..=2.
    let mut writer = Journal::open(&path).unwrap();
    record(&mut writer, Kind::Waiting);
    record(&mut writer, Kind::Waiting);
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
    let mut wakes = Wakes::default();
    let poll = |wakes: &mut Wakes, reader: &mut Reader, now: Instant| {
        let mut sent = Vec::new();
        let wall = BEGAN + now.saturating_duration_since(start).as_secs();
        let opened = reader.at(&path).unwrap();
        let replaced = opened.replaced;
        if replaced {
            wakes.journal_replaced(opened.lineage_changed);
        }
        wakes
            .poll(
                now,
                wall,
                opened.journal,
                std::slice::from_ref(&phone),
                false,
                &watching,
                |_, wake, _| {
                    sent.push(wake);
                    Ok(())
                },
            )
            .unwrap();
        (sent, replaced)
    };
    assert_eq!(poll(&mut wakes, &mut reader, start), (vec![], false));
    assert_eq!(wakes.through, Some(2));
    assert_eq!(wakes.lineage, None);

    corrupt_unrecoverable(&path, b"corrupt pre-lineage header");
    let mut rebuilt = Journal::open_or_repair(&path).unwrap();
    let new_one = record(&mut rebuilt, Kind::Waiting);

    let rebuilt_at = start + MIN_INTERVAL;
    assert_eq!(poll(&mut wakes, &mut reader, rebuilt_at), (vec![], true));
    assert!(wakes.lineage.is_some());
    let woke = rebuilt_at + URGENT_COALESCE;
    assert_eq!(
        poll(&mut wakes, &mut reader, woke),
        (vec![Wake::Needs], false)
    );
    let quiet_check = woke + MIN_INTERVAL + QUIET_COALESCE;
    assert_eq!(poll(&mut wakes, &mut reader, quiet_check), (vec![], false));

    // Acknowledging rebuilt ordinal 1 clears normally.
    rebuilt.acknowledge(new_one.id).unwrap();
    let cleared = quiet_check + MIN_INTERVAL;
    assert_eq!(poll(&mut wakes, &mut reader, cleared), (vec![], false));
    assert_eq!(
        poll(&mut wakes, &mut reader, cleared + QUIET_COALESCE),
        (vec![Wake::Clear], false)
    );

    // 2. Startup case: pre-lineage `phone-wakes.json` (`through == 2`,
    // `lineage == None`) starts against an already-rebuilt DB (`watermark == 1`,
    // `current_lineage.is_some()`).
    let mut rebuilt_for_startup = Journal::open(&root.path().join("startup.sqlite3")).unwrap();
    record(&mut rebuilt_for_startup, Kind::Waiting);
    Owed {
        through: 2,
        lineage: None,
        phones: BTreeMap::new(),
        shown: BTreeMap::from([(phone.phone.clone(), BTreeSet::from([1, 2]))]),
    }
    .save(&owed_path)
    .unwrap();
    let mut restarted = Wakes {
        owed: Owed::load(&owed_path),
        ..Wakes::default()
    };
    let mut sent = Vec::new();
    for at in [start, start, start + URGENT_COALESCE] {
        let wall = BEGAN + at.saturating_duration_since(start).as_secs();
        restarted
            .poll(
                at,
                wall,
                &mut rebuilt_for_startup,
                std::slice::from_ref(&phone),
                false,
                &watching,
                |_, wake, _| {
                    sent.push(wake);
                    Ok(())
                },
            )
            .unwrap();
    }
    assert_eq!(sent, [Wake::Needs]);
    assert_eq!(restarted.through, Some(1));
}

static OWED_SAVES: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

pub(super) fn record_owed_save(path: &Path) {
    OWED_SAVES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(path.to_owned());
}

fn owed_save_count(path: &Path) -> usize {
    OWED_SAVES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .filter(|saved| saved.as_path() == path)
        .count()
}

#[test]
fn owed_saves_coalesce_notice_lifecycle_and_flush_on_stop() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir().unwrap();
    let (paths, keys) = registered(root.path(), &[9]);
    let owed_path = paths.journal.with_file_name("phone-wakes.json");
    let mut journal = Journal::open(&paths.journal).unwrap();
    let (stop, stopping) = bounded(1);
    let (sent_tx, sent_rx) = crossbeam_channel::unbounded();
    let worker = thread::spawn(move || {
        run_with_coalesce(
            &paths,
            &keys,
            stopping,
            Duration::from_millis(20),
            Duration::from_secs(30),
            |_| Watching::default(),
            |_, wake, _| {
                let _ = sent_tx.send(wake);
                Ok(())
            },
        );
    });

    // Wait for initial poll, then record a Waiting notice, let the wake send,
    // and acknowledge it — previously 3-4 whole-file double-fsync writes.
    thread::sleep(Duration::from_millis(100));
    let notice = record(&mut journal, Kind::Waiting);
    assert_eq!(
        sent_rx.recv_timeout(Duration::from_secs(10)).unwrap(),
        Wake::Needs
    );
    journal.acknowledge(notice.id).unwrap();
    thread::sleep(Duration::from_millis(100));

    // During the 30s coalesce window, zero intermediate rewrites occur.
    assert_eq!(
        owed_save_count(&owed_path),
        0,
        "intermediate notice transitions must coalesce instead of rewriting phone-wakes.json"
    );

    // Clean shutdown flushes the final coalesced snapshot exactly once with 0o600 mode.
    stop.send(()).unwrap();
    worker.join().unwrap();
    assert_eq!(owed_save_count(&owed_path), 1);
    let mode = fs::metadata(&owed_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let loaded = Owed::load(&owed_path).expect("flushed snapshot must parse");
    assert!(loaded.through >= 1);
}

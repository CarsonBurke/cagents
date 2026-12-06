use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::PathBuf,
};

use p256::ecdsa::{Signature, VerifyingKey, signature::Verifier as _};
use tempfile::TempDir;

use super::*;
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
    use p256::elliptic_curve::sec1::ToEncodedPoint as _;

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
        receiver.public_key().to_encoded_point(false).as_bytes(),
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
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let journal = Journal::open(&root.path().join("agent-attention.sqlite3")).unwrap();
        Self {
            _root: root,
            journal,
            phone: enrolment("https://fcm.googleapis.com/fcm/send/phone"),
        }
    }

    fn record(&mut self, kind: Kind) -> Notice {
        let event = Event::session(
            TerminalId::new(),
            Provider::Claude,
            PathBuf::from("/private/workspace"),
            Evidence {
                key: "evidence".into(),
                kind,
            },
        );
        self.journal.record(event, false).unwrap().unwrap()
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
        let gone = wakes
            .poll(
                now,
                &mut self.journal,
                std::slice::from_ref(&self.phone),
                finished,
                |_, wake| {
                    sent.push(wake);
                    answer(wake)
                },
            )
            .unwrap();
        (sent, gone)
    }
}

fn enrolment(endpoint: &str) -> Enrolment {
    Enrolment {
        phone: "SHA256:phone".into(),
        generation: uuid::Uuid::nil(),
        endpoint: Url::parse(endpoint).unwrap(),
        p256dh: "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4"
            .into(),
        auth: "BTBZMqHH6r4Tts7J_aSIgg".into(),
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
    assert_eq!(
        fixture.poll(&mut wakes, start + COALESCE, false, ok).0,
        [Wake::Needs]
    );
    let later = start + COALESCE + MIN_INTERVAL;
    assert_eq!(fixture.poll(&mut wakes, later, false, ok).0, []);

    fixture.journal.acknowledge(first.id).unwrap();
    fixture.journal.acknowledge(second.id).unwrap();
    assert_eq!(fixture.poll(&mut wakes, later, false, ok).0, []);
    assert_eq!(
        fixture.poll(&mut wakes, later + COALESCE, false, ok).0,
        [Wake::Clear]
    );
    // Nothing changed since.
    let quiet = later + COALESCE + MIN_INTERVAL * 4;
    assert_eq!(fixture.poll(&mut wakes, quiet, false, ok).0, []);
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
    assert_eq!(fixture.poll(&mut wakes, start + COALESCE, false, ok).0, []);
    // The waiting one may show on the phone from before the daemon started.
    fixture.journal.acknowledge(shown.id).unwrap();
    fixture.poll(&mut wakes, start + COALESCE, false, ok);
    assert_eq!(
        fixture.poll(&mut wakes, start + COALESCE * 2, false, ok).0,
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
    assert_eq!(fixture.poll(&mut wakes, start + COALESCE, false, ok).0, []);

    let done = fixture.record(Kind::Succeeded);
    fixture.poll(&mut wakes, start + COALESCE, true, ok);
    let (sent, _) = fixture.poll(&mut wakes, start + COALESCE * 2, true, ok);
    assert_eq!(sent, [Wake::Done]);
    // Reading it elsewhere withdraws what the phone showed for it.
    fixture.journal.acknowledge(done.id).unwrap();
    let later = start + COALESCE * 2 + MIN_INTERVAL;
    fixture.poll(&mut wakes, later, true, ok);
    assert_eq!(
        fixture.poll(&mut wakes, later + COALESCE, true, ok).0,
        [Wake::Clear]
    );
    assert_eq!(
        (Wake::Done.urgency(), Wake::Done.topic()),
        ("normal", "done")
    );
    assert_eq!(
        (Wake::Needs.urgency(), Wake::Needs.topic()),
        ("high", "needs")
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
    let (sent, _) = fixture.poll(&mut wakes, start + COALESCE, false, |_| {
        Err(Failure::Later(Duration::from_secs(120)))
    });
    assert_eq!(sent, [Wake::Needs]);
    // Not again before the push service's wait is over.
    let waiting = start + COALESCE + Duration::from_secs(119);
    assert_eq!(fixture.poll(&mut wakes, waiting, false, ok).0, []);
    let (sent, gone) = fixture.poll(
        &mut wakes,
        start + COALESCE + Duration::from_secs(120),
        false,
        |_| Err(Failure::Gone),
    );
    assert_eq!(sent, [Wake::Needs]);
    assert_eq!(gone, [fixture.phone.clone()]);
}

#[test]
fn failures_are_retried_a_bounded_number_of_times() {
    let mut fixture = Fixture::new();
    let mut wakes = Wakes::default();
    let mut now = Instant::now();
    fixture.poll(&mut wakes, now, false, ok);
    fixture.record(Kind::Waiting);
    now += COALESCE;
    let mut attempts = 0;
    for _ in 0..10 {
        attempts += fixture
            .poll(&mut wakes, now, false, |_| Err(Failure::Retry))
            .0
            .len();
        now += Duration::from_secs(60);
    }
    assert_eq!(attempts, MAX_ATTEMPTS as usize);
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
    post(&local_agent(), &key, &phone, Wake::Needs, 1_000).unwrap();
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
        ("400 Bad Request", "", Failure::Refused),
    ] {
        let (url, peer) = endpoint(status, headers);
        let result = post(
            &local_agent(),
            &key,
            &enrolment(url.as_str()),
            Wake::Clear,
            1_000,
        );
        peer.join().unwrap();
        assert_eq!(result, Err(expected), "{status}");
    }
}

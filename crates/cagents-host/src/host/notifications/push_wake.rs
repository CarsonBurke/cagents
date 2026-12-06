//! Wakes each phone registered for Web Push when its attention changes, so
//! the app can fetch what changed and post its own notifications.
//!
//! A wake says nothing but "look" and why: its encrypted body is its class
//! and a random marker. Its urgency and topic are all the push service
//! learns from it. A wake for something
//! the person must act on, an agent waiting on them or failing, goes `high`,
//! which Android delivers at once even in Doze; the app always posts a
//! notification for it. Anything that can wait for the phone to be awake
//! anyway, a finished agent or a notice read elsewhere, goes `normal`. The
//! phone is never polled, and the computer sends nothing while attention is
//! unchanged.

use std::{
    collections::{BTreeSet, HashMap},
    io,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::Engine as _;
use crossbeam_channel::{Receiver, Sender, after, bounded, never, select_biased};
use url::Url;

use super::{journal::Journal, mobile_relay};
use crate::{
    mobile::{
        notify::Settings,
        pairing::AuthorizedKeys,
        push::{Enrolment, Enrolments, VapidKey, still_paired},
    },
    notifications::{Event, Kind, Target},
};

const BASE64: base64::engine::GeneralPurpose = base64::engine::general_purpose::URL_SAFE_NO_PAD;
const POLL: Duration = Duration::from_secs(1);
const WATCH_RETRY: Duration = Duration::from_secs(60);
/// How long a wake waits for the rest of a burst of attention.
const COALESCE: Duration = Duration::from_secs(2);
/// The least time between two wakes of one phone.
const MIN_INTERVAL: Duration = Duration::from_secs(5);
const MAX_ATTEMPTS: u32 = 3;
const MAX_RETRY_AFTER: Duration = Duration::from_secs(15 * 60);
/// The `sub` claim of every push: a contact the push service may use, which
/// must not identify the person.
const CONTACT: &str = "mailto:push@cagents.invalid";
const TOKEN_LIFETIME: Duration = Duration::from_secs(12 * 60 * 60);
/// Notices remembered as woken for at most; the oldest are forgotten.
const MAX_WOKEN: usize = 1024;

/// What a wake is for, in increasing urgency. Each class has its own push
/// service topic, so a push service that collapses pending wakes by topic
/// replaces one only with another of its class. Services collapse only
/// partly, so the coalescing here is what bounds the wakes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Wake {
    /// A notice the phone was woken for was read, answered or withdrawn.
    Clear,
    /// An agent finished, for a person who asked to hear about that.
    Done,
    /// An agent waits on the person, or failed.
    Needs,
}

impl Wake {
    fn urgency(self) -> &'static str {
        match self {
            Self::Needs => "high",
            Self::Done | Self::Clear => "normal",
        }
    }

    /// The class the phone reads from the wake's body, so that it can still
    /// alert for a `Needs` wake when it can't reach the computer.
    fn kind(self) -> &'static str {
        match self {
            Self::Needs => "n",
            Self::Done => "d",
            Self::Clear => "c",
        }
    }

    fn topic(self) -> &'static str {
        match self {
            Self::Needs => "needs",
            Self::Done => "done",
            Self::Clear => "clear",
        }
    }

    /// How long the push service keeps an undelivered wake.
    fn ttl(self) -> Duration {
        match self {
            Self::Needs => Duration::from_secs(60 * 60),
            Self::Done | Self::Clear => Duration::from_secs(6 * 60 * 60),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Failure {
    /// The registration is gone (404 or 410): stop sending to it.
    Gone,
    /// The push service asks to wait this long first.
    Later(Duration),
    /// The push service or network failed; another attempt may succeed.
    Retry,
    /// The push service refused this wake for good.
    Refused,
}

pub(super) struct Worker {
    stop: Sender<()>,
    thread: Option<JoinHandle<()>>,
}

pub(super) struct Paths {
    pub settings: PathBuf,
    pub enrolments: PathBuf,
    pub vapid: PathBuf,
    pub journal: PathBuf,
}

impl Worker {
    pub(super) fn start(paths: Paths, keys: AuthorizedKeys) -> io::Result<Self> {
        let (stop, stopping) = bounded(1);
        let thread = thread::Builder::new()
            .name("cagentsd-push-wake".into())
            .spawn(move || {
                let http = mobile_relay::Http::new();
                let mut counts = Counts::default();
                run(&paths, &keys, stopping, |enrolment, wake| {
                    let key = VapidKey::load_or_create(&paths.vapid).map_err(|_| {
                        tracing::warn!("Could not read this computer's push key");
                        Failure::Retry
                    })?;
                    let result = post(http.agent(), &key, enrolment, wake, now_seconds());
                    if result.is_ok() {
                        counts.sent(wake);
                    }
                    result
                });
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.stop.try_send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Wakes sent since the daemon started, logged with each one so a session's
/// wakes per hour can be read back.
struct Counts {
    since: Instant,
    high: u64,
    normal: u64,
}

impl Default for Counts {
    fn default() -> Self {
        Self {
            since: Instant::now(),
            high: 0,
            normal: 0,
        }
    }
}

impl Counts {
    fn sent(&mut self, wake: Wake) {
        match wake {
            Wake::Needs => self.high += 1,
            Wake::Done | Wake::Clear => self.normal += 1,
        }
        let hours = self.since.elapsed().as_secs_f64() / 3600.0;
        tracing::info!(
            urgency = wake.urgency(),
            high = self.high,
            normal = self.normal,
            per_hour = format!("{:.1}", (self.high + self.normal) as f64 / hours.max(1.0)),
            "Woke a paired phone"
        );
    }
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

fn run(
    paths: &Paths,
    keys: &AuthorizedKeys,
    stopping: Receiver<()>,
    mut send: impl FnMut(&Enrolment, Wake) -> Result<(), Failure>,
) {
    let mut wakes = Wakes::default();
    let mut journal = None;
    let (wake, changed) = bounded(1);
    let watch_failed = Arc::new(AtomicBool::new(false));
    let watch = || {
        (
            mobile_relay::watch_settings(&paths.enrolments, &wake, &watch_failed),
            Instant::now() + WATCH_RETRY,
        )
    };
    let (mut watching, mut watch_retry) = watch();
    loop {
        if watching.is_none() && Instant::now() >= watch_retry {
            (watching, watch_retry) = watch();
        }
        let enrolments = Enrolments::load(&paths.enrolments).unwrap_or_default();
        if enrolments.phones.is_empty() {
            // Nothing to wake: forget the journal, so registering starts
            // from the attention of that moment.
            journal = None;
            wakes = Wakes::default();
        } else {
            if journal.is_none() {
                journal = Journal::open_reader(&paths.journal).ok();
            }
            let finished = Settings::load(&paths.settings).is_ok_and(|settings| settings.finished);
            if let Some(reader) = &mut journal {
                let outcome = wakes.poll(
                    Instant::now(),
                    reader,
                    &enrolments.phones,
                    finished,
                    |phone, wake| match still_paired(keys, phone) {
                        Ok(true) => send(phone, wake),
                        Ok(false) => Err(Failure::Gone),
                        Err(_) => Err(Failure::Retry),
                    },
                );
                match outcome {
                    Ok(gone) if !gone.is_empty() => {
                        let _ = Enrolments::update(&paths.enrolments, |enrolments| {
                            enrolments.phones.retain(|phone| {
                                !gone.iter().any(|gone| {
                                    gone.phone == phone.phone && gone.endpoint == phone.endpoint
                                })
                            })
                        });
                    }
                    Ok(_) => {}
                    // Reopen on the next pass; nothing was sent on a failed read.
                    Err(_) => journal = None,
                }
            }
        }
        let tick = if journal.is_some() {
            after(POLL)
        } else if watching.is_some() {
            never()
        } else {
            after(watch_retry.saturating_duration_since(Instant::now()))
        };
        select_biased! {
            recv(stopping) -> _ => return,
            recv(changed) -> _ => {
                if watch_failed.swap(false, Ordering::AcqRel) {
                    watching = None;
                    watch_retry = Instant::now() + WATCH_RETRY;
                } else if watching.is_some() {
                    (watching, watch_retry) = watch();
                }
            }
            recv(tick) -> _ => {}
        }
    }
}

/// Which wakes are due, from what the attention journal shows.
#[derive(Default)]
pub(super) struct Wakes {
    /// Notices already considered, starting with those present at startup.
    through: Option<i64>,
    /// Unread notices a phone was woken for, which a later clear wakes it
    /// for again.
    woken: BTreeSet<i64>,
    phones: HashMap<String, Lane>,
}

#[derive(Default)]
struct Lane {
    endpoint: Option<Url>,
    pending: Option<Pending>,
    ready_at: Option<Instant>,
}

struct Pending {
    wake: Wake,
    due: Instant,
    attempts: u32,
    /// The notices this wake is for; a `Clear` wake is for none.
    notices: BTreeSet<i64>,
}

impl Wakes {
    /// Queues what changed since the last pass, then sends each phone's wake
    /// once it is due. Returns the registrations to drop.
    pub(super) fn poll(
        &mut self,
        now: Instant,
        journal: &mut Journal,
        phones: &[Enrolment],
        finished: bool,
        mut send: impl FnMut(&Enrolment, Wake) -> Result<(), Failure>,
    ) -> Result<Vec<Enrolment>, diesel::result::Error> {
        let latest = journal.latest_ordinal()?;
        let Some(through) = self.through else {
            // Whatever is unread when the wakes start may already show on a
            // phone, so reading it later wakes the phone to clear it.
            self.woken = journal
                .unread_notices_since(0, latest)?
                .into_iter()
                .filter(|(_, event)| classify(event, finished).is_some())
                .map(|(ordinal, _)| ordinal)
                .collect();
            self.through = Some(latest);
            return Ok(Vec::new());
        };
        let mut wake = None;
        let mut notices = BTreeSet::new();
        if latest > through {
            for (ordinal, event) in journal.unread_notices_since(through, latest)? {
                let Some(class) = classify(&event, finished) else {
                    continue;
                };
                notices.insert(ordinal);
                wake = wake.max(Some(class));
            }
            self.through = Some(latest);
        }
        if !self.woken.is_empty() {
            let unread = journal.unread_among(&self.woken)?;
            if unread.len() < self.woken.len() {
                self.woken = unread;
                wake = wake.max(Some(Wake::Clear));
            }
        }

        self.phones
            .retain(|phone, _| phones.iter().any(|enrolment| enrolment.phone == *phone));
        let mut gone = Vec::new();
        for enrolment in phones {
            let lane = self.phones.entry(enrolment.phone.clone()).or_default();
            if lane.endpoint.as_ref() != Some(&enrolment.endpoint) {
                // A new registration starts with no backlog or cooldown.
                *lane = Lane {
                    endpoint: Some(enrolment.endpoint.clone()),
                    ..Lane::default()
                };
            }
            if let Some(wake) = wake {
                let pending = lane.pending.get_or_insert(Pending {
                    wake,
                    due: now + COALESCE,
                    attempts: 0,
                    notices: BTreeSet::new(),
                });
                pending.wake = pending.wake.max(wake);
                pending.notices.extend(&notices);
            }
            let Some(pending) = &mut lane.pending else {
                continue;
            };
            if now < pending.due || lane.ready_at.is_some_and(|ready| now < ready) {
                continue;
            }
            pending.attempts += 1;
            match send(enrolment, pending.wake) {
                Ok(()) => {
                    self.woken.extend(&pending.notices);
                    while self.woken.len() > MAX_WOKEN {
                        self.woken.pop_first();
                    }
                    lane.pending = None;
                    lane.ready_at = Some(now + MIN_INTERVAL);
                }
                Err(Failure::Gone) => {
                    gone.push(enrolment.clone());
                    self.phones.remove(&enrolment.phone);
                }
                Err(Failure::Refused) => {
                    lane.pending = None;
                    lane.ready_at = Some(now + MIN_INTERVAL);
                }
                Err(Failure::Later(wait)) => {
                    lane.ready_at = Some(now + wait.clamp(MIN_INTERVAL, MAX_RETRY_AFTER));
                    if pending.attempts >= MAX_ATTEMPTS {
                        lane.pending = None;
                    }
                }
                Err(Failure::Retry) => {
                    lane.ready_at =
                        Some(now + MIN_INTERVAL.max(Duration::from_secs(1 << pending.attempts)));
                    if pending.attempts >= MAX_ATTEMPTS {
                        lane.pending = None;
                    }
                }
            }
        }
        Ok(gone)
    }
}

/// The wake a journal notice calls for, if any: the same notices the ntfy
/// relay alerts for.
fn classify(event: &str, finished: bool) -> Option<Wake> {
    let event = Event::from_journal(event).ok()?;
    if !matches!(event.target, Target::Session(_) | Target::AgentRun(_)) {
        return None;
    }
    match event.evidence.kind {
        Kind::Waiting | Kind::Failed => Some(Wake::Needs),
        Kind::Succeeded if finished => Some(Wake::Done),
        _ => None,
    }
}

/// Sends one wake.
fn post(
    agent: &ureq::Agent,
    key: &VapidKey,
    enrolment: &Enrolment,
    wake: Wake,
    now_seconds: u64,
) -> Result<(), Failure> {
    let (public, auth) = enrolment.keys().map_err(|_| Failure::Gone)?;
    let mut marker = [0u8; 16];
    let mut salt = [0u8; 16];
    getrandom::fill(&mut marker).map_err(|_| Failure::Retry)?;
    getrandom::fill(&mut salt).map_err(|_| Failure::Retry)?;
    let sender = ephemeral_key().ok_or(Failure::Retry)?;
    let plaintext = format!("{}:{}", wake.kind(), BASE64.encode(marker));
    let body = encrypt(&public, &auth, plaintext.as_bytes(), &sender, salt).ok_or(Failure::Gone)?;
    let authorization = vapid_authorization(key.secret(), &enrolment.endpoint, now_seconds);
    // The endpoint is a capability, and the push service may echo it. Keep
    // even library debug diagnostics on this thread from recording it.
    let response =
        tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::default(), || {
            agent
                .post(enrolment.endpoint.as_str())
                .header("Content-Encoding", "aes128gcm")
                .header("Content-Type", "application/octet-stream")
                .header("TTL", wake.ttl().as_secs().to_string())
                .header("Urgency", wake.urgency())
                .header("Topic", wake.topic())
                .header("Authorization", authorization)
                .send(&body[..])
        })
        .map_err(|_| Failure::Retry)?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    Err(match status.as_u16() {
        404 | 410 => Failure::Gone,
        429 => Failure::Later(Duration::from_secs(
            response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
                .unwrap_or(60),
        )),
        _ if status.is_server_error() => Failure::Retry,
        _ => Failure::Refused,
    })
}

fn ephemeral_key() -> Option<p256::SecretKey> {
    for _ in 0..4 {
        let mut scalar = [0u8; 32];
        getrandom::fill(&mut scalar).ok()?;
        if let Ok(key) = p256::SecretKey::from_slice(&scalar) {
            return Some(key);
        }
    }
    None
}

/// `plaintext` encrypted to a push subscription as RFC 8291 specifies, in
/// a single aes128gcm record (RFC 8188) from `sender`'s key and `salt`.
fn encrypt(
    receiver: &[u8; 65],
    auth: &[u8; 16],
    plaintext: &[u8],
    sender: &p256::SecretKey,
    salt: [u8; 16],
) -> Option<Vec<u8>> {
    use aes_gcm::{Aes128Gcm, KeyInit, aead::Aead};
    use p256::elliptic_curve::sec1::ToEncodedPoint as _;
    use sha2::Sha256;

    let receiver_key = p256::PublicKey::from_sec1_bytes(receiver).ok()?;
    let sender_public = sender.public_key().to_encoded_point(false);
    let shared = p256::ecdh::diffie_hellman(sender.to_nonzero_scalar(), receiver_key.as_affine());

    let mut key_info = Vec::with_capacity(14 + 65 + 65);
    key_info.extend_from_slice(b"WebPush: info\0");
    key_info.extend_from_slice(receiver);
    key_info.extend_from_slice(sender_public.as_bytes());
    let mut ikm = [0u8; 32];
    hkdf::Hkdf::<Sha256>::new(Some(auth), shared.raw_secret_bytes())
        .expand(&key_info, &mut ikm)
        .ok()?;
    let content = hkdf::Hkdf::<Sha256>::new(Some(&salt), &ikm);
    let mut cek = [0u8; 16];
    let mut nonce = [0u8; 12];
    content
        .expand(b"Content-Encoding: aes128gcm\0", &mut cek)
        .ok()?;
    content
        .expand(b"Content-Encoding: nonce\0", &mut nonce)
        .ok()?;

    // The only record is the last, so its padding delimiter is 2.
    let mut record = Vec::with_capacity(plaintext.len() + 1);
    record.extend_from_slice(plaintext);
    record.push(2);
    let sealed = Aes128Gcm::new(&cek.into())
        .encrypt(&nonce.into(), &record[..])
        .ok()?;

    let mut body = Vec::with_capacity(16 + 4 + 1 + 65 + sealed.len());
    body.extend_from_slice(&salt);
    body.extend_from_slice(&4096u32.to_be_bytes());
    body.push(65);
    body.extend_from_slice(sender_public.as_bytes());
    body.extend_from_slice(&sealed);
    Some(body)
}

/// The `Authorization` header that proves a push comes from the key its
/// endpoint was registered with (RFC 8292).
fn vapid_authorization(key: &p256::SecretKey, endpoint: &Url, now_seconds: u64) -> String {
    use p256::{
        ecdsa::{Signature, SigningKey, signature::Signer as _},
        elliptic_curve::sec1::ToEncodedPoint as _,
    };

    let header = BASE64.encode(br#"{"typ":"JWT","alg":"ES256"}"#);
    let claims = serde_json::json!({
        "aud": endpoint.origin().ascii_serialization(),
        "exp": now_seconds + TOKEN_LIFETIME.as_secs(),
        "sub": CONTACT,
    });
    let claims = BASE64.encode(claims.to_string());
    let signed = format!("{header}.{claims}");
    let signature: Signature = SigningKey::from(key).sign(signed.as_bytes());
    let public = BASE64.encode(key.public_key().to_encoded_point(false).as_bytes());
    format!(
        "vapid t={signed}.{}, k={public}",
        BASE64.encode(signature.to_bytes())
    )
}

#[cfg(test)]
mod tests;

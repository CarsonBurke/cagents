//! Wakes each phone registered for Web Push when its attention changes, so
//! the app can fetch what changed and post its own notifications.
//!
//! A wake says nothing but "look" and why: its encrypted body is its class
//! and a random marker. Its urgency and topic are all the push service
//! learns from it. A wake for something the person must act on, an agent
//! waiting on them or failing, goes `high`, which Android delivers at once
//! even in Doze, and is sent only while that notice is unread, so the app
//! has something to show for it. Anything that can wait for the phone to be
//! awake anyway, a finished agent or a notice read elsewhere, goes `normal`
//! and gathers changes for longer. The computer sends nothing while
//! attention is unchanged.
//!
//! A phone whose app watches its notices sees them live, so it isn't woken
//! while it does. Once its watch ends, it is woken for what came meanwhile
//! and is still unread, which the app showed only on its own screen. A phone
//! is woken to withdraw an alert only for notices it was woken for, or that
//! showed on it from before the daemon started, and not for those read while
//! it watched, which it withdraws itself.
//!
//! What a phone is still to be woken for is kept beside the journal, so that
//! a new daemon sends what the last one had yet to.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::Engine as _;
use crossbeam_channel::{Receiver, Sender, after, bounded, never, select_biased};
use serde::{Deserialize, Serialize};
use url::Url;

use super::{
    journal::{Journal, Reader, lineage_changed},
    mobile_relay,
    phone_watch::{PhoneWatch, Watching},
};
use crate::{
    mobile::{
        notify::Settings,
        pairing::AuthorizedKeys,
        push::{Enrolment, Enrolments, VapidKey, read_private, still_paired},
    },
    notifications::{Event, Kind, Target},
};

const BASE64: base64::engine::GeneralPurpose = base64::engine::general_purpose::URL_SAFE_NO_PAD;
/// How often the journal is read while a phone is registered.
const POLL: Duration = Duration::from_secs(1);
/// How long dirty `phone-wakes.json` snapshots coalesce before an atomic
/// unsynced rename so a notice's arrive -> wake -> read -> clear transitions
/// write at most once per burst (and once on clean daemon shutdown).
const SAVE_COALESCE: Duration = Duration::from_secs(30);
/// The longest wait between attempts to read a journal that keeps failing.
const MAX_POLL_BACKOFF: Duration = Duration::from_secs(60);
const WATCH_RETRY: Duration = Duration::from_secs(60);
/// How long a `high` wake waits for the rest of a burst of attention.
const URGENT_COALESCE: Duration = Duration::from_secs(2);
/// How long a `normal` wake gathers changes; the phone has no hurry for it.
const QUIET_COALESCE: Duration = Duration::from_secs(30);
/// The least time between two wakes of one phone. The app fetches at most
/// this often anyway.
const MIN_INTERVAL: Duration = Duration::from_secs(10);
/// `high` wakes a phone gets in an hour; later ones in that hour go
/// `normal`, so a noisy agent can't keep the phone out of Doze.
const HIGH_PER_HOUR: usize = 20;
const HOUR: Duration = Duration::from_secs(60 * 60);
/// Attempts at a `normal` wake before it is dropped. A `high` one is tried
/// until its time to live is over.
const QUIET_ATTEMPTS: u32 = 3;
const MAX_BACKOFF: Duration = Duration::from_secs(5 * 60);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(15 * 60);
/// The `sub` claim of every push: a contact the push service may use, which
/// must not identify the person.
const CONTACT: &str = "mailto:push@cagents.invalid";
const TOKEN_LIFETIME: Duration = Duration::from_secs(12 * 60 * 60);
/// Notices remembered as woken for at most; the oldest are forgotten.
const MAX_WOKEN: usize = 1024;
/// Notices kept of one phone for a new daemon at most, the newest: those to wake
/// it for, and as many that show on it.
const MAX_OWED: usize = 256;

/// What a wake is for, in increasing urgency. Each class has its own push
/// service topic, so a push service that collapses pending wakes by topic
/// replaces one only with another of its class. Services collapse only
/// partly, so the coalescing here is what bounds the wakes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Wake {
    /// A notice the phone was woken for was read, answered or withdrawn.
    Clear,
    /// An agent finished, for a person who asked to hear about that.
    Done,
    /// An agent waits on the person, or failed.
    Needs,
}

impl Wake {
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

    /// How long the push service keeps an undelivered wake, and how long a
    /// `Needs` wake is retried.
    fn ttl(self) -> Duration {
        match self {
            Self::Needs => HOUR,
            Self::Done | Self::Clear => 6 * HOUR,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Urgency {
    High,
    Normal,
}

impl Urgency {
    fn as_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Normal => "normal",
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
    /// The push service doesn't accept this computer's key (401 or 403),
    /// such as after the key was made again; the phone must register again.
    Unauthorized,
    /// The push service refused this wake for good.
    Refused,
    /// The daemon is stopping, so nothing was sent: the next one sends it.
    Stopping,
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
    pub(super) fn start(
        paths: Paths,
        keys: AuthorizedKeys,
        phone_watch: Arc<PhoneWatch>,
    ) -> io::Result<Self> {
        let (stop, stopping) = bounded(1);
        let thread = thread::Builder::new()
            .name("cagentsd-push-wake".into())
            .spawn(move || {
                let http = mobile_relay::Http::new();
                let mut counts = Counts::default();
                let watching = |now| phone_watch.at(now);
                run(
                    &paths,
                    &keys,
                    stopping,
                    POLL,
                    watching,
                    |enrolment, wake, urgency| {
                        let key = VapidKey::load_or_create(&paths.vapid).map_err(|_| {
                            tracing::warn!("Could not read this computer's push key");
                            Failure::Retry
                        })?;
                        let result =
                            post(http.agent(), &key, enrolment, wake, urgency, now_seconds());
                        if result.is_ok() {
                            counts.sent(urgency);
                        }
                        result
                    },
                );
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
    fn sent(&mut self, urgency: Urgency) {
        match urgency {
            Urgency::High => self.high += 1,
            Urgency::Normal => self.normal += 1,
        }
        let hours = self.since.elapsed().as_secs_f64() / 3600.0;
        tracing::info!(
            urgency = urgency.as_str(),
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
    poll: Duration,
    phones_watching: impl Fn(Instant) -> Watching,
    send: impl FnMut(&Enrolment, Wake, Urgency) -> Result<(), Failure>,
) {
    run_with_coalesce(
        paths,
        keys,
        stopping,
        poll,
        SAVE_COALESCE,
        phones_watching,
        send,
    );
}

fn run_with_coalesce(
    paths: &Paths,
    keys: &AuthorizedKeys,
    stopping: Receiver<()>,
    poll: Duration,
    save_coalesce: Duration,
    phones_watching: impl Fn(Instant) -> Watching,
    mut send: impl FnMut(&Enrolment, Wake, Urgency) -> Result<(), Failure>,
) {
    let mut wakes = Wakes::default();
    let owed_path = paths.journal.with_file_name("phone-wakes.json");
    // What that file says, as far as this daemon knows.
    let mut saved = None;
    let mut dirty_since: Option<Instant> = None;
    let mut save_failed = false;
    let mut journal = Reader::default();
    // Journal reads that failed in a row, which lengthen the wait before
    // the next.
    let mut failures = 0u32;
    let (wake, changed) = bounded(1);
    let watch_failed = Arc::new(AtomicBool::new(false));
    let watch = || {
        (
            mobile_relay::watch_settings(&paths.enrolments, &wake, &watch_failed),
            Instant::now() + WATCH_RETRY,
        )
    };
    let (mut watching, mut watch_retry) = watch();
    let mut unreadable = false;
    loop {
        if watching.is_none() && Instant::now() >= watch_retry {
            (watching, watch_retry) = watch();
        }
        let enrolments = match Enrolments::load(&paths.enrolments) {
            Ok(enrolments) => {
                unreadable = false;
                enrolments
            }
            Err(error) => {
                // Wait for the file to change, as when nobody is enrolled.
                if !unreadable {
                    tracing::warn!(error, "Could not read phone push registrations");
                }
                unreadable = true;
                Enrolments::default()
            }
        };
        let enrolled = !enrolments.phones.is_empty();
        if !enrolled {
            // Nothing to wake: forget the journal, so registering starts
            // from the attention of that moment.
            journal = Reader::default();
            wakes = Wakes::default();
            failures = 0;
            saved = None;
            dirty_since = None;
            if !unreadable
                && let Err(error) = fs::remove_file(&owed_path)
                && error.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!(%error, "Could not forget the phone wakes to send");
            }
        } else {
            let finished = Settings::load(&paths.settings).is_ok_and(|settings| settings.finished);
            let outcome = journal.at(&paths.journal).and_then(|opened| {
                if opened.replaced {
                    tracing::info!(
                        lineage_changed = opened.lineage_changed,
                        "Attention journal was replaced; checking push wake state"
                    );
                    wakes.journal_replaced(opened.lineage_changed);
                }
                if wakes.through.is_none() {
                    wakes.owed = Owed::load(&owed_path);
                }
                let now = Instant::now();
                let gone = wakes.poll(
                    now,
                    now_seconds(),
                    opened.journal,
                    &enrolments.phones,
                    finished,
                    &phones_watching(now),
                    |phone, wake, urgency| {
                        // Each request may take seconds; the daemon's stop
                        // waits for the one under way, not for every phone's.
                        if !stopping.is_empty() {
                            return Err(Failure::Stopping);
                        }
                        match still_paired(keys, phone) {
                            Ok(true) => send(phone, wake, urgency),
                            Ok(false) => Err(Failure::Gone),
                            Err(_) => Err(Failure::Retry),
                        }
                    },
                );
                gone.map_err(|error| error.to_string())
            });
            match outcome {
                Ok(gone) => {
                    failures = 0;
                    if !gone.is_empty() {
                        let _ = Enrolments::update(&paths.enrolments, |enrolments| {
                            enrolments.phones.retain(|phone| {
                                !gone.iter().any(|gone| {
                                    gone.phone == phone.phone && gone.endpoint == phone.endpoint
                                })
                            })
                        });
                    }
                }
                Err(error) => {
                    if failures == 0 {
                        tracing::warn!(%error, "Could not read attention to wake phones");
                    }
                    failures += 1;
                    // Reopen on the next pass, keeping the last observed file
                    // identity so a live replacement is still detected.
                    journal.reset();
                }
            }
            let owed = wakes.owed();
            if owed.is_some() && owed != saved {
                let since = *dirty_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= save_coalesce {
                    match owed.as_ref().map(|owed| owed.save(&owed_path)) {
                        Some(Err(error)) => {
                            if !save_failed {
                                tracing::warn!(%error, "Could not save the phone wakes to send");
                            }
                            save_failed = true;
                        }
                        _ => {
                            save_failed = false;
                            saved = owed;
                            dirty_since = None;
                        }
                    }
                }
            } else {
                dirty_since = None;
            }
        }
        let tick = if enrolled {
            after(
                poll.saturating_mul(1 << failures.min(16))
                    .min(MAX_POLL_BACKOFF.max(poll)),
            )
        } else if watching.is_some() {
            never()
        } else {
            after(watch_retry.saturating_duration_since(Instant::now()))
        };
        select_biased! {
            recv(stopping) -> _ => {
                // Flush any coalesced wake state once on clean shutdown so the
                // successor daemon picks up right where this one stopped.
                let owed = wakes.owed();
                if owed.is_some() && owed != saved
                    && let Some(Err(error)) = owed.as_ref().map(|owed| owed.save(&owed_path))
                {
                    tracing::warn!(%error, "Could not save the phone wakes to send");
                }
                return;
            }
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

/// What the phones are still to be woken for, which a new daemon takes over.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Owed {
    /// The latest notice considered. What came after it is news.
    through: i64,
    /// The journal lineage `through`, `phones`, and `shown` ordinals belong to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lineage: Option<String>,
    /// The phones owed a wake, by fingerprint.
    phones: BTreeMap<String, OwedPhone>,
    /// The unread notices that may show on each phone. One read by the time
    /// the next daemon looks still has to leave it.
    shown: BTreeMap<String, BTreeSet<i64>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct OwedPhone {
    /// Notices it was not woken for.
    notices: BTreeMap<i64, Unwoken>,
    /// Whether a notice it was woken for has been read since.
    clear: bool,
}

/// A notice a phone was not woken for yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Unwoken {
    /// The wake it calls for.
    wake: Wake,
    /// When it was found, in seconds since the Unix epoch, which a later
    /// daemon can tell its age from.
    at: u64,
}

impl Unwoken {
    /// How long a daemon that finds it at `now` may still wake a phone for it.
    /// `None` once the push service would have dropped its wake.
    fn remaining(self, now: u64) -> Option<Duration> {
        self.wake
            .ttl()
            .checked_sub(Duration::from_secs(now.saturating_sub(self.at)))
            .filter(|remaining| !remaining.is_zero())
    }
}

impl Owed {
    /// What the last daemon left. `None` where it left nothing that can be
    /// read, which leaves what is unread to count as shown.
    fn load(path: &Path) -> Option<Self> {
        let read = read_private(path).and_then(|bytes| {
            bytes
                .map(|bytes| serde_json::from_slice(&bytes))
                .transpose()
                .map_err(io::Error::from)
        });
        read.unwrap_or_else(|error| {
            tracing::warn!(%error, "Could not read the phone wakes left to send");
            None
        })
    }

    /// Atomically replaces `path` with `0o600` permissions without calling
    /// `sync_all` on either the file or parent directory: `phone-wakes.json`
    /// is best-effort restart continuity (unread notices remain durable in
    /// `attention.sqlite3`), so crash-atomic rename suffices with zero fsyncs.
    fn save(&self, path: &Path) -> io::Result<()> {
        write_owed_unsynced(path, &serde_json::to_vec(self)?)
    }
}

fn write_owed_unsynced(path: &Path, contents: &[u8]) -> io::Result<()> {
    use std::{io::Write as _, os::unix::fs::PermissionsExt as _};
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::other("no directory"))?;
    let mut file = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o600))
        .tempfile_in(directory)?;
    file.write_all(contents)?;
    file.persist(path).map_err(|error| error.error)?;
    #[cfg(test)]
    tests::record_owed_save(path);
    Ok(())
}

/// Which wakes are due, from what the attention journal shows.
#[derive(Default)]
pub(super) struct Wakes {
    /// What the last daemon had yet to send, until the first pass takes it.
    owed: Option<Owed>,
    /// Notices already considered, starting with those present at startup.
    through: Option<i64>,
    /// The journal lineage `through` and tracked phone ordinals belong to.
    lineage: Option<String>,
    /// When the previous pass read the journal.
    polled: Option<Instant>,
    /// Whether the journal file was replaced since the previous pass.
    journal_replaced: bool,
    /// Whether the reader observed a lineage change since the previous pass.
    lineage_reset: bool,
    phones: HashMap<String, Lane>,
}

#[derive(Default)]
struct Lane {
    endpoint: Option<Url>,
    pending: Option<Pending>,
    ready_at: Option<Instant>,
    /// When this phone's `high` wakes of the last hour went.
    high: VecDeque<Instant>,
    /// Whether the push service's refusal of this computer's key was logged.
    unauthorized: bool,
    /// Unread notices that may show as alerts on this phone: those it was
    /// woken for, and for a phone registered at startup, those unread then.
    /// Reading one wakes the phone to withdraw it.
    shown: BTreeSet<i64>,
    /// Notices that would have woken this phone while it watched. The app
    /// showed them only on its screen, so they wake it once its watch ends, if
    /// still unread.
    seen_live: BTreeMap<i64, Unwoken>,
    /// Whether the phone watched at the previous pass.
    watching: bool,
}

impl Lane {
    /// A new registration starts with no backlog or cooldown. What showed
    /// on the phone still does.
    fn registered(&mut self, endpoint: &Url) {
        if self.endpoint.as_ref() != Some(endpoint) {
            self.endpoint = Some(endpoint.clone());
            self.pending = None;
            self.ready_at = None;
            self.high.clear();
            self.unauthorized = false;
        }
    }
}

/// Keeps the newest `MAX_WOKEN` of `notices`.
fn cap<V>(notices: &mut BTreeMap<i64, V>) {
    while notices.len() > MAX_WOKEN {
        notices.pop_first();
    }
}

fn cap_set(notices: &mut BTreeSet<i64>) {
    while notices.len() > MAX_WOKEN {
        notices.pop_first();
    }
}

struct Pending {
    /// How long a `Needs` wake is tried.
    until: Instant,
    /// When the notices that want a `Needs` wake are due, while there are any.
    needs_due: Option<Instant>,
    /// When the rest, which gather for longer, is due, while there is any.
    quiet_due: Option<Instant>,
    attempts: u32,
    /// The notices this wake is for.
    notices: BTreeMap<i64, Unwoken>,
    /// Whether a notice the phone was woken for has been read since.
    clear: bool,
}

impl Pending {
    /// What the last daemon had yet to wake a phone for, as long as it would
    /// have tried: the daemon may have been away for days. A phone whose app
    /// was showing its notices has the time to connect again, and isn't woken.
    fn owed(owed: OwedPhone, now: Instant, wall: u64) -> Option<Self> {
        let mut notices = owed.notices;
        notices.retain(|_, notice| notice.remaining(wall).is_some());
        let remaining = notices
            .values()
            .filter(|notice| notice.wake == Wake::Needs)
            .filter_map(|notice| notice.remaining(wall))
            .max()
            .unwrap_or_default();
        let due = Some(now + QUIET_COALESCE);
        let pending = Self {
            until: now + remaining,
            needs_due: due,
            quiet_due: due,
            attempts: 0,
            notices,
            clear: owed.clear,
        };
        pending.wake().is_some().then_some(pending)
    }

    fn wake(&self) -> Option<Wake> {
        self.notices
            .values()
            .map(|notice| notice.wake)
            .max()
            .or(self.clear.then_some(Wake::Clear))
    }

    fn wants(&self, wake: Wake) -> bool {
        self.notices.values().any(|notice| notice.wake == wake)
    }

    /// When the wake goes: once anything it is still for is due.
    fn due(&self) -> Option<Instant> {
        self.needs_due.into_iter().chain(self.quiet_due).min()
    }

    /// Leaves out the notices no longer `unread`, and when they were due.
    fn forget_read(&mut self, unread: &BTreeSet<i64>) {
        self.notices.retain(|ordinal, _| unread.contains(ordinal));
        if !self.wants(Wake::Needs) {
            self.needs_due = None;
        }
        if !self.clear && !self.wants(Wake::Done) {
            self.quiet_due = None;
        }
    }

    /// Whether to stop trying `wake` after an attempt that failed.
    fn exhausted(&self, wake: Wake, now: Instant) -> bool {
        match wake {
            Wake::Needs => now >= self.until,
            Wake::Done | Wake::Clear => self.attempts >= QUIET_ATTEMPTS,
        }
    }
}

/// What the wakes read of the attention journal.
pub(super) trait Attention {
    fn lineage(&mut self) -> rusqlite::Result<Option<String>>;
    fn latest_ordinal(&mut self) -> rusqlite::Result<i64>;
    fn sequence_watermark(&mut self) -> rusqlite::Result<i64>;
    fn unread_notices_since(
        &mut self,
        after: i64,
        through: i64,
    ) -> rusqlite::Result<Vec<(i64, String)>>;
    fn unread_among(&mut self, ordinals: &BTreeSet<i64>) -> rusqlite::Result<BTreeSet<i64>>;
}

impl Attention for Journal {
    fn lineage(&mut self) -> rusqlite::Result<Option<String>> {
        Journal::lineage(self)
    }

    fn latest_ordinal(&mut self) -> rusqlite::Result<i64> {
        Journal::latest_ordinal(self)
    }

    fn sequence_watermark(&mut self) -> rusqlite::Result<i64> {
        Journal::sequence_watermark(self)
    }

    fn unread_notices_since(
        &mut self,
        after: i64,
        through: i64,
    ) -> rusqlite::Result<Vec<(i64, String)>> {
        Journal::unread_notices_since(self, after, through)
    }

    fn unread_among(&mut self, ordinals: &BTreeSet<i64>) -> rusqlite::Result<BTreeSet<i64>> {
        Journal::unread_among(self, ordinals)
    }
}

impl Wakes {
    pub(super) fn journal_replaced(&mut self, lineage_changed: bool) {
        self.journal_replaced = true;
        self.lineage_reset |= lineage_changed;
    }

    /// What a daemon started now would have to send. `None` before the first
    /// pass, when that is still what the last one left.
    fn owed(&self) -> Option<Owed> {
        let phones = self.phones.iter().filter_map(|(phone, lane)| {
            let pending = lane.pending.as_ref();
            let mut notices: BTreeMap<i64, Unwoken> = pending
                .into_iter()
                .flat_map(|pending| &pending.notices)
                .chain(&lane.seen_live)
                .map(|(ordinal, notice)| (*ordinal, *notice))
                .collect();
            while notices.len() > MAX_OWED {
                notices.pop_first();
            }
            let clear = pending.is_some_and(|pending| pending.clear);
            (clear || !notices.is_empty()).then(|| (phone.clone(), OwedPhone { notices, clear }))
        });
        let shown = self
            .phones
            .iter()
            .filter(|(_, lane)| !lane.shown.is_empty())
            .map(|(phone, lane)| {
                let newest = lane.shown.iter().rev().take(MAX_OWED);
                (phone.clone(), newest.copied().collect())
            });
        Some(Owed {
            through: self.through?,
            lineage: self.lineage.clone(),
            phones: phones.collect(),
            shown: shown.collect(),
        })
    }

    /// Queues what changed since the last pass, then sends each phone's wake
    /// once it is due. `wall` is `now` in seconds since the Unix epoch.
    /// Returns the registrations to drop.
    pub(super) fn poll(
        &mut self,
        now: Instant,
        wall: u64,
        journal: &mut impl Attention,
        phones: &[Enrolment],
        finished: bool,
        watching: &Watching,
        mut send: impl FnMut(&Enrolment, Wake, Urgency) -> Result<(), Failure>,
    ) -> rusqlite::Result<Vec<Enrolment>> {
        let current_lineage = journal.lineage()?;
        let latest = journal.latest_ordinal()?;
        let watermark = journal.sequence_watermark()?;
        let Some(through) = self.through else {
            let replaced_lineage = self.lineage_reset
                || self.owed.as_ref().is_some_and(|owed| {
                    lineage_changed(owed.lineage.as_deref(), current_lineage.as_deref())
                        || (owed.lineage.is_none() && watermark < owed.through)
                });
            if replaced_lineage {
                tracing::info!(
                    "Attention journal lineage changed on startup; resetting push wake state"
                );
                let mut owed = self.owed.take().unwrap_or_default();
                for enrolment in phones {
                    let lane = self.phones.entry(enrolment.phone.clone()).or_default();
                    lane.registered(&enrolment.endpoint);
                    let had_shown = owed
                        .shown
                        .remove(&enrolment.phone)
                        .is_some_and(|shown| !shown.is_empty())
                        || owed
                            .phones
                            .remove(&enrolment.phone)
                            .is_some_and(|phone| phone.clear);
                    lane.shown.clear();
                    lane.seen_live.clear();
                    lane.pending = if had_shown {
                        Pending::owed(
                            OwedPhone {
                                notices: BTreeMap::new(),
                                clear: true,
                            },
                            now,
                            wall,
                        )
                    } else {
                        None
                    };
                }
                self.journal_replaced = false;
                self.lineage_reset = false;
                self.lineage = current_lineage;
                self.through = Some(0);
                self.polled = Some(now);
                return Ok(Vec::new());
            }
            // Whatever is unread when the wakes start may already show on a
            // phone registered then, so reading it later wakes that phone to
            // clear it. That leaves out what the last daemon had yet to wake
            // it for, or never saw. What the last daemon knew to show there and
            // was read since is cleared by the next pass.
            let through = self
                .owed
                .as_ref()
                .map_or(latest, |owed| owed.through.min(watermark).min(latest));
            let mut initial: BTreeSet<i64> = journal
                .unread_notices_since(0, through)?
                .into_iter()
                .filter(|(_, event)| classify(event, finished).is_some())
                .map(|(ordinal, _)| ordinal)
                .collect();
            cap_set(&mut initial);
            let mut owed = self.owed.take().unwrap_or_default();
            for enrolment in phones {
                let lane = self.phones.entry(enrolment.phone.clone()).or_default();
                lane.registered(&enrolment.endpoint);
                let shown = owed.shown.remove(&enrolment.phone).unwrap_or_default();
                let owed = owed.phones.remove(&enrolment.phone).unwrap_or_default();
                lane.shown = initial
                    .iter()
                    .filter(|ordinal| !owed.notices.contains_key(*ordinal))
                    .copied()
                    .chain(shown)
                    .collect();
                cap_set(&mut lane.shown);
                lane.pending = Pending::owed(owed, now, wall);
            }
            self.journal_replaced = false;
            self.lineage_reset = false;
            self.lineage = current_lineage;
            self.through = Some(through);
            self.polled = Some(now);
            return Ok(Vec::new());
        };
        let reset = self.lineage_reset
            || lineage_changed(self.lineage.as_deref(), current_lineage.as_deref())
            || (self.journal_replaced && self.lineage.is_none() && watermark < through);
        let clamped_through = if reset { 0 } else { through.min(watermark) };
        let clamped = !reset && clamped_through < through;
        let effective_through = clamped_through;
        // Every journal read happens before any state changes, so a failed
        // read leaves the next pass to see the same news and clears.
        let mut news = BTreeMap::new();
        if latest > effective_through {
            for (ordinal, event) in journal.unread_notices_since(effective_through, latest)? {
                if let Some(wake) = classify(&event, finished) {
                    news.insert(ordinal, Unwoken { wake, at: wall });
                }
            }
        }
        // Which of the notices any phone may show, could see, or waits to be
        // woken for are still unread. On a rebuilt journal whose lineage
        // changed, old tracked ordinals belong to the replaced file and must
        // not be matched against new notices. On a partial salvage whose
        // sequence watermark dropped below `through`, ordinals above the
        // watermark were lost and must not linger to collide with new ones.
        let tracked: BTreeSet<i64> = if reset {
            news.keys().copied().collect()
        } else {
            self.phones
                .values()
                .flat_map(|lane| {
                    lane.shown
                        .iter()
                        .chain(lane.seen_live.keys())
                        .chain(
                            lane.pending
                                .iter()
                                .flat_map(|pending| pending.notices.keys()),
                        )
                        .copied()
                        .filter(|ordinal| !clamped || *ordinal <= watermark)
                })
                .chain(news.keys().copied())
                .collect()
        };
        let unread = if tracked.is_empty() {
            BTreeSet::new()
        } else {
            journal.unread_among(&tracked)?
        };

        self.journal_replaced = false;
        self.lineage_reset = false;
        self.lineage = current_lineage;
        let mut cleared_on_reset = BTreeSet::new();
        if reset {
            tracing::info!("Attention journal lineage changed; resetting push wake state");
            for (phone, lane) in &mut self.phones {
                let had_shown_or_clear = !lane.shown.is_empty()
                    || lane.pending.as_ref().is_some_and(|pending| pending.clear);
                if had_shown_or_clear {
                    cleared_on_reset.insert(phone.clone());
                }
                lane.shown.clear();
                lane.seen_live.clear();
                lane.pending = None;
            }
        } else if clamped {
            tracing::info!(
                from = through,
                to = clamped_through,
                "Attention journal sequence dropped after salvage; clamping push wake state"
            );
            for (phone, lane) in &mut self.phones {
                if lane.shown.iter().any(|ordinal| *ordinal > watermark) {
                    cleared_on_reset.insert(phone.clone());
                }
                lane.shown.retain(|ordinal| *ordinal <= watermark);
                lane.seen_live.retain(|ordinal, _| *ordinal <= watermark);
                lane.pending.take_if(|pending| {
                    pending.notices.retain(|ordinal, _| *ordinal <= watermark);
                    if !pending.wants(Wake::Needs) {
                        pending.needs_due = None;
                    }
                    if !pending.clear && !pending.wants(Wake::Done) {
                        pending.quiet_due = None;
                    }
                    pending.wake().is_none()
                });
            }
        }
        self.through = Some(if reset {
            latest
        } else if clamped {
            clamped_through.max(latest)
        } else {
            through.max(latest)
        });
        let since = self.polled.replace(now).unwrap_or(now);
        self.phones
            .retain(|phone, _| phones.iter().any(|enrolment| enrolment.phone == *phone));
        let mut gone = Vec::new();
        for enrolment in phones {
            let lane = self.phones.entry(enrolment.phone.clone()).or_default();
            lane.registered(&enrolment.endpoint);
            let shown = lane.shown.len();
            lane.shown.retain(|ordinal| unread.contains(ordinal));
            lane.seen_live.retain(|ordinal, _| unread.contains(ordinal));
            let read = lane.shown.len() < shown || cleared_on_reset.contains(&enrolment.phone);
            lane.pending.take_if(|pending| {
                pending.forget_read(&unread);
                pending.wake().is_none()
            });
            let fresh = news
                .iter()
                .filter(|(ordinal, _)| unread.contains(ordinal))
                .map(|(ordinal, notice)| (*ordinal, *notice));
            if watching.is_watching(&enrolment.phone) {
                // It sees these live, and withdraws what is read meanwhile.
                if let Some(pending) = lane.pending.take() {
                    lane.seen_live.extend(pending.notices);
                }
                lane.seen_live.extend(fresh);
                cap(&mut lane.seen_live);
                lane.watching = true;
                continue;
            }
            let mut notices: BTreeMap<i64, Unwoken> = fresh.collect();
            if std::mem::take(&mut lane.watching) {
                notices.append(&mut lane.seen_live);
            }
            // A notice read while the phone watched was withdrawn there.
            let cleared = read && !watching.watched_since(&enrolment.phone, since);
            let needs = notices.values().any(|notice| notice.wake == Wake::Needs);
            let quiet = cleared || notices.values().any(|notice| notice.wake == Wake::Done);
            if needs || quiet {
                let pending = lane.pending.get_or_insert_with(|| Pending {
                    until: now + Wake::Needs.ttl(),
                    needs_due: None,
                    quiet_due: None,
                    attempts: 0,
                    notices: BTreeMap::new(),
                    clear: false,
                });
                if needs {
                    // Each notice is tried for as long as if it had come
                    // alone, whatever wake it joins.
                    pending.until = now + Wake::Needs.ttl();
                    if pending.needs_due.is_none() {
                        pending.attempts = 0;
                    }
                    let due = now + URGENT_COALESCE;
                    pending.needs_due = Some(pending.needs_due.map_or(due, |at| at.min(due)));
                }
                if quiet {
                    pending.quiet_due.get_or_insert(now + QUIET_COALESCE);
                }
                pending.notices.extend(notices);
                pending.clear |= cleared;
            }
            let Some(pending) = &mut lane.pending else {
                continue;
            };
            if pending.due().is_some_and(|due| now < due)
                || lane.ready_at.is_some_and(|ready| now < ready)
            {
                continue;
            }
            let Some(wake) = pending.wake() else {
                continue;
            };
            while lane
                .high
                .front()
                .is_some_and(|sent| now.saturating_duration_since(*sent) >= HOUR)
            {
                lane.high.pop_front();
            }
            let urgency = if wake == Wake::Needs && lane.high.len() < HIGH_PER_HOUR {
                Urgency::High
            } else {
                Urgency::Normal
            };
            pending.attempts += 1;
            let wait = match send(enrolment, wake, urgency) {
                Ok(()) => {
                    lane.shown.extend(pending.notices.keys());
                    cap_set(&mut lane.shown);
                    if urgency == Urgency::High {
                        lane.high.push_back(now);
                    }
                    lane.pending = None;
                    lane.ready_at = Some(now + MIN_INTERVAL);
                    continue;
                }
                Err(Failure::Gone) => {
                    gone.push(enrolment.clone());
                    self.phones.remove(&enrolment.phone);
                    continue;
                }
                Err(failure @ (Failure::Refused | Failure::Unauthorized)) => {
                    if failure == Failure::Unauthorized && !lane.unauthorized {
                        lane.unauthorized = true;
                        tracing::warn!(
                            "A push service refused this computer's key; the phone must register again"
                        );
                    }
                    if failure == Failure::Refused {
                        tracing::warn!(kind = wake.kind(), "A push service refused a wake");
                    }
                    lane.pending = None;
                    lane.ready_at = Some(now + MIN_INTERVAL);
                    continue;
                }
                // Still pending, so it is kept for the next daemon.
                Err(Failure::Stopping) => continue,
                Err(Failure::Later(wait)) => wait.clamp(MIN_INTERVAL, MAX_RETRY_AFTER),
                Err(Failure::Retry) => MIN_INTERVAL
                    .saturating_mul(1 << (pending.attempts - 1).min(16))
                    .min(MAX_BACKOFF),
            };
            lane.ready_at = Some(now + wait);
            if pending.exhausted(wake, now + wait) {
                tracing::warn!(
                    kind = wake.kind(),
                    attempts = pending.attempts,
                    "Gave up waking a paired phone"
                );
                lane.pending = None;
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
    urgency: Urgency,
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
                .header("Urgency", urgency.as_str())
                .header("Topic", wake.topic())
                .header("Authorization", authorization)
                .send(&body[..])
        })
        .map_err(|_| Failure::Retry)?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    let retry_after = || {
        response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| retry_after(value, now_seconds))
    };
    Err(match status.as_u16() {
        404 | 410 => Failure::Gone,
        401 | 403 => Failure::Unauthorized,
        429 => Failure::Later(retry_after().unwrap_or(Duration::from_secs(60))),
        _ if status.is_server_error() => retry_after().map_or(Failure::Retry, Failure::Later),
        _ => Failure::Refused,
    })
}

/// How long a `Retry-After` header asks to wait: its seconds, or until its
/// date, which may be past.
fn retry_after(value: &str, now_seconds: u64) -> Option<Duration> {
    let value = value.trim();
    if let Ok(seconds) = value.parse() {
        return Some(Duration::from_secs(seconds));
    }
    let date = jiff::fmt::rfc2822::DateTimeParser::new()
        .parse_timestamp(value)
        .ok()?;
    let at = u64::try_from(date.as_second()).ok()?;
    Some(Duration::from_secs(at.saturating_sub(now_seconds)))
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
    use p256::elliptic_curve::sec1::ToSec1Point as _;
    use sha2::Sha256;

    let receiver_key = p256::PublicKey::from_sec1_bytes(receiver).ok()?;
    let sender_public = sender.public_key().to_sec1_point(false);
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
        elliptic_curve::sec1::ToSec1Point as _,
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
    let public = BASE64.encode(key.public_key().to_sec1_point(false).as_bytes());
    format!(
        "vapid t={signed}.{}, k={public}",
        BASE64.encode(signature.to_bytes())
    )
}

#[cfg(test)]
mod tests;

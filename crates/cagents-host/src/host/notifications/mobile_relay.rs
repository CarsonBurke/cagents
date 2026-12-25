//! A best-effort wake-up from committed attention. The journal stays the
//! source of truth for unread state and is never changed by relay delivery.
//! How far the alerts got is kept beside it, so that a new daemon sends the one
//! the last had yet to.

use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc as oneshot,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use cagents::path_watch::PathWatcher;
use crossbeam_channel::{Receiver, Sender, after, bounded, never, select_biased};
use notify::{EventKindMask, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use ureq::{
    Timeout,
    config::Config,
    http::Uri,
    unversioned::{
        resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver},
        transport::{DefaultConnector, NextTimeout},
    },
};
use url::{Origin, Url};

use super::journal::{Journal, Reader, lineage_changed};
use crate::{
    mobile::{
        notify::{Detail, Settings, public_address},
        pairing::AuthorizedKeys,
        push::{read_private, write_private},
    },
    model::TerminalId,
    notifications::{Event, Kind, Target, TestOutcome},
};

const POLL: Duration = Duration::from_secs(1);
const WATCH_RETRY: Duration = Duration::from_secs(60);
const COALESCE: Duration = Duration::from_secs(2);
const MIN_INTERVAL: Duration = Duration::from_secs(5);
/// How long an alert nobody has read yet is still worth sending, as after the
/// network was away. It doesn't run while the computer sleeps.
const MAX_AGE: Duration = Duration::from_secs(60 * 60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(7);
/// For the lookup and for the connection each. Both fit in [`HTTP_TIMEOUT`],
/// so a failure to connect is told from an answer that never came.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// Attempts that may have reached the relay, which would alert again at each.
const MAX_ATTEMPTS: u32 = 3;
/// The longest wait between attempts that found no relay.
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const GENERIC: &str = "An agent needs you";

type Test = oneshot::Sender<TestOutcome>;

#[derive(Clone)]
pub(in crate::host) struct Handle(Sender<Test>);

impl Handle {
    pub(in crate::host) fn test(&self) -> Result<oneshot::Receiver<TestOutcome>, &'static str> {
        let (answer, receiver) = oneshot::channel();
        self.0.try_send(answer).map_err(|error| match error {
            crossbeam_channel::TrySendError::Full(_) => {
                "A mobile notification test is already queued"
            }
            crossbeam_channel::TrySendError::Disconnected(_) => {
                "The mobile notification worker is unavailable"
            }
        })?;
        Ok(receiver)
    }
}

pub(super) struct Worker {
    handle: Handle,
    stop: Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub(super) fn start(
        settings_path: PathBuf,
        journal: PathBuf,
        keys: AuthorizedKeys,
    ) -> io::Result<Self> {
        let (tests, commands) = bounded(1);
        let (stop, stopping) = bounded(1);
        let thread = thread::Builder::new()
            .name("cagentsd-mobile-relay".into())
            .spawn(move || {
                let http = Http::new();
                run(
                    &settings_path,
                    &journal,
                    commands,
                    stopping,
                    |settings, mut alert| {
                        if alert.title.is_some()
                            && !super::preferences().is_ok_and(|policy| policy.message_previews)
                        {
                            alert.title = None;
                        }
                        publish(
                            &settings_path,
                            settings,
                            &keys,
                            alert,
                            |server, topic, alert| http.post(server, topic, alert),
                        )
                    },
                );
            })?;
        Ok(Self {
            handle: Handle(tests),
            stop,
            thread: Some(thread),
        })
    }

    pub(super) fn handle(&self) -> Handle {
        self.handle.clone()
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

fn settings_watch_root(path: &Path) -> Option<&Path> {
    path.ancestors().skip(1).find(|path| path.is_dir())
}

pub(super) fn watch_settings(
    path: &Path,
    wake: &Sender<()>,
    failed: &Arc<AtomicBool>,
) -> Option<PathWatcher> {
    // Watch the directory because saving settings replaces the file. If the
    // first configuration has not been created, watch its nearest ancestor.
    let root = settings_watch_root(path)?;
    let file = path.to_owned();
    let changed = wake.clone();
    let failed = Arc::clone(failed);
    let mut watcher = PathWatcher::new(
        move |event: notify::Result<notify::Event>| {
            if event.is_err() {
                failed.store(true, Ordering::Release);
            }
            if event.as_ref().map_or(true, |event| {
                event.need_rescan() || event.paths.iter().any(|changed| file.starts_with(changed))
            }) {
                let _ = changed.try_send(());
            }
        },
        // A permission repair makes previously unsafe settings usable. The
        // loader only reads the file, so metadata events cannot feed back.
        notify::Config::default().with_event_kinds(EventKindMask::CORE),
    )
    .ok()?;
    watcher.watch(root, RecursiveMode::NonRecursive).ok()?;
    // The parent may have appeared while we were attaching to its ancestor.
    if settings_watch_root(path) != Some(root) {
        let _ = wake.try_send(());
    }
    Some(watcher)
}

fn run(
    settings_path: &Path,
    journal_path: &Path,
    commands: Receiver<Test>,
    stopping: Receiver<()>,
    send: impl Fn(&Settings, Alert) -> Result<(), Failure>,
) {
    let mut settings = None;
    let mut journal = Reader::default();
    let mut delivery = Delivery::default();
    let covered_path = journal_path.with_file_name("phone-relay.json");
    // How far the last daemon got, until its settings are known, and what the
    // file says, as far as this one knows.
    let mut left = load_covered(&covered_path);
    let mut saved = left.clone();
    let (wake, changed) = bounded(1);
    let watch_failed = Arc::new(AtomicBool::new(false));
    let watch = || {
        (
            watch_settings(settings_path, &wake, &watch_failed),
            Instant::now() + WATCH_RETRY,
        )
    };
    let (mut watching, mut watch_retry) = watch();
    loop {
        let now = Instant::now();
        if watching.is_none() && now >= watch_retry {
            (watching, watch_retry) = watch();
        }
        let next = Settings::load(settings_path)
            .ok()
            .filter(|settings| settings.enabled);
        if next != settings {
            settings = next;
            journal = Reader::default();
            delivery.reset();
            // Only what this daemon starts with is what the last one used.
            delivery.resume = left.take();
        }
        left = None;
        if let Some(settings) = &settings {
            let polled = journal.at(journal_path).is_ok_and(|opened| {
                if opened.replaced {
                    tracing::info!(
                        lineage_changed = opened.lineage_changed,
                        "Attention journal was replaced; checking mobile relay state"
                    );
                    delivery.journal_replaced(opened.lineage_changed);
                }
                delivery
                    .poll(Instant::now, opened.journal, settings, |alert| {
                        send(settings, alert)
                    })
                    .is_ok()
            });
            if !polled {
                // A read failure cannot authorize a send. Reopen on the next
                // pass, keeping the last observed file identity so a live
                // replacement is still detected. Keep the original expiry and
                // attempt budget.
                journal.reset();
            }
        }
        // Until the first pass, the file is still what the last daemon left.
        let covered = delivery.covered();
        if delivery.resume.is_none() && covered != saved {
            save_covered(&covered_path, covered.as_ref());
            saved = covered;
        }
        // A healthy, disabled relay parks until a settings change, test, or
        // shutdown. Poll only for active attention or to recover a lost watch.
        let tick = if settings.is_some() {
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
            recv(commands) -> command => {
                let Ok(answer) = command else { return };
                let now = Instant::now();
                let outcome = match Settings::load(settings_path) {
                    Ok(settings) if settings.enabled && now >= delivery.ready_at(now, &settings.server) => {
                        let result = send(&settings, Alert {
                            message: "Mobile notifications are working",
                            title: None,
                            click: None,
                        });
                        let wait = result.as_ref().err().and_then(|failure| failure.retry);
                        delivery.throttle(&settings.server, Instant::now(), wait.unwrap_or_default());
                        match result {
                            Ok(()) => TestOutcome::Sent,
                            Err(failure) => TestOutcome::Unavailable(failure.message.into()),
                        }
                    }
                    Ok(settings) if settings.enabled => TestOutcome::Unavailable(
                        "The relay is cooling down. Try again shortly.".into(),
                    ),
                    Ok(_) => TestOutcome::Unavailable(
                        "Enable mobile notifications before sending a test".into(),
                    ),
                    Err(error) => TestOutcome::Unavailable(error.into()),
                };
                let _ = answer.send(outcome);
            }
            recv(tick) -> _ => {}
        }
    }
}

/// How far the last daemon's alerts got, and which journal lineage those
/// ordinals belonged to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Covered {
    through: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lineage: Option<String>,
}

/// The notices the last daemon's alerts covered. `None` where it sent none, or
/// where that can't be read, which leaves all there are as covered.
fn load_covered(path: &Path) -> Option<Covered> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Stored {
        /// Format written before journal lineage was recorded.
        Ordinal(i64),
        Record(Covered),
    }

    let read = read_private(path).and_then(|bytes| {
        bytes
            .map(|bytes| {
                serde_json::from_slice::<Stored>(&bytes).map(|stored| match stored {
                    Stored::Ordinal(through) => Covered {
                        through,
                        lineage: None,
                    },
                    Stored::Record(covered) => covered,
                })
            })
            .transpose()
            .map_err(io::Error::from)
    });
    read.unwrap_or_else(|error| {
        tracing::warn!(%error, "Could not read how far mobile alerts got");
        None
    })
}

fn save_covered(path: &Path, covered: Option<&Covered>) {
    let saved = match covered {
        Some(covered) => serde_json::to_vec(covered)
            .map_err(io::Error::from)
            .and_then(|bytes| write_private(path, &bytes)),
        None => match fs::remove_file(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            removed => removed,
        },
    };
    if let Err(error) = saved {
        tracing::warn!(%error, "Could not save how far mobile alerts got");
    }
}

#[derive(Default)]
struct Delivery {
    /// Notices already covered, including the startup and opt-in backlog.
    through: Option<i64>,
    /// The journal lineage `through` and `batch` ordinals belong to.
    lineage: Option<String>,
    /// Those the last daemon covered, until the first pass takes it. What came
    /// after and is still news is alerted for.
    resume: Option<Covered>,
    /// Whether the journal file was replaced since the previous pass.
    journal_replaced: bool,
    /// Whether the reader observed a lineage change since the previous pass.
    lineage_reset: bool,
    batch: Option<Batch>,
    minimum_until: Option<Instant>,
    relay_until: HashMap<Origin, Instant>,
}

/// What the relay reads of the attention journal.
trait Attention {
    fn lineage(&mut self) -> rusqlite::Result<Option<String>>;
    fn latest_ordinal(&mut self) -> rusqlite::Result<i64>;
    fn sequence_watermark(&mut self) -> rusqlite::Result<i64>;
    fn old_through(&mut self, after: i64) -> rusqlite::Result<i64>;
    fn unread_events_since(&mut self, after: i64, through: i64) -> rusqlite::Result<Vec<String>>;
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

    fn old_through(&mut self, after: i64) -> rusqlite::Result<i64> {
        Journal::old_through(self, after)
    }

    fn unread_events_since(&mut self, after: i64, through: i64) -> rusqlite::Result<Vec<String>> {
        Journal::unread_events_since(self, after, through)
    }
}

#[derive(Clone, Copy)]
struct Batch {
    through: i64,
    due: Instant,
    expires: Instant,
    attempts: u32,
    /// Attempts in a row that never reached the relay.
    unreached: u32,
}

impl Delivery {
    fn reset(&mut self) {
        self.through = None;
        self.lineage = None;
        self.resume = None;
        self.journal_replaced = false;
        self.lineage_reset = false;
        self.batch = None;
    }

    fn journal_replaced(&mut self, lineage_changed: bool) {
        self.journal_replaced = true;
        self.lineage_reset |= lineage_changed;
    }

    fn covered(&self) -> Option<Covered> {
        Some(Covered {
            through: self.through?,
            lineage: self.lineage.clone(),
        })
    }

    fn ready_at(&self, now: Instant, server: &Url) -> Instant {
        self.minimum_until
            .into_iter()
            .chain(self.relay_until.get(&server.origin()).copied())
            .fold(now, Instant::max)
    }

    fn throttle(&mut self, server: &Url, completed: Instant, wait: Duration) {
        let minimum = completed + MIN_INTERVAL;
        self.minimum_until = Some(minimum);
        // Only keep deadlines extending the global interval. The minimum
        // interval and bounded retry delay also bound the number of origins.
        self.relay_until.retain(|_, until| *until > minimum);
        let until = completed + wait;
        if until > minimum {
            self.relay_until.insert(server.origin(), until);
        }
    }

    fn poll(
        &mut self,
        clock: impl Fn() -> Instant,
        journal: &mut impl Attention,
        settings: &Settings,
        send: impl FnOnce(Alert) -> Result<(), Failure>,
    ) -> rusqlite::Result<()> {
        let now = clock();
        let current_lineage = journal.lineage()?;
        let latest = journal.latest_ordinal()?;
        let watermark = journal.sequence_watermark()?;
        let Some(through) = self.through else {
            let replaced_lineage = self.lineage_reset
                || self.resume.as_ref().is_some_and(|covered| {
                    lineage_changed(covered.lineage.as_deref(), current_lineage.as_deref())
                        || (covered.lineage.is_none() && watermark < covered.through)
                });
            let initial = if replaced_lineage {
                journal.old_through(0)?
            } else {
                match &self.resume {
                    Some(covered) => {
                        journal.old_through(covered.through.min(watermark).min(latest))?
                    }
                    None => latest,
                }
            };
            if replaced_lineage {
                tracing::info!(
                    "Attention journal lineage changed on startup; resetting mobile relay state"
                );
            }
            self.journal_replaced = false;
            self.lineage_reset = false;
            self.lineage = current_lineage;
            self.through = Some(initial);
            self.resume = None;
            return Ok(());
        };
        let reset = self.lineage_reset
            || lineage_changed(self.lineage.as_deref(), current_lineage.as_deref())
            || (self.journal_replaced && self.lineage.is_none() && watermark < through);
        let clamped_through = if reset { 0 } else { through.min(watermark) };
        let clamped = !reset && clamped_through < through;
        let mut effective_through = clamped_through;
        let mut active_batch = if reset { None } else { self.batch };
        if (clamped || self.journal_replaced)
            && let Some(batch) = &mut active_batch
            && batch.through > watermark
        {
            batch.through = watermark;
        }
        let mut expired = false;
        if let Some(batch) = active_batch
            && now >= batch.expires
        {
            effective_through = batch.through;
            active_batch = None;
            expired = true;
        }
        if latest <= effective_through {
            self.journal_replaced = false;
            self.lineage_reset = false;
            self.lineage = current_lineage;
            if reset {
                tracing::info!("Attention journal lineage changed; resetting mobile relay state");
                self.through = Some(0);
            } else if expired {
                self.through = Some(effective_through);
            } else if clamped {
                tracing::info!(
                    from = through,
                    to = clamped_through,
                    "Attention journal sequence dropped after salvage; clamping mobile relay state"
                );
                self.through = Some(clamped_through);
            }
            self.batch = None;
            return Ok(());
        }
        let mut batch = active_batch.unwrap_or(Batch {
            through: latest,
            due: now + COALESCE,
            expires: now + MAX_AGE,
            attempts: 0,
            unreached: 0,
        });
        // One alert speaks for everything unread. What arrives while it is
        // tried again renews its window and retry budget.
        if latest > batch.through {
            batch.through = latest;
            batch.expires = now + MAX_AGE;
            batch.attempts = 0;
        }
        let alert = journal
            .unread_events_since(effective_through, batch.through)?
            .into_iter()
            .filter_map(|serialized| Event::from_journal(&serialized).ok())
            .find_map(|event| Alert::from_event(event, settings));
        // All journal reads succeeded; commit any replacement, clamp, or expiry now.
        self.journal_replaced = false;
        self.lineage_reset = false;
        self.lineage = current_lineage;
        if reset {
            tracing::info!("Attention journal lineage changed; resetting mobile relay state");
            self.through = Some(0);
            self.batch = None;
        } else if expired {
            self.through = Some(effective_through);
            self.batch = None;
        } else if clamped {
            tracing::info!(
                from = through,
                to = clamped_through,
                "Attention journal sequence dropped after salvage; clamping mobile relay state"
            );
            self.through = Some(clamped_through);
            self.batch = None;
        }
        let Some(alert) = alert else {
            self.through = Some(batch.through);
            self.batch = None;
            return Ok(());
        };
        if now < batch.due || now < self.ready_at(now, &settings.server) {
            self.batch = Some(batch);
            return Ok(());
        }
        let result = send(alert);
        if result.as_ref().is_err_and(|failure| failure.unreached) {
            // As while there is no network. Nothing was sent, so trying until
            // it is back alerts once.
            let wait = Duration::from_secs(1 << batch.unreached.min(6)).min(MAX_BACKOFF);
            batch.unreached += 1;
            batch.due = clock() + wait;
            self.batch = Some(batch);
            self.throttle(&settings.server, clock(), Duration::ZERO);
            return Ok(());
        }
        batch.attempts += 1;
        batch.unreached = 0;
        let retry_after = result.err().and_then(|failure| failure.retry);
        let mut wait = retry_after.unwrap_or_default();
        if retry_after.is_some() && batch.attempts < MAX_ATTEMPTS {
            self.batch = Some(batch);
            wait = wait.max(Duration::from_secs(1 << batch.attempts));
        } else {
            self.through = Some(batch.through);
            self.batch = None;
        }
        self.throttle(&settings.server, clock(), wait);
        Ok(())
    }
}

struct Alert {
    message: &'static str,
    title: Option<String>,
    click: Option<String>,
}

impl Alert {
    fn from_event(event: Event, settings: &Settings) -> Option<Self> {
        if !matches!(event.target, Target::Session(_) | Target::AgentRun(_)) {
            return None;
        }
        match event.evidence.kind {
            Kind::Waiting | Kind::Failed => {}
            Kind::Succeeded if settings.finished => {}
            _ => return None,
        }
        let session = match event.target {
            Target::Session(session) => Some(session),
            _ => event.source_session,
        };
        let title = (settings.detail == Detail::Titles)
            .then_some(event.content)
            .flatten()
            .map(|content| content.conversation)
            .filter(|title| !title.is_empty());
        Some(Self {
            message: GENERIC,
            title,
            click: session.map(|session: TerminalId| format!("cagents://conversation/{session}")),
        })
    }
}

#[derive(Debug)]
struct Failure {
    message: &'static str,
    retry: Option<Duration>,
    /// Nothing was sent, as no connection was made.
    unreached: bool,
}

/// Whether `error` came before the request was sent.
fn before_sending(error: &ureq::Error) -> bool {
    match error {
        ureq::Error::HostNotFound
        | ureq::Error::ConnectionFailed
        | ureq::Error::Timeout(Timeout::Resolve | Timeout::Connect) => true,
        ureq::Error::Io(error) => matches!(
            error.kind(),
            io::ErrorKind::AddrNotAvailable
                | io::ErrorKind::ConnectionRefused
                | io::ErrorKind::HostUnreachable
                | io::ErrorKind::NetworkUnreachable
                | io::ErrorKind::NetworkDown
        ),
        _ => false,
    }
}

fn publish(
    settings_path: &Path,
    settings: &Settings,
    keys: &AuthorizedKeys,
    alert: Alert,
    post: impl FnOnce(&Url, &str, Alert) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let topic = settings
        .selected_phone()
        .and_then(|(phone, generation)| {
            keys.notification_topic(phone, generation, &settings.server)
        })
        .map_err(|message| Failure {
            message,
            retry: None,
            unreached: false,
        })?;
    // A journal decision or test command may have selected the destination
    // before an opt-out or a new relay selection was saved.
    if !Settings::load(settings_path).is_ok_and(|current| current.enabled && &current == settings) {
        return Err(Failure {
            message: "Mobile notification settings changed",
            retry: None,
            unreached: false,
        });
    }
    post(&settings.server, &topic, alert)
}

/// Validate the exact addresses ureq hands to its connector. No separate
/// DNS preflight can be bypassed by a second resolution.
#[derive(Debug)]
struct PublicResolver;

impl Resolver for PublicResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let mut addresses = self.empty();
        // Whatever a lookup fails with, no address was found.
        let found = DefaultResolver::default()
            .resolve(uri, config, timeout)
            .map_err(|_| ureq::Error::HostNotFound)?;
        for &address in &found {
            if public_address(address.ip()) {
                addresses.push(address);
            }
        }
        if addresses.is_empty() {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(addresses)
    }
}

pub(super) struct Http(ureq::Agent);

impl Http {
    pub(super) fn configuration() -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
        ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(HTTP_TIMEOUT))
            .timeout_resolve(Some(CONNECT_TIMEOUT))
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .max_idle_connections(0)
    }

    pub(super) fn new() -> Self {
        Self(ureq::Agent::with_parts(
            Self::configuration().https_only(true).build(),
            DefaultConnector::default(),
            PublicResolver,
        ))
    }

    pub(super) fn agent(&self) -> &ureq::Agent {
        &self.0
    }

    fn post(&self, server: &Url, topic: &str, alert: Alert) -> Result<(), Failure> {
        #[derive(Serialize)]
        struct Payload<'a> {
            topic: &'a str,
            title: &'a str,
            message: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            click: Option<String>,
        }
        // ntfy accepts JSON at its origin. Keeping the topic in the body keeps
        // it out of request URLs and ordinary request/access logs.
        let json = serde_json::to_vec(&Payload {
            topic,
            // ntfy otherwise uses a title containing the subscription URL.
            title: alert.title.as_deref().unwrap_or("Cagents"),
            message: alert.message,
            click: alert.click,
        })
        .expect("the relay payload is serializable");
        // A relay can echo the secret in its response headers. Even library
        // debug diagnostics on this thread must omit request and response data.
        let response =
            tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::default(), || {
                self.0
                    .post(server.as_str())
                    .header("Content-Type", "application/json")
                    .send(&json)
            })
            .map_err(|error| Failure {
                message: "Could not reach the mobile notification relay",
                retry: Some(Duration::ZERO),
                unreached: before_sending(&error),
            })?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let retry = if status.as_u16() == 429 {
            let seconds = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(30);
            Some(Duration::from_secs(seconds.min(900)))
        } else {
            status.is_server_error().then_some(Duration::ZERO)
        };
        Err(Failure {
            message: "The mobile notification relay refused the request",
            retry,
            unreached: false,
        })
    }
}

#[cfg(test)]
mod tests;

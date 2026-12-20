//! Record the current confirmed turn and its unknown outcome, if any.
//! An outcome can restore only against the exchange it originally ended.
use crate::chat::{Launch, UnknownTurnOutcome};
use crate::digest_writer::DigestWriter;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

const RETENTION: Duration = Duration::from_secs(90 * 24 * 60 * 60);
const RETRY_INTERVAL: Duration = Duration::from_secs(30);
const RECORD_LIMIT: u64 = 1024;
const TEMPORARY_PREFIX: &str = ".omp-outcome-";

fn root() -> Option<PathBuf> {
    Some(
        crate::instance::project_dirs()?
            .data_dir()
            .join("omp-turn-outcomes"),
    )
}

fn expired(metadata: &fs::Metadata, now: SystemTime) -> bool {
    metadata.modified().is_ok_and(|modified| {
        now.duration_since(modified)
            .is_ok_and(|age| age >= RETENTION)
    })
}

pub(in crate::chat::protocol) fn prune() -> io::Result<()> {
    if let Some(root) = root() {
        prune_at(&root, SystemTime::now())?;
    }
    Ok(())
}

fn prune_at(root: &Path, now: SystemTime) -> io::Result<()> {
    crate::secure_file::reject_symlink_components(root)?;
    match crate::secure_file::validate_owned_directory(root) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    for directory in fs::read_dir(root)? {
        let directory = directory?;
        if !directory.file_type()?.is_dir()
            || !directory.file_name().to_str().is_some_and(|name| {
                name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        {
            continue;
        }
        let directory = directory.path();
        let files = match fs::read_dir(&directory) {
            Ok(files) => files,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for file in files {
            let file = file?;
            let path = file.path();
            let name = file.file_name();
            if name.to_str().is_some_and(|name| {
                name.starts_with(TEMPORARY_PREFIX)
                    || (name
                        .strip_prefix(".tmp")
                        .is_some_and(|suffix| suffix.len() == 6))
                    || name
                        .strip_suffix(".json")
                        .is_some_and(|id| uuid::Uuid::try_parse(id).is_ok())
            }) && file.file_type()?.is_file()
            {
                let metadata = match file.metadata() {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    result => result?,
                };
                if expired(&metadata, now) {
                    match lock_current(&path, libc::LOCK_EX) {
                        Ok(Some(file)) if expired(&file.metadata()?, now) => {
                            fs::remove_file(&path)?
                        }
                        Err(error) if error.kind() != io::ErrorKind::WouldBlock => {
                            return Err(error);
                        }
                        _ => {}
                    }
                }
            }
        }
        // A renamed receipt or a staged write keeps this directory nonempty.
        if let Err(error) = fs::remove_dir(&directory)
            && !matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
            )
        {
            return Err(error);
        }
    }
    Ok(())
}

// Lock the receipt inode, never a namespace-wide lock. A rename retires the
// locked inode. Waiters must recheck the name after taking their lock.
fn lock_current(
    path: &Path,
    operation: libc::c_int,
) -> io::Result<Option<crate::instance::OwnedLock>> {
    loop {
        let file = match crate::secure_file::open_existing_private_file_readonly(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let file = match crate::instance::owned_file_lock(file, operation | libc::LOCK_NB) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let locked = file.metadata()?;
        match fs::symlink_metadata(path) {
            Ok(named) if (named.dev(), named.ino()) == (locked.dev(), locked.ino()) => {
                return Ok(Some(file));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
    }
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Exchange {
    prompt: Option<[u8; 32]>,
    reply: Option<[u8; 32]>,
}

impl Exchange {
    fn observe(&mut self, message: &serde_json::Value, key: &str) {
        let role = super::text(message, "role");
        if !matches!(role, "user" | "assistant") {
            return;
        }
        let fingerprint = message["timestamp"].as_u64().and_then(|_| {
            let mut digest = DigestWriter(Sha256::new());
            serde_json::to_writer(
                &mut digest,
                &(
                    key,
                    &message["content"],
                    &message["stopReason"],
                    &message["errorMessage"],
                ),
            )
            .ok()?;
            Some(digest.0.finalize().into())
        });
        match (role, fingerprint) {
            ("user", prompt) => {
                *self = Self {
                    prompt,
                    reply: None,
                }
            }
            ("assistant", Some(reply)) => self.reply = Some(reply),
            _ => *self = Self::default(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Receipt {
    exchange: Exchange,
    #[serde(flatten)]
    outcome: UnknownTurnOutcome,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum SessionTurn {
    Superseded,
    Started { turn: uuid::Uuid },
    Unknown { turn: uuid::Uuid, receipt: Receipt },
}

impl SessionTurn {
    fn id(&self) -> Option<uuid::Uuid> {
        match self {
            Self::Superseded => None,
            Self::Started { turn } | Self::Unknown { turn, .. } => Some(*turn),
        }
    }

    fn read(file: &fs::File) -> io::Result<Self> {
        let mut bytes = Vec::new();
        file.take(RECORD_LIMIT + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > RECORD_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Oh My Pi turn receipt exceeds its size limit",
            ));
        }
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn read_supported(file: &fs::File) -> io::Result<Option<Self>> {
        match Self::read(file) {
            Ok(turn) => Ok(Some(turn)),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}

fn sync_publication(directory: &Path) -> io::Result<()> {
    fs::File::open(directory)?.sync_all()?;
    fs::File::open(directory.parent().expect("turn directory has a parent"))?.sync_all()
}

/// Replace the current turn atomically. The new record itself must remain
/// locked until publication so collection cannot race the rename.
fn publish(path: &Path, record: &SessionTurn) -> io::Result<()> {
    let directory = path.parent().expect("turn record has a directory");
    let stage = || {
        crate::secure_file::prepare_private_directory(directory)?;
        tempfile::Builder::new()
            .prefix(TEMPORARY_PREFIX)
            .tempfile_in(directory)
    };
    let mut temporary = match stage() {
        // Collection can remove an empty namespace between prepare and create.
        Err(error) if error.kind() == io::ErrorKind::NotFound => stage()?,
        result => result?,
    };
    let _staging =
        crate::instance::owned_file_lock(temporary.as_file().try_clone()?, libc::LOCK_EX)?;
    serde_json::to_writer(&mut temporary, record)?;
    temporary.as_file().sync_all()?;

    loop {
        let current = lock_current(path, libc::LOCK_EX)?;
        if let SessionTurn::Unknown { turn, .. } = record {
            let current_turn = match &current {
                Some(file) => SessionTurn::read_supported(file)?.and_then(|record| record.id()),
                None => None,
            };
            if current_turn != Some(*turn) {
                // A save retry cannot replace another turn or create an
                // outcome after retention removed the record of its own start.
                return Ok(());
            }
        }
        if let Some(_current) = current {
            temporary.persist(path)?;
            break;
        }
        match temporary.persist_noclobber(path) {
            Ok(_) => break,
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                temporary = error.file;
            }
            Err(error) => return Err(error.error),
        }
    }
    sync_publication(directory)
}

struct SaveRetry {
    receipt: Receipt,
    at: Instant,
}

pub(super) struct SavedOutcome {
    directory: PathBuf,
    restore: bool,
    history: Option<Exchange>,
    live: Exchange,
    settled: Option<Exchange>,
    saved_at: Option<u64>,
    unknown: Option<UnknownTurnOutcome>,
    save_retry: Option<SaveRetry>,
    turn: Option<uuid::Uuid>,
    /// This turn's Started record has yet to be published. Until it is, a
    /// receipt from the preceding turn can remain restorable, and this
    /// turn's own outcome has no record to replace.
    start_on_identity: bool,
    start_retry_at: Option<Instant>,
}

impl SavedOutcome {
    pub(super) fn for_launch(launch: &Launch) -> Option<Self> {
        let namespace = crate::agent::omp_prompt_namespace(&launch.recipe)?;
        let location = serde_json::to_vec(&(namespace, &launch.recipe.working_directory)).ok()?;
        let directory = root()?.join(base16ct::lower::encode_string(&Sha256::digest(location)));
        Some(Self::new(directory, launch.session_id.is_some()))
    }

    pub(super) fn new(directory: PathBuf, restore: bool) -> Self {
        Self {
            directory,
            restore,
            history: None,
            live: Exchange::default(),
            settled: None,
            saved_at: None,
            unknown: None,
            save_retry: None,
            turn: None,
            start_on_identity: false,
            start_retry_at: None,
        }
    }

    fn path(&self, session: &str) -> Option<PathBuf> {
        let id = session.parse::<uuid::Uuid>().ok()?;
        Some(self.directory.join(format!("{id}.json")))
    }

    pub(super) fn begin_history(&mut self) {
        self.history = Some(Exchange::default());
    }

    pub(super) fn history_item(&mut self, message: &serde_json::Value, key: &str) {
        if let Some(history) = &mut self.history {
            history.observe(message, key);
        }
    }

    pub(super) fn finish_history(
        &mut self,
        session: &str,
        idle: bool,
    ) -> Option<UnknownTurnOutcome> {
        let restore = std::mem::take(&mut self.restore);
        self.live = self.history.take()?;
        self.settled = Some(self.live.clone());
        if !restore || !idle || self.live.prompt.is_none() {
            return None;
        }
        let path = self.path(session)?;
        crate::secure_file::reject_symlink_components(&self.directory).ok()?;
        // Publication is atomic, so an unlocked read can use the snapshot at
        // open without waiting for an independent writer.
        let file = crate::secure_file::open_existing_private_file_readonly(&path).ok()?;
        if expired(&file.metadata().ok()?, SystemTime::now()) {
            return None;
        }
        let SessionTurn::Unknown { receipt, .. } = SessionTurn::read(&file).ok()? else {
            return None;
        };
        if receipt.exchange != self.live {
            return None;
        }
        self.saved_at = Some(receipt.outcome.finished_at);
        Some(receipt.outcome)
    }

    pub(super) fn live_item(&mut self, message: &serde_json::Value, key: &str) {
        if super::is_exchange_message(message) {
            self.history = None;
            self.live.observe(message, key);
        }
    }

    pub(super) fn clear_history(&mut self) {
        self.history = None;
    }

    pub(super) fn switch_session(&mut self) {
        self.restore = false;
        self.saved_at = None;
        self.unknown = None;
        self.save_retry = None;
        self.turn = None;
        self.start_on_identity = false;
        self.start_retry_at = None;
        self.live = Exchange::default();
        self.history = None;
        self.settled = None;
    }

    pub(super) fn settle(&mut self) {
        // The next prompt can echo before its start. It cannot supply the
        // missing evidence for the preceding turn's outcome.
        self.settled = Some(self.live.clone());
    }

    /// A user request that could invoke the model must not leave restorable
    /// evidence for the preceding turn if this actor dies after dispatch.
    /// Opening an ordinary conversation with no unknown receipt adds no write.
    pub(super) fn prepare_prompt(&mut self, session: Option<&str>) -> io::Result<()> {
        self.supersede_receipt(session)?;
        if self.unknown.is_some() {
            // An unsaved outcome from the preceding turn cannot publish
            // after a new request is admitted, even before its start arrives.
            self.turn = None;
            self.start_on_identity = false;
            self.start_retry_at = None;
            self.save_retry = None;
        }
        Ok(())
    }

    fn supersede_receipt(&self, session: Option<&str>) -> io::Result<()> {
        let Some(path) = session.and_then(|session| self.path(session)) else {
            return Ok(());
        };
        crate::secure_file::reject_symlink_components(&self.directory)?;
        let file = match crate::secure_file::open_existing_private_file_readonly(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        match SessionTurn::read_supported(&file)? {
            Some(SessionTurn::Unknown { .. }) => publish(&path, &SessionTurn::Superseded),
            // A prior actor can still have a save in flight for a Started
            // record. Displace its generation before sending from this one.
            Some(SessionTurn::Started { turn }) if self.turn != Some(turn) => {
                publish(&path, &SessionTurn::Superseded)
            }

            // Retry the directory sync if a previous dispatch reached rename
            // without making the replacement durable.
            Some(SessionTurn::Superseded) => sync_publication(&self.directory),
            Some(SessionTurn::Started { .. }) | None => Ok(()),
        }
    }

    pub(super) fn start(&mut self, session: Option<&str>) {
        self.history = None;
        if self.live.prompt == self.settled.take().and_then(|exchange| exchange.prompt) {
            self.live = Exchange::default();
        }
        self.saved_at = None;
        self.unknown = None;
        self.save_retry = None;
        self.restore = false;
        self.turn = Some(uuid::Uuid::new_v4());
        self.start_on_identity = true;
        self.start_retry_at = None;
        self.publish_start(session, Instant::now());
    }

    /// Publishes this turn's Started record, retrying a failed write on its
    /// deadline: an autonomous start has no prompt that superseded the
    /// preceding receipt, so this record is what withdraws it.
    fn publish_start(&mut self, session: Option<&str>, now: Instant) {
        if !self.start_on_identity || self.start_retry_at.is_some_and(|at| now < at) {
            return;
        }
        let (Some(path), Some(turn)) = (session.and_then(|session| self.path(session)), self.turn)
        else {
            return;
        };
        match publish(&path, &SessionTurn::Started { turn }) {
            Ok(()) => {
                self.start_on_identity = false;
                self.start_retry_at = None;
            }
            Err(error) => {
                if self.start_retry_at.is_none() {
                    tracing::warn!(%error, "Cannot record Oh My Pi's new turn");
                }
                self.start_retry_at = Some(now + RETRY_INTERVAL);
            }
        }
    }

    pub(super) fn maintain(
        &mut self,
        session: Option<&str>,
        outcome: Option<UnknownTurnOutcome>,
        now: Instant,
    ) {
        self.unknown = outcome;
        self.retry(session, now);
    }

    pub(super) fn retry_at(&self) -> Option<Instant> {
        let save = self
            .save_retry
            .as_ref()
            .filter(|retry| self.unknown == Some(retry.receipt.outcome))
            .map(|retry| retry.at);
        let start = self.start_retry_at.filter(|_| self.start_on_identity);
        save.into_iter().chain(start).min()
    }

    pub(super) fn retry(&mut self, session: Option<&str>, now: Instant) {
        self.publish_start(session, now);
        if self.start_on_identity {
            // Until this turn's record exists, its outcome would find the
            // preceding turn's record and be dropped as displaced.
            return;
        }
        if let (Some(session), Some(outcome)) = (session, self.unknown) {
            self.save(session, outcome, now);
        }
    }

    fn save(&mut self, session: &str, outcome: UnknownTurnOutcome, now: Instant) {
        if self.saved_at == Some(outcome.finished_at) {
            return;
        }
        let retry = self
            .save_retry
            .as_ref()
            .filter(|retry| retry.receipt.outcome == outcome);
        if retry.is_some_and(|retry| now < retry.at) {
            return;
        }
        let (Some(path), Some(turn)) = (self.path(session), self.turn) else {
            self.save_retry = None;
            return;
        };
        let receipt = match retry {
            // A history refresh can replace the tail while this write is
            // pending. Keep the exchange that actually closed the turn.
            Some(retry) => retry.receipt.clone(),
            None => {
                let Some(exchange) = self
                    .settled
                    .as_ref()
                    .filter(|exchange| exchange.prompt.is_some())
                else {
                    return;
                };
                Receipt {
                    exchange: exchange.clone(),
                    outcome,
                }
            }
        };
        let first_failure = retry.is_none();
        let result = publish(
            &path,
            &SessionTurn::Unknown {
                turn,
                receipt: receipt.clone(),
            },
        );
        match result {
            Ok(()) => {
                self.saved_at = Some(outcome.finished_at);
                self.save_retry = None;
            }
            Err(error) => {
                self.save_retry = Some(SaveRetry {
                    receipt,
                    at: now + RETRY_INTERVAL,
                });
                if first_failure {
                    tracing::warn!(%error, "Cannot save Oh My Pi's unknown turn outcome");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unknown(finished_at: u64) -> UnknownTurnOutcome {
        UnknownTurnOutcome {
            finished_at,
            stopped_by_reader: false,
        }
    }

    const SESSION: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";

    #[test]
    fn an_older_receipt_restores_without_reader_attribution() {
        let receipt: Receipt = serde_json::from_value(serde_json::json!({
            "exchange": { "prompt": vec![1u8; 32], "reply": null },
            "finished_at": 42,
        }))
        .unwrap();
        assert_eq!(receipt.outcome, unknown(42));
    }

    #[test]
    fn an_old_outcome_cannot_replace_a_newer_turn() {
        let root = tempfile::tempdir().unwrap();
        let saved = SavedOutcome::new(root.path().join("outcomes"), true);
        let path = saved.path(SESSION).unwrap();
        let old = uuid::Uuid::new_v4();
        let new = uuid::Uuid::new_v4();
        publish(&path, &SessionTurn::Started { turn: old }).unwrap();
        publish(&path, &SessionTurn::Started { turn: new }).unwrap();
        publish(
            &path,
            &SessionTurn::Unknown {
                turn: old,
                receipt: Receipt {
                    exchange: Exchange {
                        prompt: Some([1; 32]),
                        reply: None,
                    },
                    outcome: unknown(42),
                },
            },
        )
        .unwrap();
        assert!(matches!(
            SessionTurn::read(&fs::File::open(&path).unwrap()).unwrap(),
            SessionTurn::Started { turn } if turn == new
        ));
        fs::remove_file(&path).unwrap();
        publish(
            &path,
            &SessionTurn::Unknown {
                turn: old,
                receipt: Receipt {
                    exchange: Exchange {
                        prompt: Some([1; 32]),
                        reply: None,
                    },
                    outcome: unknown(42),
                },
            },
        )
        .unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn storage_for_a_different_session_does_not_wait_on_a_held_receipt() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("outcomes");
        let mut saved = SavedOutcome::new(directory.clone(), false);
        saved.start(Some(SESSION));
        let _active = lock_current(&saved.path(SESSION).unwrap(), libc::LOCK_EX)
            .unwrap()
            .unwrap();

        const OTHER: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
        let prompt = serde_json::json!({"role":"user","timestamp":1,"content":"Check"});
        let mut saved = SavedOutcome::new(directory.clone(), false);
        saved.start(Some(OTHER));
        saved.live_item(&prompt, "user:1");
        saved.settle();
        saved.maintain(Some(OTHER), Some(unknown(42)), Instant::now());
        assert_eq!(saved.retry_at(), None);
        drop(saved);

        let mut reopened = SavedOutcome::new(directory, true);
        reopened.begin_history();
        reopened.history_item(&prompt, "user:1");
        assert_eq!(reopened.finish_history(OTHER, true), Some(unknown(42)));
    }

    #[test]
    fn a_fenced_prompt_cannot_leave_the_previous_outcome_when_the_actor_exits() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("outcomes");
        let mut saved = SavedOutcome::new(directory.clone(), false);
        let prompt = serde_json::json!({"role":"user","timestamp":1,"content":"Check"});
        let now = Instant::now();
        saved.start(Some(SESSION));
        saved.live_item(&prompt, "user:1");
        saved.settle();
        saved.maintain(Some(SESSION), Some(unknown(42)), now);
        let path = saved.path(SESSION).unwrap();
        let active = lock_current(&path, libc::LOCK_EX).unwrap().unwrap();
        assert_eq!(
            saved.prepare_prompt(Some(SESSION)).unwrap_err().kind(),
            io::ErrorKind::WouldBlock,
        );
        drop(active);
        saved.prepare_prompt(Some(SESSION)).unwrap();
        drop(saved);

        let mut reopened = SavedOutcome::new(directory, true);
        reopened.begin_history();
        reopened.history_item(&prompt, "user:1");
        assert_eq!(reopened.finish_history(SESSION, true), None);
    }

    #[test]
    fn a_newly_admitted_prompt_withdraws_an_older_outcome_save_retry() {
        let root = tempfile::tempdir().unwrap();
        let mut saved = SavedOutcome::new(root.path().join("outcomes"), false);
        let now = Instant::now();
        saved.start(Some(SESSION));
        saved.settled = Some(Exchange {
            prompt: Some([1; 32]),
            reply: None,
        });
        let path = saved.path(SESSION).unwrap();
        let active = lock_current(&path, libc::LOCK_EX).unwrap().unwrap();
        saved.maintain(Some(SESSION), Some(unknown(42)), now);
        assert_eq!(saved.retry_at(), Some(now + RETRY_INTERVAL));

        saved.prepare_prompt(Some(SESSION)).unwrap();
        drop(active);
        saved.retry(Some(SESSION), now + RETRY_INTERVAL);
        assert!(matches!(
            SessionTurn::read(&fs::File::open(path).unwrap()).unwrap(),
            SessionTurn::Started { .. }
        ));
    }

    #[test]
    fn a_reopened_actor_fences_another_actors_pending_save_before_sending() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("outcomes");
        let mut old = SavedOutcome::new(directory.clone(), false);
        let now = Instant::now();
        old.start(Some(SESSION));
        old.settled = Some(Exchange {
            prompt: Some([1; 32]),
            reply: None,
        });
        let path = old.path(SESSION).unwrap();
        let held = lock_current(&path, libc::LOCK_EX).unwrap().unwrap();
        old.maintain(Some(SESSION), Some(unknown(42)), now);
        assert_eq!(old.retry_at(), Some(now + RETRY_INTERVAL));
        drop(held);

        let mut successor = SavedOutcome::new(directory, true);
        successor.prepare_prompt(Some(SESSION)).unwrap();
        drop(successor);
        old.retry(Some(SESSION), now + RETRY_INTERVAL);
        assert!(matches!(
            SessionTurn::read(&fs::File::open(path).unwrap()).unwrap(),
            SessionTurn::Superseded
        ));
    }

    #[test]
    fn a_failed_save_retries_on_its_deadline_without_another_publish() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("outcomes");
        let mut saved = SavedOutcome::new(directory.clone(), false);
        saved.start(Some(SESSION));
        let moved = root.path().join("moved");
        fs::rename(&directory, &moved).unwrap();
        fs::write(&directory, "namespace unavailable").unwrap();
        saved.settled = Some(Exchange {
            prompt: Some([1; 32]),
            reply: None,
        });
        let now = Instant::now();
        saved.maintain(Some(SESSION), Some(unknown(42)), now);
        assert_eq!(saved.retry_at(), Some(now + RETRY_INTERVAL));

        fs::remove_file(&directory).unwrap();
        fs::rename(moved, directory).unwrap();
        saved.maintain(Some(SESSION), Some(unknown(42)), now);
        let path = saved.path(SESSION).unwrap();
        assert!(matches!(
            SessionTurn::read(&fs::File::open(&path).unwrap()).unwrap(),
            SessionTurn::Started { .. }
        ));

        saved.settled = Some(Exchange::default());
        saved.retry(Some(SESSION), now + RETRY_INTERVAL);
        let SessionTurn::Unknown { receipt, .. } =
            SessionTurn::read(&fs::File::open(path).unwrap()).unwrap()
        else {
            panic!("expected the saved unknown outcome");
        };
        assert_eq!(receipt.exchange.prompt, Some([1; 32]));
        assert_eq!(saved.retry_at(), None);
    }

    #[test]
    fn a_failed_start_write_retries_before_its_outcome_can_save() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("outcomes");
        let path = directory.join(format!("{SESSION}.json"));
        let previous = Receipt {
            exchange: Exchange {
                prompt: Some([2; 32]),
                reply: None,
            },
            outcome: unknown(7),
        };
        let old = uuid::Uuid::new_v4();
        publish(&path, &SessionTurn::Started { turn: old }).unwrap();
        publish(
            &path,
            &SessionTurn::Unknown {
                turn: old,
                receipt: previous,
            },
        )
        .unwrap();
        let moved = root.path().join("moved");
        fs::rename(&directory, &moved).unwrap();
        fs::write(&directory, "namespace unavailable").unwrap();

        // An autonomous start: no prompt superseded the preceding receipt.
        let mut saved = SavedOutcome::new(directory.clone(), false);
        let now = Instant::now();
        saved.start(Some(SESSION));
        saved.settled = Some(Exchange {
            prompt: Some([1; 32]),
            reply: None,
        });
        saved.maintain(Some(SESSION), Some(unknown(42)), now);
        let retry = saved.retry_at().expect("the start write retries");

        fs::remove_file(&directory).unwrap();
        fs::rename(moved, &directory).unwrap();
        // Before the deadline, neither record is written.
        saved.retry(Some(SESSION), now);
        assert_eq!(
            SessionTurn::read(&fs::File::open(&path).unwrap())
                .unwrap()
                .id(),
            Some(old)
        );
        saved.retry(Some(SESSION), retry);
        let SessionTurn::Unknown { turn, receipt } =
            SessionTurn::read(&fs::File::open(&path).unwrap()).unwrap()
        else {
            panic!("expected this turn's unknown outcome");
        };
        assert_eq!(Some(turn), saved.turn);
        assert_ne!(turn, old);
        assert_eq!(receipt.exchange.prompt, Some([1; 32]));
        assert_eq!(saved.retry_at(), None);
    }

    #[test]
    fn retention_prunes_abandoned_receipts_and_preserves_recent_ones() {
        let root = tempfile::tempdir().unwrap();
        let old_dir = root.path().join("a".repeat(64));
        let live_dir = root.path().join("b".repeat(64));
        let old = SavedOutcome::new(old_dir.clone(), true);
        let live = SavedOutcome::new(live_dir.clone(), true);
        fs::create_dir(&old_dir).unwrap();
        fs::create_dir(&live_dir).unwrap();
        let expired = old.path(SESSION).unwrap();
        let recent = live.path(SESSION).unwrap();
        let now = SystemTime::now();
        let temporary = tempfile::Builder::new()
            .prefix(TEMPORARY_PREFIX)
            .tempfile_in(&old_dir)
            .unwrap()
            .keep()
            .unwrap()
            .1;
        use std::os::unix::fs::OpenOptionsExt;
        let create = |path: &Path| {
            fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(path)
                .unwrap()
        };
        for path in [expired, temporary, old_dir.join(".tmp123456")] {
            create(&path).set_modified(now - RETENTION).unwrap();
        }
        create(&recent);
        prune_at(root.path(), now).unwrap();
        assert!(!old_dir.exists());
        assert!(recent.exists());
    }
}

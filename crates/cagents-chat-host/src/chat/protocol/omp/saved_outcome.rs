//! Preserve an unknown outcome only while it still closes the same history.
use crate::chat::Launch;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

const RETENTION: Duration = Duration::from_secs(90 * 24 * 60 * 60);
const RETRY_INTERVAL: Duration = Duration::from_secs(30);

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

fn lock(root: &Path) -> io::Result<crate::instance::OwnedLock> {
    crate::instance::owned_lock(&root.join("receipts.lock"), libc::LOCK_EX | libc::LOCK_NB)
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
        let mut empty = true;
        for file in files {
            let file = file?;
            let path = file.path();
            if path.extension().is_some_and(|ext| ext == "json")
                && path
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| uuid::Uuid::try_parse(name).is_ok())
                && is_expired_receipt(&path, now)?
            {
                // A new save may have replaced the file since we scanned it.
                let _guard = lock(root)?;
                if is_expired_receipt(&path, now)? {
                    remove(&path)?;
                    continue;
                }
            }
            empty = false;
        }
        if empty {
            // A save may have added a receipt since we scanned the namespace.
            let _guard = lock(root)?;
            if let Err(error) = fs::remove_dir(&directory)
                && !matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                )
            {
                return Err(error);
            }
        }
    }
    Ok(())
}

fn is_expired_receipt(path: &Path, now: SystemTime) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.is_file() && expired(&metadata, now)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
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
            let mut digest = Sha256::new();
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
            Some(digest.finalize().into())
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
    finished_at: u64,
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
    unknown: Option<u64>,
    save_retry: Option<SaveRetry>,
    invalidating: BTreeMap<PathBuf, Instant>,
    invalidate_on_identity: bool,
}

impl SavedOutcome {
    pub(super) fn for_launch(launch: &Launch) -> Option<Self> {
        let namespace = crate::agent::omp_prompt_namespace(&launch.recipe)?;
        let location = serde_json::to_vec(&(namespace, &launch.recipe.working_directory)).ok()?;
        let directory = root()?.join(format!("{:x}", Sha256::digest(location)));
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
            invalidating: BTreeMap::new(),
            invalidate_on_identity: false,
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

    pub(super) fn finish_history(&mut self, session: &str, idle: bool) -> Option<u64> {
        let restore = std::mem::take(&mut self.restore);
        self.live = self.history.take()?;
        self.settled = Some(self.live.clone());
        if !restore || !idle || self.live.prompt.is_none() {
            return None;
        }
        let path = self.path(session)?;
        let mut bytes = Vec::new();
        let file = crate::secure_file::open_existing_private_file_readonly(&path).ok()?;
        if expired(&file.metadata().ok()?, SystemTime::now()) {
            return None;
        }
        file.take(1025).read_to_end(&mut bytes).ok()?;
        if bytes.len() > 1024 {
            return None;
        }
        let receipt: Receipt = serde_json::from_slice(&bytes).ok()?;
        if receipt.exchange != self.live {
            return None;
        }
        self.saved_at = Some(receipt.finished_at);
        self.saved_at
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
        self.invalidate_on_identity = false;
        self.live = Exchange::default();
        self.history = None;
        self.settled = None;
    }

    pub(super) fn settle(&mut self) {
        // The next prompt can echo before its start. It cannot supply the
        // missing evidence for the preceding turn's outcome.
        self.settled = Some(self.live.clone());
    }

    pub(super) fn start(&mut self, session: Option<&str>, now: Instant) {
        self.history = None;
        if self.live.prompt == self.settled.take().and_then(|exchange| exchange.prompt) {
            self.live = Exchange::default();
        }
        self.saved_at = None;
        self.unknown = None;
        self.save_retry = None;
        self.restore = false;
        self.invalidate_on_identity = session.is_none();
        if let Some(path) = session.and_then(|session| self.path(session)) {
            self.invalidating.entry(path).or_insert(now);
        }
        self.retry_invalidations(now);
    }

    fn retry_invalidations(&mut self, now: Instant) {
        let root = self
            .directory
            .parent()
            .expect("outcome directory has a parent");
        self.invalidating.retain(|path, deadline| {
            if now < *deadline {
                return true;
            }
            // An absent namespace has no receipt and requires no lock file.
            let result = (|| {
                crate::secure_file::reject_symlink_components(&self.directory)?;
                match crate::secure_file::validate_owned_directory(&self.directory) {
                    Ok(()) => {
                        let _guard = lock(root)?;
                        remove(path)
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(error),
                }
            })();
            match result {
                Ok(()) => false,
                Err(error) => {
                    *deadline = now + RETRY_INTERVAL;
                    tracing::debug!(%error, "Cannot remove the preceding Oh My Pi turn outcome");
                    true
                }
            }
        });
    }

    pub(super) fn maintain(
        &mut self,
        session: Option<&str>,
        finished_at: Option<u64>,
        now: Instant,
    ) {
        if self.invalidate_on_identity
            && let Some(path) = session.and_then(|session| self.path(session))
        {
            self.invalidating.entry(path).or_insert(now);
            self.invalidate_on_identity = false;
        }
        self.unknown = finished_at;
        self.retry(session, now);
    }

    pub(super) fn retry_at(&self) -> Option<Instant> {
        self.invalidating
            .values()
            .copied()
            .chain(
                self.save_retry
                    .as_ref()
                    .filter(|retry| self.unknown == Some(retry.receipt.finished_at))
                    .map(|retry| retry.at),
            )
            .min()
    }

    pub(super) fn retry(&mut self, session: Option<&str>, now: Instant) {
        self.retry_invalidations(now);
        if let (Some(session), Some(finished_at)) = (session, self.unknown) {
            self.save(session, finished_at, now);
        }
    }

    fn save(&mut self, session: &str, finished_at: u64, now: Instant) {
        if self.saved_at == Some(finished_at) {
            return;
        }
        let retry = self
            .save_retry
            .as_ref()
            .filter(|retry| retry.receipt.finished_at == finished_at);
        if retry.is_some_and(|retry| now < retry.at) {
            return;
        }
        let Some(path) = self.path(session) else {
            self.save_retry = None;
            return;
        };
        if self.invalidating.contains_key(&path) {
            return;
        }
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
                    finished_at,
                }
            }
        };
        let first_failure = retry.is_none();
        let result = (|| -> io::Result<()> {
            let root = self
                .directory
                .parent()
                .expect("outcome directory has a parent");
            crate::secure_file::prepare_private_directory(root)?;
            let _guard = lock(root)?;
            crate::secure_file::prepare_private_directory(&self.directory)?;
            let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
            serde_json::to_writer(&mut file, &receipt)?;
            file.as_file().sync_data()?;
            file.persist(path)?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.saved_at = Some(finished_at);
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

    const SESSION: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";

    #[test]
    fn an_unlink_failure_keeps_the_previous_session_queued_for_retry() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("outcomes");
        let mut saved = SavedOutcome::new(directory, true);
        let path = saved.path(SESSION).unwrap();
        // A directory in the receipt's place makes unlink fail reliably.
        fs::create_dir_all(&path).unwrap();
        let now = Instant::now();
        saved.start(Some(SESSION), now);
        assert_eq!(saved.retry_at(), Some(now + RETRY_INTERVAL));
        saved.switch_session();

        fs::remove_dir(&path).unwrap();
        fs::write(&path, "stale receipt").unwrap();
        saved.retry(None, now);
        assert!(path.exists());
        saved.retry(None, now + RETRY_INTERVAL);
        assert!(!path.exists());
        assert_eq!(saved.retry_at(), None);
    }

    #[test]
    fn a_failed_save_retries_on_its_deadline_without_another_publish() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("outcomes");
        fs::write(&directory, "namespace unavailable").unwrap();
        let mut saved = SavedOutcome::new(directory.clone(), false);
        saved.settled = Some(Exchange {
            prompt: Some([1; 32]),
            reply: None,
        });
        let now = Instant::now();
        saved.maintain(Some(SESSION), Some(42), now);
        assert_eq!(saved.retry_at(), Some(now + RETRY_INTERVAL));

        fs::remove_file(directory).unwrap();
        saved.maintain(Some(SESSION), Some(42), now);
        let path = saved.path(SESSION).unwrap();
        assert!(!path.exists());

        saved.settled = Some(Exchange::default());
        saved.retry(Some(SESSION), now + RETRY_INTERVAL);
        let receipt: Receipt = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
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
        fs::File::create(&expired)
            .unwrap()
            .set_modified(now - RETENTION)
            .unwrap();
        fs::File::create(&recent).unwrap();
        prune_at(root.path(), now).unwrap();
        assert!(!old_dir.exists());
        assert!(recent.exists());
    }
}

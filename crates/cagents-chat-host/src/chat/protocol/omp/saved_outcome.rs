//! Preserve an unknown outcome only while it still closes the same history.
use crate::chat::Launch;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::{self, Read},
    path::PathBuf,
};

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

#[derive(Serialize, Deserialize)]
struct Receipt {
    exchange: Exchange,
    finished_at: u64,
}

pub(super) struct SavedOutcome {
    directory: PathBuf,
    restore: bool,
    history: Option<Exchange>,
    live: Exchange,
    settled: Option<Exchange>,
    saved_at: Option<u64>,
}

impl SavedOutcome {
    pub(super) fn for_launch(launch: &Launch) -> Option<Self> {
        let namespace = crate::agent::omp_prompt_namespace(&launch.recipe)?;
        let location = serde_json::to_vec(&(namespace, &launch.recipe.working_directory)).ok()?;
        let directory = crate::instance::project_dirs()?
            .data_dir()
            .join("omp-turn-outcomes")
            .join(format!("{:x}", Sha256::digest(location)));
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
        crate::secure_file::open_existing_private_file_readonly(&path)
            .ok()?
            .take(1025)
            .read_to_end(&mut bytes)
            .ok()?;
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
        self.live = Exchange::default();
        self.history = None;
        self.settled = None;
    }

    pub(super) fn settle(&mut self) {
        // The next prompt can echo before its start. It cannot supply the
        // missing evidence for the preceding turn's outcome.
        self.settled = Some(self.live.clone());
    }

    pub(super) fn start(&mut self, session: Option<&str>) {
        self.history = None;
        if self.live.prompt == self.settled.take().and_then(|exchange| exchange.prompt) {
            self.live = Exchange::default();
        }
        let had_receipt = self.saved_at.take().is_some() || self.restore;
        self.restore = false;
        if had_receipt
            && let Some(path) = session.and_then(|session| self.path(session))
            && let Err(error) = std::fs::remove_file(path)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "Cannot remove the preceding Oh My Pi turn outcome");
        }
    }

    pub(super) fn save(&mut self, session: &str, finished_at: u64) {
        if self.saved_at == Some(finished_at) {
            return;
        }
        let Some(exchange) = self
            .settled
            .as_ref()
            .filter(|exchange| exchange.prompt.is_some())
        else {
            return;
        };
        let Some(path) = self.path(session) else {
            return;
        };
        let result = (|| -> io::Result<()> {
            crate::secure_file::prepare_private_directory(&self.directory)?;
            let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
            serde_json::to_writer(
                &mut file,
                &Receipt {
                    exchange: exchange.clone(),
                    finished_at,
                },
            )?;
            file.as_file().sync_data()?;
            file.persist(path)?;
            Ok(())
        })();
        match result {
            Ok(()) => self.saved_at = Some(finished_at),
            Err(error) => tracing::warn!(%error, "Cannot save Oh My Pi's unknown turn outcome"),
        }
    }
}

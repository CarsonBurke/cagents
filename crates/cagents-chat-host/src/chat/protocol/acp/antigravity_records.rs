//! Conversation facts omitted by Antigravity's session/load.
use crate::digest::{hex, sha256_hex};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::SystemTime,
};

use super::super::{
    recorded_mode::{RecordedMode, milliseconds},
    saved,
};
use crate::{agent::Provider, model::LaunchRecipe};

#[derive(Deserialize, Serialize)]
struct QuestionRecord {
    call: String,
    output: String,
}

impl saved::Fact for QuestionRecord {
    const KIND: &'static str = saved::QUESTIONS;
    const LABEL: &'static str = "Antigravity question record";
    // A transcript output is at most 1 MiB plus its truncation note.
    // JSON escaping can expand one byte to six.
    const MAX_BYTES: u64 = 7 * 1024 * 1024;

    fn validate_scope(scope: &str) -> Result<(), String> {
        validate_scope(scope)
    }

    fn identity(&self) -> String {
        self.call.clone()
    }
}

#[derive(Deserialize, Serialize)]
struct PermissionRecord {
    mode: String,
    /// The reader chose this mode themselves, rather than the agent
    /// changing to it or cagents falling back to it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    chosen: bool,
}

impl saved::Fact for PermissionRecord {
    const KIND: &'static str = "antigravity-permission-modes";
    const LABEL: &'static str = "Antigravity permission mode";
    const MAX_BYTES: u64 = 256;
    const MUTABLE: bool = true;

    fn validate_scope(scope: &str) -> Result<(), String> {
        validate_scope(scope)
    }

    fn identity(&self) -> String {
        "mode".into()
    }
}

fn validate_scope(scope: &str) -> Result<(), String> {
    if scope.len() == 64 && scope.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err("Invalid Antigravity conversation record scope".into())
    }
}

#[derive(Clone)]
pub(super) struct Records {
    root: PathBuf,
    home: PathBuf,
    fingerprint: AntigravityTranscriptHome,
    #[cfg(test)]
    pub(super) fail_permission_writes: std::cell::Cell<u8>,
}

/// The physical account directory pinned by an Antigravity chat's records.
/// The roster can read the pin without touching the filesystem or the actor.
#[derive(Clone, Default)]
pub struct AntigravityTranscriptHome(Arc<OnceLock<FingerprintedHome>>);

impl AntigravityTranscriptHome {
    pub(in crate::chat::protocol) fn scope(&self, session: &str) -> Option<String> {
        let mut scope = self.0.get()?.digest.clone();
        scope.update([0]);
        scope.update(session.as_bytes());
        Some(hex(&scope.finalize()))
    }

    #[cfg(test)]
    pub(in crate::chat::protocol) fn fixture(home: &Path) -> Self {
        Self(Arc::new(OnceLock::from(
            Records::fingerprint(home).unwrap().unwrap(),
        )))
    }
}

struct FingerprintedHome {
    directory: PathBuf,
    inode: u64,
    device: u64,
    digest: Sha256,
}

impl Records {
    pub fn for_launch(recipe: &LaunchRecipe) -> Option<Self> {
        Self::for_launch_at(saved::root()?, recipe)
    }

    pub(super) fn for_launch_at(root: PathBuf, recipe: &LaunchRecipe) -> Option<Self> {
        let selected = crate::agent::antigravity::selected_home(&recipe.arguments).ok()?;
        if selected.is_none()
            && (recipe.unset_environment.contains("HOME")
                || recipe.environment.get("HOME").is_none_or(String::is_empty))
        {
            return None;
        }
        Some(Self {
            root,
            home: Provider::Antigravity.session_root(recipe)?,
            fingerprint: AntigravityTranscriptHome::default(),
            #[cfg(test)]
            fail_permission_writes: std::cell::Cell::new(0),
        })
    }

    fn fingerprint(home: &Path) -> io::Result<Option<FingerprintedHome>> {
        let home = match home.canonicalize() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        let metadata = home.metadata()?;
        if !metadata.is_dir() {
            return Err(io::Error::other(
                "Antigravity's account state is not a directory",
            ));
        }
        let mut scope = Sha256::new();
        scope.update(b"cagents:antigravity-question-records:v1");
        // A mount can get a new device number without changing its directory.
        scope.update(metadata.ino().to_be_bytes());
        scope.update(home.as_os_str().as_bytes());
        Ok(Some(FingerprintedHome {
            directory: home,
            inode: metadata.ino(),
            device: metadata.dev(),
            digest: scope,
        }))
    }

    pub(super) fn pinned_home(&self) -> AntigravityTranscriptHome {
        self.fingerprint.clone()
    }

    pub(super) fn scope(&self, session: &str) -> Option<String> {
        self.permission_scope(session).ok().flatten()
    }

    pub fn permission_mode(&self, session: &str) -> Option<String> {
        self.permission_choice(session).map(|(mode, _)| mode)
    }

    /// The conversation's saved mode, and whether the reader chose it.
    pub fn permission_choice(&self, session: &str) -> Option<(String, bool)> {
        let (record, _) = self.permission_record(session)?;
        Some((record.mode, record.chosen))
    }

    /// The conversation's saved mode with when it was saved, which is at every
    /// opening and every change.
    pub fn recorded_mode(&self, session: &str) -> Option<RecordedMode> {
        let (record, saved) = self.permission_record(session)?;
        Some(RecordedMode {
            mode: Some(record.mode),
            at: milliseconds(saved),
        })
    }

    fn permission_record(&self, session: &str) -> Option<(PermissionRecord, SystemTime)> {
        match saved::find_dated::<PermissionRecord>(&self.root, &self.scope(session)?, "mode") {
            Ok(found) => found.filter(|(record, _)| known_mode(&record.mode)),
            Err(error) => {
                tracing::warn!(%error, "Cannot load Antigravity permission mode");
                None
            }
        }
    }

    pub fn save_permission_mode(
        &self,
        session: &str,
        mode: &str,
        chosen: bool,
    ) -> io::Result<bool> {
        let Some(scope) = self.permission_scope(session)? else {
            return Ok(false);
        };
        #[cfg(test)]
        if self.fail_permission_writes.get() > 0 {
            self.fail_permission_writes
                .set(self.fail_permission_writes.get() - 1);
            return Err(io::Error::other("fixture could not write permission mode"));
        }
        let known = known_mode(mode);
        let record = PermissionRecord {
            mode: if known { mode } else { "default" }.into(),
            chosen: chosen && known,
        };
        saved::replace(&self.root, &scope, &record)?;
        Ok(true)
    }

    pub fn invalidate_permission_mode(&self, session: &str) -> io::Result<()> {
        if let Some(scope) = self.permission_scope(session)? {
            saved::remove::<PermissionRecord>(&self.root, &scope, "mode")?;
        }
        Ok(())
    }

    fn permission_scope(&self, session: &str) -> io::Result<Option<String>> {
        if self.fingerprint.0.get().is_none()
            && let Some(fingerprint) = Self::fingerprint(&self.home)?
        {
            let _ = self.fingerprint.0.set(fingerprint);
        }
        Ok(self.fingerprint.scope(session))
    }

    pub fn save(&self, session: &str, call: &str, output: &str) {
        let Some(scope) = self.scope(session) else {
            return;
        };
        let source = uuid::Uuid::try_parse(session)
            .ok()
            .filter(|id| id.to_string() == session)
            .zip(self.fingerprint.0.get())
            .map(|(session, home)| saved::Source::Antigravity {
                home: home.directory.clone(),
                inode: home.inode,
                device: Some(home.device),
                session,
            });
        if let Err(error) = saved::save(
            &self.root,
            &scope,
            &QuestionRecord {
                call: call_key(call),
                output: output.to_owned(),
            },
            source.as_ref(),
        ) {
            tracing::warn!(%error, "Cannot save Antigravity question record");
        }
    }

    pub fn load(&self, session: &str, call: &str) -> Option<String> {
        match saved::find::<QuestionRecord>(&self.root, &self.scope(session)?, &call_key(call)) {
            Ok(record) => record
                .map(|record| record.output)
                .filter(|output| !output.is_empty()),
            Err(error) => {
                tracing::warn!(%error, "Cannot load Antigravity question records");
                None
            }
        }
    }
}

fn known_mode(mode: &str) -> bool {
    mode == crate::chat::ANTIGRAVITY_BYPASS
        || Provider::Antigravity.permission_modes().contains(&mode)
}

fn call_key(call: &str) -> String {
    sha256_hex(call.as_bytes())
}

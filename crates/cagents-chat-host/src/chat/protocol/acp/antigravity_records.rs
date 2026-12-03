//! Conversation facts omitted by Antigravity's session/load.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    cell::OnceCell,
    io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

use super::super::saved;
use crate::{agent::Provider, model::LaunchRecipe};

#[derive(Deserialize, Serialize)]
struct QuestionRecord {
    call: String,
    output: String,
}

impl saved::Fact for QuestionRecord {
    const KIND: &'static str = "antigravity-question-records";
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
}

impl saved::Fact for PermissionRecord {
    const KIND: &'static str = "antigravity-permission-modes";
    const LABEL: &'static str = "Antigravity permission mode";
    const MAX_BYTES: u64 = 256;

    fn validate_scope(scope: &str) -> Result<(), String> {
        validate_scope(scope)
    }

    fn identity(&self) -> String {
        "mode".into()
    }
}

/// A user reduced a saved conversation from process-wide bypass. The mode
/// starts at Default even if an older record named a broader policy. Keep
/// later non-bypass modes here so neither the original launch nor a closing
/// provider's last reported bypass can become effective again.
#[derive(Deserialize, Serialize)]
struct AskingRestart {
    mode: String,
}

impl AskingRestart {
    fn read(root: &Path, scope: &str) -> io::Result<Option<Self>> {
        let mark = saved::find::<Self>(root, scope, "return-to-asking")?;
        if mark.as_ref().is_some_and(|mark| {
            !known_mode(&mark.mode) || mark.mode == crate::chat::ANTIGRAVITY_BYPASS
        }) {
            return Err(io::Error::other("Invalid saved Antigravity asking policy"));
        }
        Ok(mark)
    }

    fn save(root: &Path, scope: &str, mode: &str) -> io::Result<()> {
        saved::replace(root, scope, &Self { mode: mode.into() })
    }
}

impl saved::Fact for AskingRestart {
    const KIND: &'static str = <PermissionRecord as saved::Fact>::KIND;
    const LABEL: &'static str = "Antigravity permission downgrade";
    const MAX_BYTES: u64 = 256;

    fn validate_scope(scope: &str) -> Result<(), String> {
        validate_scope(scope)
    }

    fn identity(&self) -> String {
        "return-to-asking".into()
    }
}

fn validate_scope(scope: &str) -> Result<(), String> {
    if scope.len() == 64 && scope.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err("Invalid Antigravity conversation record scope".into())
    }
}

pub(super) struct Records {
    root: PathBuf,
    home: PathBuf,
    fingerprint: OnceCell<Sha256>,
    #[cfg(test)]
    pub(super) fail_permission_writes: std::cell::Cell<u8>,
    #[cfg(test)]
    pub(super) fail_next_asking_read: std::cell::Cell<bool>,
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
            fingerprint: OnceCell::new(),
            #[cfg(test)]
            fail_permission_writes: std::cell::Cell::new(0),
            #[cfg(test)]
            fail_next_asking_read: std::cell::Cell::new(false),
        })
    }

    fn fingerprint(home: &Path) -> io::Result<Option<Sha256>> {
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
        Ok(Some(scope))
    }

    fn scope(&self, session: &str) -> Option<String> {
        self.permission_scope(session).ok().flatten()
    }

    pub(super) fn arm_asking_restart(&self, session: &str) -> io::Result<()> {
        let scope = self.permission_scope(session)?.ok_or_else(|| {
            io::Error::other("The exact Antigravity account state is unavailable")
        })?;
        AskingRestart::save(&self.root, &scope, "default")
    }

    pub(super) fn asking_restart(&self, session: &str) -> io::Result<Option<String>> {
        #[cfg(test)]
        if self.fail_next_asking_read.replace(false) {
            return Err(io::Error::other("fixture could not read asking receipt"));
        }
        let Some(scope) = self.permission_scope(session)? else {
            return Ok(None);
        };
        Ok(AskingRestart::read(&self.root, &scope)?.map(|mark| mark.mode))
    }

    pub fn permission_mode(&self, session: &str) -> Option<String> {
        let scope = self.scope(session)?;
        let read = || -> io::Result<Option<String>> {
            if let Some(mark) = AskingRestart::read(&self.root, &scope)? {
                return Ok(Some(mark.mode));
            }
            Ok(saved::find::<PermissionRecord>(&self.root, &scope, "mode")?
                .map(|record| record.mode)
                .filter(|mode| known_mode(mode)))
        };
        match read() {
            Ok(mode) => mode,
            Err(error) => {
                tracing::warn!(%error, "Cannot load Antigravity permission mode");
                None
            }
        }
    }

    pub fn save_permission_mode(&self, session: &str, mode: &str) -> io::Result<bool> {
        let Some(scope) = self.permission_scope(session)? else {
            return Ok(false);
        };
        #[cfg(test)]
        if self.fail_permission_writes.get() > 0 {
            self.fail_permission_writes
                .set(self.fail_permission_writes.get() - 1);
            return Err(io::Error::other("fixture could not write permission mode"));
        }
        let mode = if known_mode(mode) { mode } else { "default" };
        if AskingRestart::read(&self.root, &scope)?.is_some() {
            if mode == crate::chat::ANTIGRAVITY_BYPASS {
                return Ok(false);
            }
            AskingRestart::save(&self.root, &scope, mode)?;
        } else {
            saved::replace(&self.root, &scope, &PermissionRecord { mode: mode.into() })?;
        }
        Ok(true)
    }

    pub fn invalidate_permission_mode(&self, session: &str) -> io::Result<()> {
        if let Some(scope) = self.permission_scope(session)? {
            if AskingRestart::read(&self.root, &scope)?.is_some() {
                AskingRestart::save(&self.root, &scope, "default")?;
            } else {
                saved::remove::<PermissionRecord>(&self.root, &scope, "mode")?;
            }
        }
        Ok(())
    }

    fn permission_scope(&self, session: &str) -> io::Result<Option<String>> {
        if self.fingerprint.get().is_none()
            && let Some(fingerprint) = Self::fingerprint(&self.home)?
        {
            let _ = self.fingerprint.set(fingerprint);
        }
        Ok(self.fingerprint.get().map(|fingerprint| {
            let mut scope = fingerprint.clone();
            scope.update([0]);
            scope.update(session.as_bytes());
            format!("{:x}", scope.finalize())
        }))
    }

    pub fn save(&self, session: &str, call: &str, output: &str) {
        let Some(scope) = self.scope(session) else {
            return;
        };
        if let Err(error) = saved::save(
            &self.root,
            &scope,
            &QuestionRecord {
                call: call_key(call),
                output: output.to_owned(),
            },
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
    format!("{:x}", Sha256::digest(call.as_bytes()))
}

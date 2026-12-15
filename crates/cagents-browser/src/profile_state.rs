//! What cagents keeps about the person's CEF profile beside Chromium's own
//! files: which password store its cookies are encrypted under.
//!
//! The pane host reads it before CEF starts and writes it once the store is
//! chosen. A profile without the file is a new one, or one from before the
//! store was pinned, whose cookies were stored under `basic`.

use std::{
    io::{self, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::keyring::PasswordStore;

/// The file's name, in the profile's root.
pub const FILE: &str = "cagents-profile.json";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfileState {
    /// The store the profile's cookies are encrypted under.
    pub password_store: Option<PasswordStore>,
}

impl ProfileState {
    fn path(profile: &Path) -> PathBuf {
        profile.join(FILE)
    }

    /// The profile's state; the default when it has none or it can't be
    /// read, as for a new profile.
    pub fn load(profile: &Path) -> Self {
        std::fs::read(Self::path(profile))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Replaces the profile's state at once, readable only by this user.
    pub fn save(&self, profile: &Path) -> io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;

        let path = Self::path(profile);
        let partial = path.with_extension("json.partial");
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&partial)?;
        file.write_all(&serde_json::to_vec(self).map_err(io::Error::other)?)?;
        file.sync_all()?;
        std::fs::rename(partial, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_state_round_trips_and_a_missing_or_damaged_file_is_a_new_profile() {
        let profile = tempfile::tempdir().unwrap();
        assert_eq!(ProfileState::load(profile.path()), ProfileState::default());
        let state = ProfileState {
            password_store: Some(PasswordStore::Libsecret),
        };
        state.save(profile.path()).unwrap();
        assert_eq!(ProfileState::load(profile.path()), state);
        assert_eq!(
            std::fs::read_to_string(profile.path().join(FILE)).unwrap(),
            r#"{"password_store":"gnome-libsecret"}"#
        );
        std::fs::write(profile.path().join(FILE), b"{").unwrap();
        assert_eq!(ProfileState::load(profile.path()), ProfileState::default());
    }
}

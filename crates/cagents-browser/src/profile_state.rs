//! What cagents keeps about the person's CEF profile beside Chromium's own
//! files: which password store its cookies are encrypted under, whether
//! the person was offered an import of their sign-ins from another browser,
//! and why its pages last ran outside Chromium's sandbox, if the person was
//! told.
//!
//! The pane host reads it before CEF starts and writes it once the store is
//! chosen, and again when the UI says it made the offer. A profile without
//! the file is a new one, or one from before the store was pinned, whose
//! cookies were stored under `basic`.

use std::{
    io::{self, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    keyring::{Choice, PasswordStore},
    protocol::{ImportOffer, Unsandboxed},
};

/// The file's name, in the profile's root.
pub const FILE: &str = "cagents-profile.json";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfileState {
    /// The store the profile's cookies are encrypted under.
    pub password_store: Option<PasswordStore>,
    /// The store a launch used when the person was last offered an import.
    pub import_offered: Option<PasswordStore>,
    /// Why the profile's pages ran outside Chromium's sandbox when the
    /// person was told so; `None` once they run inside it again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unsandboxed: Option<Unsandboxed>,
    /// Whether the person was told that this profile stores cookies under
    /// Chromium's built-in `basic` key instead of a system keyring; cleared
    /// once the profile runs on a keyring again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub basic_keyring_noticed: bool,
}

impl ProfileState {
    /// Takes in a launch's `choice` and says whether the person should be
    /// offered an import: once for a new profile, and again whenever its
    /// keyring can't be used and the cookies stored under it can't be read.
    /// A launch whose store reads everything the profile stored ends such a
    /// spell, so the next one offers again.
    pub fn choose(&mut self, choice: Choice) -> Option<ImportOffer> {
        self.password_store = choice.pin;
        let lost = choice.pin.is_some_and(|pin| pin != choice.store);
        match self.import_offered {
            None if lost => Some(ImportOffer::KeyringLost),
            None => Some(ImportOffer::New),
            Some(offered) if lost && offered != choice.store => Some(ImportOffer::KeyringLost),
            Some(_) if lost => None,
            Some(_) => {
                self.import_offered = Some(choice.store);
                None
            }
        }
    }

    /// The person was offered an import while the profile used `store`.
    pub fn offered(&mut self, store: PasswordStore) {
        self.import_offered = Some(store);
    }

    /// Records that this launch runs the profile's pages outside the
    /// sandbox for `why`, or inside it for `None`, and whether the person
    /// should be told: once for each reason, and again if the sandbox ran
    /// in between.
    pub fn unsandboxed(&mut self, why: Option<Unsandboxed>) -> bool {
        let notify = why.is_some() && why != self.unsandboxed;
        self.unsandboxed = why;
        notify
    }

    /// Records whether this launch stores cookies under `basic` (without the
    /// system keyring) and returns whether the person should be told: once on
    /// `basic`, and again if a keyring ran in between and is later lost.
    pub fn basic_keyring(&mut self, store: PasswordStore) -> bool {
        match store {
            PasswordStore::Basic => {
                let notify = !self.basic_keyring_noticed;
                self.basic_keyring_noticed = true;
                notify
            }
            _ => {
                self.basic_keyring_noticed = false;
                false
            }
        }
    }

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
            import_offered: None,
            unsandboxed: None,
            basic_keyring_noticed: false,
        };
        state.save(profile.path()).unwrap();
        assert_eq!(ProfileState::load(profile.path()), state);
        assert_eq!(
            std::fs::read_to_string(profile.path().join(FILE)).unwrap(),
            r#"{"password_store":"gnome-libsecret","import_offered":null}"#
        );
        std::fs::write(profile.path().join(FILE), b"{").unwrap();
        assert_eq!(ProfileState::load(profile.path()), ProfileState::default());
    }
    #[test]
    fn the_import_is_offered_once_and_again_each_time_the_keyring_is_lost() {
        use PasswordStore::*;
        let launch = |state: &mut ProfileState, store, pin| {
            let offer = state.choose(Choice { store, pin });
            if offer.is_some() {
                state.offered(store);
            }
            offer
        };
        let mut state = ProfileState::default();
        assert_eq!(
            launch(&mut state, Basic, Some(Basic)),
            Some(ImportOffer::New)
        );
        assert_eq!(launch(&mut state, Basic, Some(Basic)), None);
        // Moving to a keyring loses nothing: it reads the built-in key's
        // cookies.
        assert_eq!(launch(&mut state, Libsecret, Some(Libsecret)), None);
        assert_eq!(state.password_store, Some(Libsecret));
        // The keyring is gone: offered once while it stays gone.
        assert_eq!(
            launch(&mut state, Basic, Some(Libsecret)),
            Some(ImportOffer::KeyringLost)
        );
        assert_eq!(launch(&mut state, Basic, Some(Libsecret)), None);
        assert_eq!(state.password_store, Some(Libsecret), "the pin stays");
        // It came back, then went again.
        assert_eq!(launch(&mut state, Libsecret, Some(Libsecret)), None);
        assert_eq!(
            launch(&mut state, Basic, Some(Libsecret)),
            Some(ImportOffer::KeyringLost)
        );
        // An offer not yet made is made at the next launch.
        let mut unanswered = ProfileState::default();
        assert_eq!(
            unanswered.choose(Choice {
                store: Basic,
                pin: None
            }),
            Some(ImportOffer::New)
        );
        assert_eq!(
            unanswered.choose(Choice {
                store: Basic,
                pin: None
            }),
            Some(ImportOffer::New)
        );
        // A profile pinned before import offers were recorded whose keyring is
        // now lost gets KeyringLost, not New (#8093).
        let mut pinned_unoffered = ProfileState {
            password_store: Some(Libsecret),
            import_offered: None,
            unsandboxed: None,
            basic_keyring_noticed: false,
        };
        assert_eq!(
            launch(&mut pinned_unoffered, Basic, Some(Libsecret)),
            Some(ImportOffer::KeyringLost)
        );
        assert_eq!(launch(&mut pinned_unoffered, Basic, Some(Libsecret)), None);
        assert_eq!(
            launch(&mut pinned_unoffered, Libsecret, Some(Libsecret)),
            None
        );
        assert_eq!(
            launch(&mut pinned_unoffered, Basic, Some(Libsecret)),
            Some(ImportOffer::KeyringLost)
        );
    }

    #[test]
    fn the_person_is_told_once_per_reason_the_pages_run_unsandboxed() {
        let mut state = ProfileState::default();
        assert!(
            !state.unsandboxed(None),
            "inside the sandbox, nothing to tell"
        );
        assert!(state.unsandboxed(Some(Unsandboxed::AppArmor)));
        assert!(!state.unsandboxed(Some(Unsandboxed::AppArmor)), "told once");
        assert!(
            state.unsandboxed(Some(Unsandboxed::Refused)),
            "a new reason"
        );
        // Fixed, then restricted again.
        assert!(!state.unsandboxed(None));
        assert!(state.unsandboxed(Some(Unsandboxed::Refused)));

        let profile = tempfile::tempdir().unwrap();
        state.save(profile.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(profile.path().join(FILE)).unwrap(),
            r#"{"password_store":null,"import_offered":null,"unsandboxed":"refused"}"#
        );
        assert!(!ProfileState::load(profile.path()).unsandboxed(Some(Unsandboxed::Refused)));
    }

    #[test]
    fn the_person_is_told_once_when_cookies_run_without_a_keyring_and_again_after_loss() {
        use PasswordStore::{Basic, Libsecret};

        let mut state = ProfileState::default();
        assert!(
            state.basic_keyring(Basic),
            "first launch on basic notifies once"
        );
        assert!(
            !state.basic_keyring(Basic),
            "subsequent launches on basic do not repeat the notice"
        );
        assert!(
            !state.basic_keyring(Libsecret),
            "moving to a system keyring clears the flag silently"
        );
        assert!(!state.basic_keyring_noticed);
        assert!(
            state.basic_keyring(Basic),
            "falling back to basic after a pinned keyring is lost notifies again"
        );

        let profile = tempfile::tempdir().unwrap();
        state.save(profile.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(profile.path().join(FILE)).unwrap(),
            r#"{"password_store":null,"import_offered":null,"basic_keyring_noticed":true}"#
        );
        assert!(!ProfileState::load(profile.path()).basic_keyring(Basic));
    }
}

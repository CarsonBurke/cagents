//! Whether an account's Codex home reads the reader's one `config.toml`
//! through a link, or has a file of its own, and changing which it is.

use serde::{Deserialize, Serialize};

use super::super::codex_settings::{FILE, for_new_account, redirects};
use super::*;

/// What a managed Codex home does for settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnSettings {
    /// Edits to the shared `config.toml` don't reach the account.
    pub own: bool,
    /// Its own say something else than a copy of the shared ones would, so
    /// going back to those loses something.
    pub differs: bool,
}

impl OwnSettings {
    const SHARED: Self = Self {
        own: false,
        differs: false,
    };
}

impl Homes {
    /// What the account `key` does now, beside the reader's `system_home`.
    pub fn own_settings(&self, key: Uuid, system_home: &Path) -> io::Result<OwnSettings> {
        let file = self.codex_home(key)?.join(FILE);
        let shared = std::path::absolute(system_home)?.join(FILE);
        if links_to(&file, &shared) {
            return Ok(OwnSettings::SHARED);
        }
        let differs = match read_configuration(&file)? {
            None => false,
            Some(own) => match read_configuration(&shared)? {
                // A copy made for a new account may have gone without some.
                Some(shared) => {
                    own != shared && for_new_account(shared).map_or(true, |copy| own != copy)
                }
                None => !own.is_empty(),
            },
        };
        Ok(OwnSettings { own: true, differs })
    }

    /// Replaces the link to the shared settings with a copy of what they say
    /// now, whole, so nothing changes until either file is edited.
    ///
    /// The caller holds [`Self::try_lifecycle_lock`].
    pub fn keep_own_settings(&self, key: Uuid, system_home: &Path) -> io::Result<OwnSettings> {
        let current = self.own_settings(key, system_home)?;
        if current.own {
            return Ok(current);
        }
        let home = self.codex_home(key)?;
        let file = home.join(FILE);
        match read_configuration(&file)? {
            Some(bytes) => {
                // Private and whole from the moment it has its name, as Codex
                // may be reading.
                let mut copy = tempfile::NamedTempFile::new_in(&home)?;
                copy.write_all(&bytes)?;
                copy.as_file().sync_all()?;
                copy.persist(&file).map_err(|error| error.error)?;
            }
            // The link leads to a file that isn't there yet.
            None => fs::remove_file(&file)?,
        }
        self.own_settings(key, system_home)
    }

    /// Replaces the account's own settings with a link to the shared ones.
    /// Those that differ are kept unless `discard`, and so is an account whose
    /// work the shared settings would take elsewhere.
    ///
    /// The caller holds [`Self::try_lifecycle_lock`].
    pub fn share_settings(
        &self,
        key: Uuid,
        system_home: &Path,
        discard: bool,
    ) -> io::Result<OwnSettings> {
        let current = self.own_settings(key, system_home)?;
        if !current.own {
            return Ok(current);
        }
        let home = self.codex_home(key)?;
        let shared = std::path::absolute(system_home)?.join(FILE);
        // Linked to a file of its own, the account would follow itself, and
        // removing it would take the shared settings along.
        if leads_into(&shared, &home) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Your shared config.toml is in this account's own folder",
            ));
        }
        if let Some(bytes) = read_configuration(&shared)?
            && redirects(&bytes).map_err(|_| {
                // Nothing of the file goes into the message: it may hold a token.
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Your shared config.toml is not valid TOML",
                )
            })?
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Your shared config.toml names another model provider, address or sign-in method, which would take this account's work",
            ));
        }
        if current.differs && !discard {
            return Ok(current);
        }
        // The rename puts the link in place of the file at once.
        let link = home.join(format!(".{FILE}.{}", Uuid::new_v4()));
        std::os::unix::fs::symlink(&shared, &link)?;
        if let Err(error) = fs::rename(&link, home.join(FILE)) {
            let _ = fs::remove_file(&link);
            return Err(error);
        }
        Ok(OwnSettings::SHARED)
    }

    fn codex_home(&self, key: Uuid) -> io::Result<PathBuf> {
        if self.is_kept(Provider::Codex, key) {
            Ok(self.path(Provider::Codex, key))
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "The account's folder is gone",
            ))
        }
    }
}

/// Whether `file` is a link that leads to `shared`, which may not exist.
fn links_to(file: &Path, shared: &Path) -> bool {
    fs::read_link(file).is_ok_and(|target| {
        target == shared
            || fs::canonicalize(file)
                .is_ok_and(|file| fs::canonicalize(shared).is_ok_and(|shared| file == shared))
    })
}

/// Whether `file`, or what it links to, is in `folder`. A link may lead to a
/// file that isn't there yet.
fn leads_into(file: &Path, folder: &Path) -> bool {
    let place = fs::canonicalize(file).or_else(|_| {
        let parent = file.parent().unwrap_or(file);
        let target = fs::read_link(file).map_or_else(|_| file.into(), |to| parent.join(to));
        fs::canonicalize(target.parent().unwrap_or(&target))
    });
    place.is_ok_and(|place| fs::canonicalize(folder).is_ok_and(|folder| place.starts_with(folder)))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _root: tempfile::TempDir,
        system: PathBuf,
        homes: Homes,
        key: Uuid,
        file: PathBuf,
    }

    fn fixture(settings: Option<&str>, config: CodexConfig) -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let system = root.path().join("system");
        fs::create_dir(&system).unwrap();
        if let Some(settings) = settings {
            fs::write(system.join(FILE), settings).unwrap();
        }
        let homes = Homes::at(root.path().join("accounts"));
        let (key, home) = homes
            .create_with_config(Provider::Codex, Some(&system), config)
            .unwrap();
        Fixture {
            system,
            homes,
            key,
            file: home.join(FILE),
            _root: root,
        }
    }

    const KEPT: OwnSettings = OwnSettings {
        own: true,
        differs: false,
    };

    #[test]
    fn an_account_takes_a_copy_and_goes_back_to_the_shared_file() {
        use std::os::unix::fs::PermissionsExt;

        let made = fixture(Some("model = \"one\"\n"), CodexConfig::Shared);
        let (homes, key, system) = (&made.homes, made.key, made.system.as_path());
        assert_eq!(
            homes.own_settings(key, system).unwrap(),
            OwnSettings::SHARED
        );
        assert_eq!(homes.keep_own_settings(key, system).unwrap(), KEPT);
        let copy = fs::symlink_metadata(&made.file).unwrap();
        assert!(copy.is_file());
        assert_eq!(copy.permissions().mode() & 0o777, 0o600);

        // Its edits stay its own, and are not dropped unasked.
        fs::write(&made.file, "model = \"two\"\n").unwrap();
        let shared = || fs::read_to_string(system.join(FILE)).unwrap();
        assert_eq!(shared(), "model = \"one\"\n");
        let kept = homes.share_settings(key, system, false).unwrap();
        assert!(kept.own && kept.differs);
        assert_eq!(fs::read_to_string(&made.file).unwrap(), "model = \"two\"\n");

        assert_eq!(
            homes.share_settings(key, system, true).unwrap(),
            OwnSettings::SHARED
        );
        assert_eq!(fs::read_link(&made.file).unwrap(), system.join(FILE));
        assert_eq!(shared(), "model = \"one\"\n");
        assert_eq!(
            fs::read_dir(made.file.parent().unwrap()).unwrap().count(),
            1,
            "nothing else is left in the home"
        );
    }

    #[test]
    fn an_unchanged_copy_goes_back_without_a_question() {
        let made = fixture(Some("model = \"one\"\n"), CodexConfig::Copy);
        assert_eq!(
            made.homes
                .share_settings(made.key, &made.system, false)
                .unwrap(),
            OwnSettings::SHARED
        );
    }

    /// The copy went without what would take its work elsewhere, which the
    /// shared file still says.
    #[test]
    fn shared_settings_that_take_the_work_elsewhere_are_not_linked() {
        let made = fixture(
            Some("model = \"one\"\nopenai_base_url = \"https://fixture.invalid\"\n"),
            CodexConfig::Shared,
        );
        assert_eq!(
            made.homes.own_settings(made.key, &made.system).unwrap(),
            KEPT
        );
        let refused = made
            .homes
            .share_settings(made.key, &made.system, true)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("would take this account's work"));
        assert!(!refused.contains("fixture.invalid"));
        assert!(fs::symlink_metadata(&made.file).unwrap().is_file());
    }

    /// A reader's `config.toml` may be a link to one account's own.
    #[test]
    fn an_account_whose_own_file_is_the_shared_one_keeps_it() {
        let made = fixture(Some("model = \"one\"\n"), CodexConfig::Copy);
        let shared = made.system.join(FILE);
        let refuses = || {
            let refused = made
                .homes
                .share_settings(made.key, &made.system, true)
                .unwrap_err();
            assert!(refused.to_string().contains("own folder"), "{refused}");
        };
        fs::remove_file(&shared).unwrap();
        std::os::unix::fs::symlink(&made.file, &shared).unwrap();
        refuses();
        assert_eq!(fs::read_to_string(&made.file).unwrap(), "model = \"one\"\n");
        fs::remove_file(&made.file).unwrap();
        refuses();
        assert!(fs::symlink_metadata(&made.file).is_err());
    }

    #[test]
    fn a_shared_file_that_is_not_there_yet_can_be_followed_and_let_go() {
        let made = fixture(None, CodexConfig::Shared);
        let (homes, key, system) = (&made.homes, made.key, made.system.as_path());
        assert_eq!(homes.own_settings(key, system).unwrap(), KEPT);
        homes.share_settings(key, system, false).unwrap();
        assert_eq!(
            homes.own_settings(key, system).unwrap(),
            OwnSettings::SHARED
        );
        fs::write(system.join(FILE), "model = \"later\"\n").unwrap();
        assert_eq!(
            fs::read_to_string(&made.file).unwrap(),
            "model = \"later\"\n"
        );
        fs::remove_file(system.join(FILE)).unwrap();
        assert_eq!(homes.keep_own_settings(key, system).unwrap(), KEPT);
        assert!(fs::symlink_metadata(&made.file).is_err());
    }
}

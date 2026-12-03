//! Immutable physical provider-home identity captured for an exact launch.
//! This records filesystem identity, never credentials or a claimed provider login.

use std::{
    ffi::OsString,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use super::{
    AccountId,
    home::Homes,
    registry::{Registry, Store},
};
use crate::agent::Provider;

#[derive(Debug)]
pub enum ScopeError {
    Invalid(String),
    Unavailable(String),
}
impl std::fmt::Display for ScopeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) | Self::Unavailable(message) => message.fmt(f),
        }
    }
}
impl From<&str> for ScopeError {
    fn from(message: &str) -> Self {
        Self::Invalid(message.into())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LaunchAccountScope {
    pub provider: Provider,
    #[serde(with = "crate::selected_file_path::required")]
    pub canonical_home: PathBuf,
    pub device: u64,
    pub inode: u64,
    /// Optional registry metadata for purge, never the annotation authority.
    pub registered_id: Option<AccountId>,
    /// All registry aliases validated against this physical tuple at capture.
    /// Used only to remember deletion associations, never for read/write access.
    #[serde(default)]
    pub purge_ids: Vec<AccountId>,
}

impl LaunchAccountScope {
    /// Compare this captured home across related actors without returning
    /// the home pathname, inode, or registry associations to the window.
    pub fn queue_fingerprint(&self) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        use std::os::unix::ffi::OsStrExt;

        let mut digest = Sha256::new();
        digest.update(b"cagents:retired-queue-account:v1");
        digest.update(self.provider.executable().as_bytes());
        digest.update([0]);
        digest.update(self.device.to_be_bytes());
        digest.update(self.inode.to_be_bytes());
        digest.update(self.canonical_home.as_os_str().as_bytes());
        digest.finalize().into()
    }

    /// `environment` must describe the actual child environment after explicit
    /// removals and captured inheritance. Do not consult a later UI selection.
    pub fn resolve(
        provider: Provider,
        cwd: &Path,
        arguments: &[String],
        environment: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Self, String> {
        Self::resolve_for_start(provider, cwd, arguments, environment)
            .map_err(|error| error.to_string())
    }

    pub fn resolve_for_start(
        provider: Provider,
        cwd: &Path,
        arguments: &[String],
        environment: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Self, ScopeError> {
        let registry = Store::installation().and_then(|store| store.load().ok());
        let homes = Homes::installation();
        Self::resolve_with_registry_for_start(
            provider,
            cwd,
            arguments,
            environment,
            registry.as_ref(),
            homes.as_ref(),
        )
    }

    #[cfg(test)]
    fn resolve_with_registry(
        provider: Provider,
        cwd: &Path,
        arguments: &[String],
        environment: impl Fn(&str) -> Option<OsString>,
        registry: Option<&Registry>,
        homes: Option<&Homes>,
    ) -> Result<Self, String> {
        Self::resolve_with_registry_for_start(
            provider,
            cwd,
            arguments,
            environment,
            registry,
            homes,
        )
        .map_err(|error| error.to_string())
    }

    fn resolve_with_registry_for_start(
        provider: Provider,
        cwd: &Path,
        arguments: &[String],
        environment: impl Fn(&str) -> Option<OsString>,
        registry: Option<&Registry>,
        homes: Option<&Homes>,
    ) -> Result<Self, ScopeError> {
        if !cwd.is_absolute() {
            return Err(
                "The provider launch needs an absolute working directory for account scope".into(),
            );
        }
        let path = if provider == Provider::Antigravity {
            match crate::agent::antigravity::selected_home(arguments)? {
                Some(path) => path.to_path_buf(),
                None => {
                    let home = environment("HOME")
                        .filter(|value| !value.is_empty())
                        .ok_or("The provider launch has no effective credential home")?;
                    cwd.join(home).join(".gemini")
                }
            }
        } else if provider == Provider::Muse {
            super::muse_config(&|name| environment(name).and_then(|value| value.into_string().ok()))
                .map(|path| cwd.join(path))
                .ok_or("The provider launch has no effective credential home")?
        } else {
            let variable = super::home_variable(provider)
                .ok_or("This provider has no attested credential-directory scope")?;
            match environment(variable).filter(|value| !value.is_empty()) {
                Some(path) => cwd.join(path),
                None => {
                    let home = environment("HOME")
                        .filter(|value| !value.is_empty())
                        .ok_or("The provider launch has no effective credential home")?;
                    cwd.join(home).join(if provider == Provider::Claude {
                        ".claude"
                    } else {
                        ".codex"
                    })
                }
            }
        };
        let canonical_home = path.canonicalize().map_err(|error| {
            ScopeError::Unavailable(format!(
                "Cannot identify the selected provider home: {error}"
            ))
        })?;
        let metadata = std::fs::metadata(&canonical_home).map_err(|error| {
            ScopeError::Unavailable(format!(
                "Cannot identify the selected provider home: {error}"
            ))
        })?;
        if !metadata.is_dir() {
            return Err("The selected provider home is not a directory".into());
        }
        let mut scope = Self {
            provider,
            canonical_home,
            device: metadata.dev(),
            inode: metadata.ino(),
            registered_id: None,
            purge_ids: Vec::new(),
        };
        if let Some(registry) = registry.filter(|registry| !registry.is_newer()) {
            // Registry input is bounded by its validated 256 KiB document.
            let mut matching: Vec<_> = registry
                .registered()
                .iter()
                .filter(|entry| entry.provider == provider)
                .filter_map(|entry| {
                    let path = entry
                        .linked_home
                        .clone()
                        .or_else(|| homes.map(|homes| homes.path(provider, entry.key)))?;
                    let canonical = path.canonicalize().ok()?;
                    let metadata = std::fs::metadata(&canonical).ok()?;
                    (canonical == scope.canonical_home
                        && metadata.dev() == scope.device
                        && metadata.ino() == scope.inode)
                        .then(|| super::Account::linked(provider, entry.key, path).id())
                })
                .collect();
            matching.sort();
            matching.dedup();
            // Aliases share physical authority. Never arbitrarily name one as
            // the sole registered owner when several IDs resolve to this home.
            if matching.len() == 1 {
                scope.registered_id = matching.first().cloned();
            }
            scope.purge_ids = matching;
        }
        scope.revalidate_for_start()?;
        Ok(scope)
    }

    /// Refuse retained launch use after this pathname was replaced by another home.
    pub fn revalidate(&self) -> Result<(), String> {
        self.revalidate_for_start()
            .map_err(|error| error.to_string())
    }

    pub fn revalidate_for_start(&self) -> Result<(), ScopeError> {
        let metadata = std::fs::metadata(&self.canonical_home).map_err(|error| {
            ScopeError::Unavailable(format!(
                "The captured provider home is unavailable: {error}"
            ))
        })?;
        if metadata.is_dir() && metadata.dev() == self.device && metadata.ino() == self.inode {
            Ok(())
        } else {
            Err("The captured provider home was replaced; its retained launch identity is unavailable".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn antigravity_scope_uses_argv_and_falls_back_only_when_unselected() {
        let root = tempfile::tempdir().unwrap();
        let system = root.path().join(".gemini");
        let selected = root.path().join("selected");
        std::fs::create_dir(&system).unwrap();
        std::fs::create_dir(&selected).unwrap();
        let resolve = |arguments: &[String]| {
            LaunchAccountScope::resolve_with_registry(
                Provider::Antigravity,
                root.path(),
                arguments,
                |name| (name == "HOME").then(|| root.path().as_os_str().to_owned()),
                None,
                None,
            )
        };
        assert_eq!(
            resolve(&[]).unwrap().canonical_home,
            system.canonicalize().unwrap()
        );
        let mut arguments = vec!["acp".into()];
        crate::agent::antigravity::bind_home(&mut arguments, Some(&selected)).unwrap();
        assert_eq!(
            resolve(&arguments).unwrap().canonical_home,
            selected.canonicalize().unwrap()
        );
        std::fs::remove_dir(&selected).unwrap();
        assert!(resolve(&arguments).is_err());
        assert!(resolve(&["--gemini_dir=".into()]).is_err());
    }

    #[test]
    fn scope_io_can_be_repaired_but_a_replaced_home_is_permanent() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let parked = root.path().join("parked");
        std::fs::create_dir(&home).unwrap();
        let resolve = || {
            LaunchAccountScope::resolve_for_start(Provider::Claude, root.path(), &[], |name| {
                (name == "CLAUDE_CONFIG_DIR").then(|| home.clone().into_os_string())
            })
        };
        let original = resolve().unwrap();
        std::fs::rename(&home, &parked).unwrap();
        assert!(matches!(
            original.revalidate_for_start(),
            Err(ScopeError::Unavailable(_))
        ));
        assert!(matches!(resolve(), Err(ScopeError::Unavailable(_))));
        std::fs::rename(&parked, &home).unwrap();
        assert!(original.revalidate_for_start().is_ok());
        assert_eq!(resolve().unwrap(), original);
        std::fs::rename(&home, &parked).unwrap();
        std::fs::create_dir(&home).unwrap();
        assert!(matches!(
            original.revalidate_for_start(),
            Err(ScopeError::Invalid(_))
        ));
        assert!(matches!(
            LaunchAccountScope::resolve_for_start(Provider::Claude, root.path(), &[], |_| None),
            Err(ScopeError::Invalid(_))
        ));
    }

    #[test]
    fn captured_scope_preserves_raw_home_bytes_in_private_census_and_actor_handoff() {
        use std::os::unix::ffi::OsStringExt;
        let scope = LaunchAccountScope {
            provider: Provider::Claude,
            canonical_home: PathBuf::from(OsString::from_vec(b"/fixture/profile-\xff".to_vec())),
            device: 1,
            inode: 2,
            registered_id: None,
            purge_ids: Vec::new(),
        };
        let json = serde_json::to_vec(&scope).unwrap();
        assert_eq!(
            serde_json::from_slice::<LaunchAccountScope>(&json).unwrap(),
            scope
        );
        let binary = postcard::to_allocvec(&scope).unwrap();
        assert_eq!(
            postcard::from_bytes::<LaunchAccountScope>(&binary).unwrap(),
            scope
        );
    }

    #[test]
    fn account_scope_uses_actual_home_aliases_and_refuses_missing_selected_home() {
        let root = tempfile::tempdir().unwrap();
        let actual = root.path().join("selected");
        let alias = root.path().join("alias");
        let system = root.path().join(".claude");
        std::fs::create_dir_all(&actual).unwrap();
        std::fs::create_dir_all(&system).unwrap();
        std::os::unix::fs::symlink(&actual, &alias).unwrap();
        let mut environment = BTreeMap::from([
            ("HOME", root.path().as_os_str().to_owned()),
            ("CLAUDE_CONFIG_DIR", OsString::from("selected")),
            (
                super::super::SELECTION_MARKER,
                OsString::from("CLAUDE_CONFIG_DIR=selected"),
            ),
        ]);
        let resolve = |environment: &BTreeMap<&str, OsString>| {
            LaunchAccountScope::resolve_with_registry(
                Provider::Claude,
                root.path(),
                &[],
                |name| environment.get(name).cloned(),
                None,
                None,
            )
        };
        let selected = resolve(&environment).unwrap();
        assert_eq!(selected.canonical_home, actual.canonicalize().unwrap());
        environment.insert("CLAUDE_CONFIG_DIR", alias.into_os_string());
        assert_eq!(resolve(&environment).unwrap(), selected);
        environment.insert("CLAUDE_CONFIG_DIR", OsString::from("missing-selected"));
        assert!(
            resolve(&environment).is_err(),
            "an unavailable selected home cannot fall back to the available system home"
        );
        environment.remove("CLAUDE_CONFIG_DIR");
        assert_eq!(
            resolve(&environment).unwrap().canonical_home,
            system.canonicalize().unwrap()
        );
        assert!(
            LaunchAccountScope::resolve_with_registry(
                Provider::Omp,
                root.path(),
                &[],
                |_| None,
                None,
                None
            )
            .is_err()
        );
        assert!(
            LaunchAccountScope::resolve_with_registry(
                Provider::Claude,
                Path::new("relative-cwd"),
                &[],
                |name| environment.get(name).cloned(),
                None,
                None
            )
            .is_err()
        );
    }

    #[test]
    fn account_scope_rejects_replacement_and_registry_metadata_cannot_split_aliases() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let mut registry = Registry::default();
        let first = uuid::Uuid::new_v4();
        let register = |key| super::super::registry::Registered {
            key,
            provider: Provider::Codex,
            linked_home: Some(home.clone()),
            label: None,
            email: Some(format!("{key}@fixture.invalid")),
            organization: None,
            added_at: 0,
        };
        registry.register(register(first), &[]).unwrap();
        let resolve = |registry: &Registry| {
            LaunchAccountScope::resolve_with_registry(
                Provider::Codex,
                root.path(),
                &[],
                |name| (name == "CODEX_HOME").then(|| home.as_os_str().to_owned()),
                Some(registry),
                None,
            )
            .unwrap()
        };
        let scope = resolve(&registry);
        assert_eq!(
            scope.registered_id,
            Some(super::super::Account::linked(Provider::Codex, first, home.clone()).id())
        );
        let second = uuid::Uuid::new_v4();
        registry.register(register(second), &[]).unwrap();
        let alias_scope = resolve(&registry);
        assert!(alias_scope.registered_id.is_none());
        let mut expected = [first, second]
            .into_iter()
            .map(|key| super::super::Account::linked(Provider::Codex, key, home.clone()).id())
            .collect::<Vec<_>>();
        expected.sort();
        assert_eq!(alias_scope.purge_ids, expected);
        assert_eq!(scope.purge_ids, [scope.registered_id.clone().unwrap()]);
        let mut legacy = serde_json::to_value(&alias_scope).unwrap();
        legacy.as_object_mut().unwrap().remove("purge_ids");
        assert!(
            serde_json::from_value::<LaunchAccountScope>(legacy)
                .unwrap()
                .purge_ids
                .is_empty()
        );
        assert_eq!(
            (alias_scope.device, alias_scope.inode),
            (scope.device, scope.inode)
        );
        std::fs::rename(&home, root.path().join("old-home")).unwrap();
        std::fs::create_dir(&home).unwrap();
        assert!(scope.revalidate().is_err());
    }
}

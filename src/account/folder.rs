//! Which agent a folder with a login in it belongs to, told by the files it
//! holds. Only their names are looked at: a sign-in file is never opened.

use std::{
    fs,
    path::{Path, PathBuf},
};

use super::{home::Homes, registry::Registry};
use crate::agent::Provider;

/// The most entries of the home folder looked through for logins.
const LOOKED_THROUGH: usize = 4_096;

/// The file `provider`'s CLI keeps its sign-in in, within its home. On macOS
/// Claude Code uses the keychain instead, so it may be missing there.
fn sign_in_file(provider: Provider) -> Option<&'static str> {
    match provider {
        Provider::Claude => Some(".credentials.json"),
        Provider::Codex => Some("auth.json"),
        Provider::Antigravity => Some("antigravity-cli/antigravity-oauth-token"),
        Provider::Omp | Provider::Muse => None,
    }
}

/// Whether `folder` holds a file only `provider`'s CLI makes, or two that
/// together are only its own.
fn belongs_to(folder: &Path, provider: Provider) -> bool {
    let has = |name: &str| folder.join(name).exists();
    let signed_in = sign_in_file(provider).is_some_and(has);
    signed_in
        || match provider {
            Provider::Claude => has("projects") && (has("settings.json") || has("history.jsonl")),
            Provider::Codex => has("sessions") && (has("config.toml") || has("history.jsonl")),
            Provider::Antigravity => has("antigravity-cli"),
            Provider::Omp | Provider::Muse => false,
        }
}

/// The agent whose folder this is, or `None` where its files name none, or
/// more than one.
pub fn provider_of(folder: &Path) -> Option<Provider> {
    let mut owners = super::Account::PROVIDERS
        .into_iter()
        .filter(|provider| belongs_to(folder, *provider));
    owners.next().filter(|_| owners.next().is_none())
}

/// The folders beside the agents' own ones in `user_home` that hold a login
/// no account in `registry` uses, by name.
pub fn unused_logins(
    user_home: &Path,
    registry: &Registry,
    homes: Option<&Homes>,
) -> Vec<(Provider, PathBuf)> {
    let Ok(entries) = fs::read_dir(user_home) else {
        return Vec::new();
    };
    let used: Vec<PathBuf> = registry
        .all_accounts(homes)
        .iter()
        .filter_map(|account| account.resolved_home())
        .filter_map(|home| fs::canonicalize(home).ok())
        .collect();
    let mut found: Vec<(Provider, PathBuf)> = entries
        .take(LOOKED_THROUGH)
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            [".claude", ".codex", ".gemini"]
                .iter()
                .any(|agent| name.starts_with(agent))
        })
        .filter_map(|entry| {
            let path = entry.path();
            let provider = provider_of(&path)?;
            let signed_in = path.join(sign_in_file(provider)?).exists();
            let home = fs::canonicalize(&path).ok()?;
            (signed_in && !used.contains(&home)).then_some((provider, path))
        })
        .collect();
    found.sort_by(|one, other| one.1.cmp(&other.1));
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(root: &Path, name: &str, files: &[&str]) -> PathBuf {
        let folder = root.join(name);
        fs::create_dir_all(&folder).unwrap();
        for file in files {
            let path = folder.join(file);
            if let Some(directory) = file.strip_suffix('/') {
                fs::create_dir_all(folder.join(directory)).unwrap();
            } else {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, "").unwrap();
            }
        }
        folder
    }

    #[test]
    fn a_folder_s_files_say_whose_it_is_or_leave_it_open() {
        let root = tempfile::tempdir().unwrap();
        for (index, (files, provider)) in [
            (&[".credentials.json"][..], Some(Provider::Claude)),
            (&["projects/", "settings.json"], Some(Provider::Claude)),
            (&["auth.json"], Some(Provider::Codex)),
            (&["sessions/", "config.toml"], Some(Provider::Codex)),
            (&["antigravity-cli/"], Some(Provider::Antigravity)),
            // A project's folder, an empty one and one two agents share.
            (&["projects/", "README.md"], None),
            (&["config.toml"], None),
            (&[], None),
            (&["auth.json", ".credentials.json"], None),
        ]
        .into_iter()
        .enumerate()
        {
            let folder = folder(root.path(), &index.to_string(), files);
            assert_eq!(provider_of(&folder), provider, "{files:?}");
        }
        assert_eq!(provider_of(&root.path().join("missing")), None);
    }

    /// A sign-in file nobody may read is found all the same, as it is never
    /// opened.
    #[test]
    fn a_login_is_found_unread_until_an_account_uses_it() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let work = folder(root.path(), ".claude-work", &[".credentials.json"]);
        let second = folder(root.path(), ".codex-2", &["auth.json"]);
        fs::set_permissions(second.join("auth.json"), fs::Permissions::from_mode(0o000)).unwrap();
        folder(
            root.path(),
            ".codex-signed-out",
            &["config.toml", "sessions/"],
        );
        folder(root.path(), "claude-elsewhere", &[".credentials.json"]);
        let mut registry = Registry::default();
        assert_eq!(
            unused_logins(root.path(), &registry, None),
            [
                (Provider::Claude, work.clone()),
                (Provider::Codex, second.clone())
            ]
        );
        registry
            .link(
                Provider::Claude,
                uuid::Uuid::from_u128(1),
                work.canonicalize().unwrap(),
                None,
                None,
                1,
            )
            .unwrap();
        assert_eq!(
            unused_logins(root.path(), &registry, None),
            [(Provider::Codex, second)]
        );
    }
}

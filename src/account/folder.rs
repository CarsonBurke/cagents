//! Which agent keeps its settings and chats in a folder, told by the names of
//! the files its CLI leaves there as it runs. The sign-in itself is the CLI's
//! own business, so its file isn't among them.

use std::{
    fs,
    path::{Path, PathBuf},
};

use super::{home::Homes, registry::Registry};
use crate::agent::Provider;

/// The most entries of the home folder looked through for agents' folders.
const LOOKED_THROUGH: usize = 4_096;

/// Whether `folder` holds what only `provider`'s CLI leaves there.
fn belongs_to(folder: &Path, provider: Provider) -> bool {
    let has = |name: &str| folder.join(name).exists();
    match provider {
        // Beside `.claude`, `.claude.json` is that folder's, and this is a
        // person's home.
        Provider::Claude => {
            has(".claude.json") && !has(".claude")
                || has("projects") && (has("settings.json") || has("history.jsonl"))
        }
        // Claude Code keeps `sessions` and `history.jsonl` as well.
        Provider::Codex => {
            has("sessions")
                && (has("config.toml")
                    || has("history.jsonl") && !has("projects") && !has(".claude.json"))
        }
        Provider::Antigravity => has("antigravity-cli"),
        Provider::Omp | Provider::Muse | Provider::OpenCode | Provider::Vibe => false,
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

/// The folders beside the agents' own ones in `user_home` that an agent has
/// run in and no account in `registry` uses, by name. Whether one is still
/// signed in shows once it is added.
pub fn unused_folders(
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
            let home = fs::canonicalize(&path).ok()?;
            (!used.contains(&home)).then_some((provider, path))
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

    /// What the folder of an agent used for a while holds, besides its
    /// sign-in.
    const CLAUDE: &[&str] = &[
        ".claude.json",
        "file-history/",
        "history.jsonl",
        "plugins/",
        "projects/",
        "sessions/",
        "settings.json",
        "shell-snapshots/",
        "todos/",
    ];
    const CODEX: &[&str] = &[
        "archived_sessions/",
        "config.toml",
        "history.jsonl",
        "installation_id",
        "log/",
        "sessions/",
        "shell_snapshots/",
        "version.json",
    ];

    #[test]
    fn a_folder_s_files_say_whose_it_is_or_leave_it_open() {
        let root = tempfile::tempdir().unwrap();
        for (index, (files, provider)) in [
            (CLAUDE, Some(Provider::Claude)),
            (CODEX, Some(Provider::Codex)),
            // Signed in and never used.
            (&[".claude.json"], Some(Provider::Claude)),
            (&["projects/", "settings.json"], Some(Provider::Claude)),
            (
                &["projects/", "sessions/", "history.jsonl"],
                Some(Provider::Claude),
            ),
            (
                &[".claude.json", "sessions/", "history.jsonl"],
                Some(Provider::Claude),
            ),
            (&["sessions/", "config.toml"], Some(Provider::Codex)),
            (&["sessions/", "history.jsonl"], Some(Provider::Codex)),
            (&["antigravity-cli/"], Some(Provider::Antigravity)),
            // A project's folder, a person's home, an empty folder and one two
            // agents share.
            (&["projects/", "README.md"], None),
            (&[".claude.json", ".claude/", "projects/"], None),
            (&["config.toml"], None),
            (&[], None),
            (
                &["projects/", "settings.json", "sessions/", "config.toml"],
                None,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let folder = folder(root.path(), &index.to_string(), files);
            assert_eq!(provider_of(&folder), provider, "{files:?}");
        }
        assert_eq!(provider_of(&root.path().join("missing")), None);
    }

    #[test]
    fn a_folder_an_agent_ran_in_is_found_until_an_account_uses_it() {
        let root = tempfile::tempdir().unwrap();
        let work = folder(root.path(), ".claude-work", CLAUDE);
        let second = folder(root.path(), ".codex-2", CODEX);
        folder(root.path(), ".codex-empty", &["config.toml"]);
        folder(root.path(), "claude-elsewhere", CLAUDE);
        let mut registry = Registry::default();
        assert_eq!(
            unused_folders(root.path(), &registry, None),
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
            unused_folders(root.path(), &registry, None),
            [(Provider::Codex, second)]
        );
    }
}

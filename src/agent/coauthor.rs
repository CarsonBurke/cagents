//! Crediting cagents as co-author of the commits its agents make, when the
//! person opts in with the `credit_cagents_in_commits` setting.
//!
//! An agent's environment registers a Git `commit-msg` hook through Git's
//! environment configuration (`GIT_CONFIG_COUNT`, `GIT_CONFIG_KEY_n`,
//! `GIT_CONFIG_VALUE_n`). Configured hooks run alongside a repository's own
//! hooks rather than replacing them, as `core.hooksPath` would, and Git
//! before 2.54 ignores the keys. Launching costs nothing; each commit runs
//! one `git interpret-trailers`.
//!
//! `commit-msg` runs for `git commit` (with `-m`, `--amend`, `-F` or an
//! editor) and for the merge commits `git merge` and `git pull` make, but not
//! for the commits a rebase or cherry-pick replays, so the person's own
//! commits keep their messages. `--no-verify` skips it, as it does every
//! `commit-msg` hook.
use std::ffi::{OsStr, OsString};

/// The setting, in this computer's settings file, that turns the credit on.
/// The daemon that runs an agent reads its own computer's file.
pub const SETTING: &str = "credit_cagents_in_commits";

/// The trailer every credited commit carries.
//
// TODO(#7185): use the "cagents" GitHub App's bot noreply address,
// `<BOT_USER_ID>+cagents[bot]@users.noreply.github.com`, once the App exists.
// Until then this id-less form names only that App's bot, never the unrelated
// `cagents` user account.
pub const TRAILER: &str = "Co-authored-by: cagents <cagents[bot]@users.noreply.github.com>";

/// The hook's name in Git's configuration. Every key cagents adds starts with
/// [`KEY_PREFIX`].
const KEY_PREFIX: &str = "hook.cagents-coauthor.";

/// Git runs a configured hook's command as a shell one-liner with the hook's
/// arguments appended, so the body sits in a function that receives them. A
/// message with nothing but comments is left empty, so that Git still aborts
/// the commit instead of making one from the trailer alone.
fn hook_command() -> String {
    format!(
        "cagents_coauthor() {{ \
         test -n \"$(git stripspace --strip-comments < \"$1\")\" || exit 0; \
         exec git interpret-trailers --in-place --if-exists addIfDifferent \
         --trailer '{TRAILER}' \"$1\"; \
         }}; cagents_coauthor"
    )
}

/// Whether the settings file of the computer this process runs on asks for
/// the credit. A file that cannot be read leaves it off.
pub fn enabled() -> bool {
    let Some(path) = crate::instance::settings_path() else {
        return false;
    };
    crate::settings::boolean_preference(&path, SETTING, false).unwrap_or_else(|error| {
        tracing::warn!(%error, "agents' commits do not credit cagents");
        false
    })
}

/// One change to a process environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Set(String, OsString),
    Remove(String),
}

/// The changes that make an environment, read through `get`, register the
/// hook exactly once when `credit` is true, and not at all when it is false.
/// Every other environment configuration entry keeps its order. An
/// environment whose existing entries Git itself would refuse is left as it
/// is.
pub fn environment_changes(credit: bool, get: impl Fn(&str) -> Option<OsString>) -> Vec<Change> {
    const COUNT: &str = "GIT_CONFIG_COUNT";
    let key = |index: usize| format!("GIT_CONFIG_KEY_{index}");
    let value = |index: usize| format!("GIT_CONFIG_VALUE_{index}");

    let count = match get(COUNT) {
        None => 0,
        Some(count) => match count.to_str().and_then(|count| count.parse::<usize>().ok()) {
            Some(count) => count,
            None => return Vec::new(),
        },
    };
    let Some(existing) = (0..count)
        .map(|index| Some((get(&key(index))?, get(&value(index))?)))
        .collect::<Option<Vec<_>>>()
    else {
        return Vec::new();
    };
    let ours = |name: &OsStr| name.as_encoded_bytes().starts_with(KEY_PREFIX.as_bytes());
    let mut entries: Vec<_> = existing
        .iter()
        .filter(|(name, _)| !ours(name))
        .cloned()
        .collect();
    if credit {
        entries.push((
            OsString::from(format!("{KEY_PREFIX}event")),
            OsString::from("commit-msg"),
        ));
        entries.push((
            OsString::from(format!("{KEY_PREFIX}command")),
            OsString::from(hook_command()),
        ));
    }
    // Git reads the count as a signed int.
    if entries == existing || entries.len() > i32::MAX as usize {
        return Vec::new();
    }

    let first_change = entries
        .iter()
        .zip(&existing)
        .take_while(|(entry, old)| entry == old)
        .count();
    let mut changes = Vec::new();
    for (index, (name, setting)) in entries.iter().enumerate().skip(first_change) {
        changes.push(Change::Set(key(index), name.clone()));
        changes.push(Change::Set(value(index), setting.clone()));
    }
    for index in entries.len()..count {
        changes.push(Change::Remove(key(index)));
        changes.push(Change::Remove(value(index)));
    }
    changes.push(if entries.is_empty() {
        Change::Remove(COUNT.into())
    } else {
        Change::Set(COUNT.into(), entries.len().to_string().into())
    });
    changes
}

/// [`environment_changes`] applied to an environment held as a string map.
pub fn apply_to_map(credit: bool, environment: &mut std::collections::BTreeMap<String, String>) {
    for change in environment_changes(credit, |name| environment.get(name).map(Into::into)) {
        match change {
            Change::Set(name, value) => {
                // A string map can only have produced string entries, and
                // the ones added here are ASCII.
                if let Ok(value) = value.into_string() {
                    environment.insert(name, value);
                }
            }
            Change::Remove(name) => {
                environment.remove(&name);
            }
        }
    }
}

#[cfg(test)]
mod tests;

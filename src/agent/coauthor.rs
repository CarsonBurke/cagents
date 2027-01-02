//! Crediting cagents as co-author of the commits its agents make, when the
//! person opts in with the `credit_cagents_in_commits` setting.
//!
//! An agent's environment registers a Git `commit-msg` hook in
//! `GIT_CONFIG_PARAMETERS`, the command-line configuration that `git -c`
//! extends and every Git the agent runs inherits. Configured hooks run
//! alongside a repository's own hooks rather than replacing them, as
//! `core.hooksPath` would, and Git before 2.54 ignores them. Launching costs
//! nothing; a commit runs three small Git commands.
//!
//! `commit-msg` runs for `git commit` (with `-m`, `-F`, `--amend` or an
//! editor), for a rebase's `reword` or `edit`, and for the merge commits
//! `git merge` and `git pull` make. It does not run for commits a rebase,
//! cherry-pick or revert replays without rewording, so the person's own
//! commits keep their messages, and `--no-verify` skips it.
//!
//! A single variable without `KEY` in its name also survives providers that
//! filter what looks like a secret out of their shell's environment, which
//! would separate `GIT_CONFIG_KEY_n` from its `GIT_CONFIG_COUNT` and break
//! every Git command.
use std::ffi::{OsStr, OsString};

/// The setting, in this computer's settings file, that turns the credit on.
/// The daemon that runs an agent reads its own computer's file.
pub const SETTING: &str = "credit_cagents_in_commits";

/// The trailer every credited commit carries. It names the `cagents-bot`
/// GitHub user by its id-based noreply address, which GitHub links to that
/// account's avatar and profile whatever its email becomes. It must stay free
/// of `"`, `$`, `` ` `` and `\`, which the hook's shell would interpret.
pub const TRAILER: &str =
    "Co-authored-by: cagents <366202611+cagents-bot@users.noreply.github.com>";

/// The variable that carries the hook.
pub const ENVIRONMENT: &str = "GIT_CONFIG_PARAMETERS";

/// The hook's name in Git's configuration. Every entry cagents adds names a
/// key that starts with this.
const KEY_PREFIX: &str = "hook.cagents-coauthor.";

/// Git runs a configured hook's command as a shell one-liner with the hook's
/// arguments appended, so the body sits in a function that receives them.
///
/// Git aborts a commit whose message is empty, or is the unedited
/// `commit.template`. The hook leaves either alone so that it still does,
/// rather than making a commit from the trailer and the template alone. (A
/// template named with `--template` instead is not recognized.)
fn hook_command() -> String {
    format!(
        "cagents_coauthor() {{ \
         message=$(git stripspace --strip-comments < \"$1\"); \
         test -n \"$message\" || exit 0; \
         template=$(git config --path commit.template) \
         && test \"$(git stripspace --strip-comments 2>/dev/null < \"$template\")\" = \"$message\" \
         && exit 0; \
         exec git interpret-trailers --in-place --if-exists addIfDifferent \
         --trailer \"{TRAILER}\" \"$1\"; \
         }}; cagents_coauthor"
    )
}

/// The entries that register the hook, each quoted as Git quotes one entry
/// of `GIT_CONFIG_PARAMETERS`. The `'key=value'` form is the one every Git
/// since 1.7 reads.
fn hook_entries() -> [String; 2] {
    [
        quote(&format!("{KEY_PREFIX}event=commit-msg")),
        quote(&format!("{KEY_PREFIX}command={}", hook_command())),
    ]
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// The entries of a `GIT_CONFIG_PARAMETERS` value as written, or `None` when
/// it does not split into whole shell-quoted words.
fn entries(value: &[u8]) -> Option<Vec<&[u8]>> {
    let mut entries = Vec::new();
    let mut position = 0;
    while position < value.len() {
        if value[position].is_ascii_whitespace() {
            position += 1;
            continue;
        }
        let start = position;
        let mut quoted = false;
        while position < value.len() && (quoted || !value[position].is_ascii_whitespace()) {
            match value[position] {
                b'\'' => quoted = !quoted,
                b'\\' if !quoted => position += 1,
                _ => {}
            }
            position += 1;
        }
        if quoted || position > value.len() {
            return None;
        }
        entries.push(&value[start..position]);
    }
    Some(entries)
}

/// One change to the [`ENVIRONMENT`] variable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Set(OsString),
    Remove,
}

/// How to change [`ENVIRONMENT`], currently `current`, so that it registers
/// the hook exactly once when `credit` is true and not at all when it is
/// false, keeping every other entry in its order. `None` when it already
/// does, or when its value does not split into shell-quoted words, which Git
/// refuses as well.
pub fn change(credit: bool, current: Option<&OsStr>) -> Option<Change> {
    let existing = match current {
        Some(current) => entries(current.as_encoded_bytes())?,
        None => Vec::new(),
    };
    let ours = format!("'{KEY_PREFIX}");
    let hook = hook_entries();
    let mut wanted: Vec<&[u8]> = existing
        .iter()
        .copied()
        .filter(|entry| !entry.starts_with(ours.as_bytes()))
        .collect();
    if credit {
        wanted.extend(hook.iter().map(|entry| entry.as_bytes()));
    }
    if wanted == existing {
        return None;
    }
    if wanted.is_empty() {
        return Some(Change::Remove);
    }
    use std::os::unix::ffi::OsStringExt;
    Some(Change::Set(OsString::from_vec(wanted.join(&b' '))))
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

/// The first Git that runs the hook.
pub const GIT: (u32, u32) = (2, 54);

/// The version of this computer's Git, such as `2.43`, when it is older than
/// [`GIT`] and the credit does nothing. `None` for one that runs the hook,
/// and where there is no telling. It asks the Git an agent finds, on the
/// login shell's `PATH`, so call it only on a thread of its own or in
/// `spawn_blocking`, as [`ask_shell`](crate::account::probe::ask_shell).
#[cfg(any(feature = "ui", feature = "host"))]
pub fn outdated_git() -> Option<String> {
    use crate::{account::probe, process};
    probe::ask_shell();
    let git = probe::find_executable("git", probe::current_search_path().as_deref())?;
    let output = process::SystemProcessExecutor
        .execute_here(
            &process::CommandSpec::new(git)
                .arg("--version")
                .timeout(std::time::Duration::from_secs(5)),
        )
        .ok()?;
    let (major, minor) = git_version(&String::from_utf8_lossy(&output.stdout))?;
    ((major, minor) < GIT).then(|| format!("{major}.{minor}"))
}

/// The major and minor version in what `git --version` prints, which Apple's
/// Git follows with its own.
#[cfg(any(test, feature = "ui", feature = "host"))]
fn git_version(printed: &str) -> Option<(u32, u32)> {
    let mut parts = printed.trim().strip_prefix("git version ")?.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts
        .next()?
        .split(|character: char| !character.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    Some((major, minor))
}

/// [`change`] applied to an environment held as a string map.
pub fn apply_to_map(credit: bool, environment: &mut std::collections::BTreeMap<String, String>) {
    match change(credit, environment.get(ENVIRONMENT).map(OsStr::new)) {
        // A string map holds UTF-8, and the hook's entries are UTF-8.
        Some(Change::Set(value)) => {
            if let Ok(value) = value.into_string() {
                environment.insert(ENVIRONMENT.into(), value);
            }
        }
        Some(Change::Remove) => {
            environment.remove(ENVIRONMENT);
        }
        None => {}
    }
}

/// `value` of [`ENVIRONMENT`] without the hook, or `None` when nothing else
/// remains.
pub fn without_hook(value: &str) -> Option<std::borrow::Cow<'_, str>> {
    match change(false, Some(OsStr::new(value))) {
        None => Some(value.into()),
        Some(Change::Remove) => None,
        Some(Change::Set(rest)) => rest.into_string().ok().map(Into::into),
    }
}

#[cfg(test)]
mod tests;

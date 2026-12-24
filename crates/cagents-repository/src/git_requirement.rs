//! The Git cagents needs, and what to say to a person whose computer has
//! none or an older one.

use std::{path::Path, process::Command, process::Stdio};

/// `git worktree list -z`, which every project is read with, needs it.
pub const MINIMUM_GIT: (u32, u32) = (2, 36);

/// The status every Git command exits with when it doesn't know an option.
const USAGE_EXIT: i32 = 129;

/// Whether `version`, as `git version` prints it, is `minimum` or newer.
pub fn at_least(version: &str, minimum: (u32, u32)) -> bool {
    let mut numbers = number(version)
        .split(|character: char| !character.is_ascii_digit())
        .map(str::parse::<u32>);
    match (numbers.next(), numbers.next()) {
        (Some(Ok(major)), Some(Ok(minor))) => (major, minor) >= minimum,
        _ => false,
    }
}

/// `2.39.5` of `git version 2.39.5 (Apple Git-154)`.
fn number(version: &str) -> &str {
    let version = version.strip_prefix("git version ").unwrap_or(version);
    version.split_whitespace().next().unwrap_or(version)
}

/// Says that this computer has no Git, and how to get it.
pub fn missing() -> &'static str {
    if cfg!(target_os = "macos") {
        "Git isn't installed. Run xcode-select --install in a terminal, then try again."
    } else {
        "Git isn't installed. Install it with your system's package manager, then try again."
    }
}

/// Says that `version` is too old for cagents.
pub fn too_old(version: &str) -> String {
    let (major, minor) = MINIMUM_GIT;
    // A supported distribution's own packages can stop below the minimum.
    let how = if cfg!(target_os = "macos") {
        "Update Git"
    } else {
        "Get a newer one from https://git-scm.com/install/linux"
    };
    format!(
        "Git {} is too old. cagents needs {major}.{minor} or newer. {how}, then try again.",
        number(version)
    )
}

/// Whether what `git` printed comes from the stand-in macOS keeps at
/// `/usr/bin/git` until its developer tools are installed.
pub fn is_macos_stand_in(stderr: &str) -> bool {
    stderr.starts_with("xcode-select:") || stderr.starts_with("xcrun:")
}

/// What `git` answers to `git version`, if that is older than cagents needs.
pub fn outdated(git: &Path) -> Option<String> {
    let output = Command::new(git)
        .arg("version")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let version = String::from_utf8(output.stdout).ok()?;
    let version = version.trim();
    (version.starts_with("git version ") && !at_least(version, MINIMUM_GIT))
        .then(|| version.to_owned())
}

/// Why `git` refused an option it doesn't know, where its age explains that.
/// Asks only after such a refusal, so a command that works costs nothing.
pub fn explains(git: &Path, exit_code: Option<i32>) -> Option<String> {
    (exit_code == Some(USAGE_EXIT))
        .then(|| outdated(git))
        .flatten()
        .map(|version| too_old(&version))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_number_whatever_the_builder_adds() {
        let enough = |version| at_least(version, MINIMUM_GIT);
        assert!(enough("git version 2.36.0"));
        assert!(enough("git version 2.39.5 (Apple Git-154)"));
        assert!(enough("git version 3.0.1.windows.1"));
        assert!(!enough("git version 2.35.9"));
        assert!(!enough("not git"));
        assert!(too_old("git version 2.34.1 (Apple Git-1)").starts_with("Git 2.34.1 is too old."));
    }
}

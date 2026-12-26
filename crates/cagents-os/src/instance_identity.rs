//! Which installation this process belongs to: production, the shared
//! development instance or a named one, and the directories that name it.

use directories::ProjectDirs;
use std::{
    env,
    path::{Path, PathBuf},
    sync::OnceLock,
};

// Source-tree debug builds are development instances by default. The explicit
// feature keeps the same isolation available to optimized development builds.
pub const IS_DEVELOPMENT: bool = cfg!(any(debug_assertions, feature = "development"));

pub const NAME: &str = if IS_DEVELOPMENT {
    "development"
} else {
    "production"
};

pub const APPLICATION_NAME: &str = if IS_DEVELOPMENT {
    "cagents (Development)"
} else {
    "cagents"
};

pub const STORAGE_NAME: &str = if IS_DEVELOPMENT {
    "cagents-development"
} else {
    "cagents"
};

pub const RUNTIME_SUBDIRECTORY: &str = if IS_DEVELOPMENT {
    "cagents-development"
} else {
    "cagents"
};

/// Selects one of several side-by-side development instances, each with its
/// own storage and daemon. `scripts/run-development --instance` sets it; a
/// production build ignores it.
pub const DEVELOPMENT_INSTANCE_ENV: &str = "CAGENTS_DEVELOPMENT_INSTANCE";
const DEVELOPMENT_INSTANCE_MAX: usize = 24;

fn development_instance_name(value: Option<&std::ffi::OsStr>) -> Result<Option<String>, String> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    match value.to_str() {
        Some(name)
            if name.len() <= DEVELOPMENT_INSTANCE_MAX
                && name.starts_with(|c: char| c.is_ascii_alphanumeric())
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') =>
        {
            Ok(Some(name.to_owned()))
        }
        _ => Err(format!(
            "{DEVELOPMENT_INSTANCE_ENV} must be 1-{DEVELOPMENT_INSTANCE_MAX} ASCII letters, \
             digits or hyphens, starting with a letter or digit"
        )),
    }
}

/// The directory name under the data, config, state and runtime roots that
/// holds this instance's files: `STORAGE_NAME` / `RUNTIME_SUBDIRECTORY`, with a
/// development instance's name appended. An invalid name stops the process
/// rather than falling back to the shared development state.
fn namespace() -> &'static str {
    static NAMESPACE: OnceLock<String> = OnceLock::new();
    NAMESPACE.get_or_init(|| {
        if !IS_DEVELOPMENT {
            return STORAGE_NAME.to_owned();
        }
        match development_instance_name(env::var_os(DEVELOPMENT_INSTANCE_ENV).as_deref()) {
            Ok(Some(name)) => format!("{STORAGE_NAME}-{name}"),
            Ok(None) => STORAGE_NAME.to_owned(),
            Err(message) => panic!("{message}"),
        }
    })
}

/// The development instance this process belongs to. Agents and terminals it
/// starts keep it, so a `cagents` they run reaches this instance's daemon
/// rather than starting a shared one.
pub fn development_instance() -> Option<&'static str> {
    instance_in(namespace())
}

fn instance_in(namespace: &str) -> Option<&str> {
    namespace.strip_prefix(STORAGE_NAME)?.strip_prefix('-')
}

/// Names this instance's data, configuration and state directories.
pub fn storage_name() -> &'static str {
    namespace()
}

/// Names this instance's directory under `XDG_RUNTIME_DIR`, which holds the
/// daemon socket and its lock.
pub fn runtime_subdirectory() -> &'static str {
    match kept_to() {
        Some(_) => COPIED_RUNTIME,
        None => namespace(),
    }
}

/// The daemon's runtime lock under the session runtime directory `runtime`.
/// The daemon takes it and records it in its saved-data claim; a window asking
/// whether a daemon elsewhere serves this data must name the same file, or it
/// mistakes this session's daemon for another session's.
pub fn daemon_lock_in(runtime: &Path) -> PathBuf {
    runtime.join(runtime_subdirectory()).join("cagentsd.lock")
}

pub fn project_dirs() -> Option<ProjectDirs> {
    match kept_to() {
        // Joined to each of the person's directories, an absolute path
        // replaces it.
        Some(directory) => ProjectDirs::from_path(directory.join(COPIED_DATA)),
        None => ProjectDirs::from("dev", "cagents", storage_name()),
    }
}

/// Where a service that is tried on copies finds them, and its runtime
/// directory, in the directory that it [keeps to](keep_to).
pub const COPIED_DATA: &str = "data";
const COPIED_RUNTIME: &str = "run";

static KEPT_TO: OnceLock<PathBuf> = OnceLock::new();

/// Has this process use `directory`, which is absolute, in place of every
/// directory of the person's that this installation keeps something in: its
/// saved data, settings and caches, and its runtime directory. Call it before
/// anything asks for one of them.
pub fn keep_to(directory: &Path) -> std::io::Result<()> {
    KEPT_TO
        .set(directory.to_owned())
        .map_err(|_| std::io::Error::other("this process already keeps to a directory"))
}

/// The directory that this process [keeps to](keep_to), if it does.
pub fn kept_to() -> Option<&'static Path> {
    KEPT_TO.get().map(PathBuf::as_path)
}

/// This instance's settings file, which the UI owns and the CLI only reads.
pub fn settings_path() -> Option<PathBuf> {
    project_dirs().map(|dirs| dirs.config_dir().join("settings.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_namespace_names_its_development_instance() {
        assert_eq!(instance_in(STORAGE_NAME), None);
        assert_eq!(
            instance_in(&format!("{STORAGE_NAME}-pr2064")),
            Some("pr2064")
        );
    }

    #[test]
    fn development_instance_names_are_short_path_safe_words() {
        use std::ffi::OsStr;
        assert_eq!(development_instance_name(None), Ok(None));
        assert_eq!(development_instance_name(Some(OsStr::new(""))), Ok(None));
        for name in ["pr2064", "a", "Steward-3", "x23456789012345678901234"] {
            assert_eq!(
                development_instance_name(Some(OsStr::new(name))),
                Ok(Some(name.to_owned()))
            );
        }
        for name in [
            "-leading",
            "has space",
            "../escape",
            "dot.name",
            "under_score",
            "x234567890123456789012345",
            "é",
        ] {
            assert!(
                development_instance_name(Some(OsStr::new(name))).is_err(),
                "{name}"
            );
        }
    }
}

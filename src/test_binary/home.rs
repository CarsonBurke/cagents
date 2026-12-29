//! A home of its own for each library test process.
//!
//! A test that doesn't isolate itself would otherwise read the accounts, usage
//! and settings of whoever runs it, and find and start the provider CLIs they
//! are signed in to: it would pass or fail by what the computer has, and could
//! spend a person's usage.

use super::is_reexecution;
use crate::{
    account::credential_overrides,
    agent::Provider,
    test_fixture::{account_home, isolated_case::OUTSIDE_HOME, tempdir_with_prefix},
};
use std::{
    env,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    sync::OnceLock,
};

/// The home made for this process, and the process, as a fork shares both.
static OWN: OnceLock<(u32, PathBuf)> = OnceLock::new();

/// Moves this process, and what it starts, out of the home of the person who
/// runs it. A child that a fixture gave a home keeps that one.
///
/// Call it while this is the only thread, as it changes the environment.
pub(super) fn leave() {
    if is_reexecution() {
        return;
    }
    // Without HOME, the account's is where everything falls back to.
    // SAFETY: getuid has no arguments or preconditions.
    let account = account_home(unsafe { libc::getuid() });
    if let (Some(home), Ok(account)) = (env::var_os("HOME"), &account)
        && !same_directory(Path::new(&home), account)
    {
        return;
    }
    let home = match tempdir_with_prefix("cagents-test-home-") {
        Ok(directory) => directory.keep(),
        Err(error) => {
            // Going on would run the tests in the person's home.
            eprintln!("error: cannot make a home for this test process: {error}");
            std::process::exit(2);
        }
    };
    let path = env::var_os("PATH").map(|path| without_providers(&path));
    // SAFETY: this runs before `main`, while the process has one thread.
    unsafe {
        env::set_var("HOME", &home);
        for variable in OUTSIDE_HOME.into_iter().chain(["XDG_DATA_HOME"]) {
            env::remove_var(variable);
        }
        for provider in Provider::ALL {
            for variable in credential_overrides(provider) {
                env::remove_var(variable);
            }
        }
        if let Some(path) = path {
            env::set_var("PATH", path);
        }
        if OWN.set((std::process::id(), home)).is_ok() {
            libc::atexit(remove);
        }
    }
}

extern "C" fn remove() {
    if let Some((process, home)) = OWN.get()
        && *process == std::process::id()
    {
        let _ = std::fs::remove_dir_all(home);
    }
}

fn same_directory(one: &Path, other: &Path) -> bool {
    let resolved = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_owned());
    resolved(one) == resolved(other)
}

/// `path` without the directories that hold a provider's CLI. Those with the
/// system's own programs stay, since tests run them: a CLI there finds no
/// sign-in in the home it is given.
fn without_providers(path: &OsStr) -> OsString {
    let kept = env::split_paths(path).filter(|directory| {
        directory.join("sh").exists()
            || !Provider::ALL
                .into_iter()
                .flat_map(Provider::programs)
                .any(|program| directory.join(program).exists())
    });
    env::join_paths(kept).expect("the directories came from a search path")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_process_has_no_part_of_the_persons_home() {
        let home = PathBuf::from(env::var_os("HOME").unwrap());
        // SAFETY: getuid has no arguments or preconditions.
        let account = account_home(unsafe { libc::getuid() }).unwrap();
        assert!(!same_directory(&home, &account));
        for provider in Provider::ALL {
            for variable in credential_overrides(provider) {
                assert_eq!(env::var_os(variable), None, "{variable}");
            }
            if let Some(kept) = crate::account::Account::system(provider).resolved_home() {
                assert!(!kept.starts_with(&account), "{}", kept.display());
            }
        }
        let own = crate::instance::project_dirs().unwrap();
        assert!(!own.config_dir().starts_with(&account));
        assert!(!own.cache_dir().starts_with(&account));
    }

    #[test]
    fn a_search_path_loses_only_the_directories_that_hold_a_provider() {
        let root = crate::test_fixture::tempdir().unwrap();
        let directory = |name: &str, programs: &[&str]| {
            let directory = root.path().join(name);
            std::fs::create_dir(&directory).unwrap();
            for program in programs {
                std::fs::write(directory.join(program), "").unwrap();
            }
            directory
        };
        let own = directory("own", &["claude", "uv"]);
        let other = directory("other", &["codex"]);
        let tools = directory("tools", &["git"]);
        let system = directory("system", &["sh", "claude"]);
        let path = env::join_paths([&own, &tools, &other, &system]).unwrap();
        assert_eq!(
            without_providers(&path),
            env::join_paths([&tools, &system]).unwrap()
        );
    }
}

//! A home of its own for each library test process.
//!
//! A test that doesn't isolate itself would otherwise read the accounts, usage
//! and settings of whoever runs it, and find and start the provider CLIs they
//! are signed in to: it would pass or fail by what the computer has, and could
//! spend a person's usage.

use super::{is_fixture_child, is_reexecution};
use crate::{
    account::credential_overrides,
    agent::Provider,
    test_fixture::{account_home, isolated_case::OUTSIDE_HOME, tempdir_with_prefix},
};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt, symlink},
    },
    path::{Path, PathBuf},
    sync::OnceLock,
};

const PREFIX: &str = "cagents-test-home-";

/// Marks a directory as such a home. It holds the directory's name, so a copy
/// that a person saved doesn't count, and is locked while the home is in use.
const MARK: &str = ".cagents-test-home";

/// Holds the directories of links that stand in for some of `PATH`.
const LINKS: &str = ".cagents-test-path";

struct Home {
    /// The process it was made for, as a fork shares the rest.
    process: u32,
    path: PathBuf,
    /// Locked for as long as the process lives.
    _mark: File,
}

static OWN: OnceLock<Home> = OnceLock::new();

/// Moves this process, and what it starts, out of the home of the person who
/// runs it. A child that a fixture gave a home keeps that one.
///
/// Call it while this is the only thread, as it changes the environment.
pub(super) fn leave() {
    if is_reexecution() {
        return;
    }
    // Without HOME, the account's is where everything falls back to, and an
    // empty one names no other.
    if env::var_os("HOME").is_some_and(|home| home.is_empty()) {
        // SAFETY: this runs before `main`, while the process has one thread.
        unsafe { env::remove_var("HOME") };
    }
    // SAFETY: getuid has no arguments or preconditions.
    let account = account_home(unsafe { libc::getuid() });
    if let (Some(home), Ok(account)) = (env::var_os("HOME"), &account)
        && !same_directory(Path::new(&home), account)
    {
        if !is_fixture_child() {
            eprintln!(
                "warning: HOME is {}, not this account's home, so tests use it as it is, with any accounts there and the provider CLIs on PATH",
                Path::new(&home).display()
            );
        }
        return;
    }
    let (home, path) = match make() {
        Ok(made) => made,
        Err(error) => {
            // Going on would run the tests in the person's home.
            eprintln!("error: cannot make a home for this test process: {error}");
            std::process::exit(2);
        }
    };
    // SAFETY: this runs before `main`, while the process has one thread.
    unsafe {
        env::set_var("HOME", &home.path);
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
        if OWN.set(home).is_ok() {
            libc::atexit(remove);
        }
    }
}

extern "C" fn remove() {
    if let Some(home) = OWN.get()
        && home.process == std::process::id()
    {
        let _ = fs::remove_dir_all(&home.path);
    }
}

/// A home, and the `PATH` to use with it.
fn make() -> io::Result<(Home, Option<OsString>)> {
    let directory = tempdir_with_prefix(PREFIX)?;
    if let Some(parent) = directory.path().parent() {
        remove_abandoned(parent);
    }
    let mark = mark(directory.path())?;
    let path = env::var_os("PATH")
        .map(|path| without_providers(&path, &directory.path().join(LINKS)))
        .transpose()?;
    let home = Home {
        process: std::process::id(),
        path: directory.keep(),
        _mark: mark,
    };
    Ok((home, path))
}

/// Marks `home`, which stays in use until the file returned is closed.
fn mark(home: &Path) -> io::Result<File> {
    let name = home
        .file_name()
        .ok_or_else(|| io::Error::other("the home has no name"))?;
    let mut mark = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(home.join(MARK))?;
    // Until it has the name, the mark counts for nothing, so another process
    // can't take the home for an abandoned one before this lock.
    mark.lock()?;
    mark.write_all(name.as_bytes())?;
    Ok(mark)
}

/// Removes the homes in `parent` whose process ended without doing so, as one
/// that is killed or aborts does. One that can't be removed stays.
fn remove_abandoned(parent: &Path) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().as_bytes().starts_with(PREFIX.as_bytes())
            // Held while removing, so only one process removes it.
            && let Some(_mark) = abandoned(&entry.path())
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// The mark of `home`, now locked here, if it is a home that no process uses.
fn abandoned(home: &Path) -> Option<File> {
    // SAFETY: geteuid has no arguments or preconditions.
    let owner = unsafe { libc::geteuid() };
    let directory = fs::symlink_metadata(home).ok()?;
    if !directory.is_dir() || directory.uid() != owner {
        return None;
    }
    let mark = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(home.join(MARK))
        .ok()?;
    let metadata = mark.metadata().ok()?;
    let name = home.file_name()?.as_bytes();
    if !metadata.is_file() || metadata.uid() != owner {
        return None;
    }
    mark.try_lock().ok()?;
    let mut marked = Vec::new();
    (&mark)
        .take(name.len() as u64 + 1)
        .read_to_end(&mut marked)
        .ok()?;
    (marked == name).then_some(mark)
}

fn same_directory(one: &Path, other: &Path) -> bool {
    let resolved = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_owned());
    resolved(one) == resolved(other)
}

/// `path` without the providers' CLIs. A directory that holds one is replaced
/// by a directory in `links` that links to the rest of what it holds, as tests
/// may need that too. One with the system's own programs stays: a CLI there
/// finds no sign-in in the home it is given.
fn without_providers(path: &OsStr, links: &Path) -> io::Result<OsString> {
    let provider = |name: &OsStr| {
        Provider::ALL
            .into_iter()
            .flat_map(Provider::programs)
            .any(|program| name == program)
    };
    let mut kept = Vec::new();
    for (index, directory) in env::split_paths(path).enumerate() {
        if directory.join("sh").exists()
            || !Provider::ALL
                .into_iter()
                .flat_map(Provider::programs)
                .any(|program| directory.join(program).exists())
        {
            kept.push(directory);
            continue;
        }
        // One that can't be listed is left out: it holds a provider's CLI.
        let Ok(entries) = std::path::absolute(&directory).and_then(fs::read_dir) else {
            continue;
        };
        let links = links.join(index.to_string());
        fs::create_dir_all(&links)?;
        for entry in entries.flatten() {
            if !provider(&entry.file_name()) {
                symlink(entry.path(), links.join(entry.file_name()))?;
            }
        }
        kept.push(links);
    }
    env::join_paths(kept).map_err(io::Error::other)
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
    fn a_search_path_loses_only_the_providers_programs() {
        let root = crate::test_fixture::tempdir().unwrap();
        let directory = |name: &str, programs: &[&str]| {
            let directory = root.path().join(name);
            fs::create_dir(&directory).unwrap();
            for program in programs {
                fs::write(directory.join(program), name).unwrap();
            }
            directory
        };
        let own = directory("own", &["claude", "uv"]);
        let tools = directory("tools", &["git"]);
        let other = directory("other", &["codex", "fish"]);
        let system = directory("system", &["sh", "claude"]);
        let links = root.path().join("links");
        let path = env::join_paths([&own, &tools, &other, &system]).unwrap();
        let path = without_providers(&path, &links).unwrap();
        assert_eq!(
            env::split_paths(&path).collect::<Vec<_>>(),
            [links.join("0"), tools, links.join("2"), system]
        );
        for (index, kept, from) in [("0", "uv", "own"), ("2", "fish", "other")] {
            let names: Vec<_> = fs::read_dir(links.join(index))
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert_eq!(names, [kept]);
            assert_eq!(
                fs::read_to_string(links.join(index).join(kept)).unwrap(),
                from
            );
        }
    }

    #[test]
    fn only_a_marked_home_that_no_process_uses_is_removed() {
        let root = crate::test_fixture::tempdir().unwrap();
        let home = |name: &str| {
            let home = root.path().join(name);
            fs::create_dir(&home).unwrap();
            fs::write(home.join("kept"), "").unwrap();
            home
        };
        let abandoned = home("cagents-test-home-abandoned");
        drop(mark(&abandoned).unwrap());
        let used = home("cagents-test-home-used");
        let _used = mark(&used).unwrap();
        let unmarked = home("cagents-test-home-unmarked");
        // As between making the mark and locking it.
        let unnamed = home("cagents-test-home-unnamed");
        fs::write(unnamed.join(MARK), "").unwrap();
        let copy = home("cagents-test-home-copy");
        fs::write(copy.join(MARK), "cagents-test-home-abandoned").unwrap();
        let other = home("other");
        drop(mark(&other).unwrap());
        let outside = home("outside");
        fs::write(outside.join(MARK), "cagents-test-home-link").unwrap();
        let link = root.path().join("cagents-test-home-link");
        symlink(&outside, &link).unwrap();

        remove_abandoned(root.path());

        assert!(!abandoned.exists());
        for kept in [&used, &unmarked, &unnamed, &copy, &other, &outside, &link] {
            assert!(kept.join("kept").exists(), "{}", kept.display());
        }
    }
}

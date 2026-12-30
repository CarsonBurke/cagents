//! Deleting versions nobody needs any more.
//!
//! A chat's helper keeps running from the version it started with until the
//! chat ends, so a version is needed while any process of this user runs from
//! it or was told about a file in it.

use crate::{
    At, Install, LIST_NAME, Lock, Result,
    layout::{CURRENT, NEXT, PREVIOUS, VERSIONS},
    list::plain,
};
use cagents_os::{pinned_process::PinnedProcess, user_runtime::current_uid};
use std::{
    collections::BTreeSet,
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// How long one look waits for processes that can't be looked at to end. Two
/// looks happen under the installation's lock, which others give up on after
/// `LOCK_PATIENCE`.
const ENDING: Duration = Duration::from_millis(500);

/// Finds which folders in the given ones are in use.
type InUse<'a> = &'a dyn Fn(&[&Path]) -> io::Result<BTreeSet<PathBuf>>;

impl Install {
    /// Deletes the versions that are neither linked nor in use and returns
    /// their names. The lock is released before the deleting, which can take
    /// a while.
    ///
    /// A version without a list is left alone: older installers put those
    /// here, link them later without taking the lock, and delete them
    /// themselves.
    pub fn collect(&self, lock: Lock) -> Result<Vec<String>> {
        self.collect_unused(lock, &in_use)
    }

    fn collect_unused(&self, lock: Lock, in_use: InUse<'_>) -> Result<Vec<String>> {
        self.check(&lock)?;
        let mut keep = BTreeSet::new();
        for link in [CURRENT, PREVIOUS, NEXT] {
            keep.extend(self.link(link)?);
        }
        keep.extend(self.read_state()?.staged.map(|staged| staged.tree));

        let versions = self.prefix().join(VERSIONS);
        let trash = self.trash();
        let look = || in_use(&[&versions, &trash]).at(&versions);
        let mut used = look()?;
        // An error on the way does not keep the versions that are out of
        // reach by then from their second look.
        let mut result = Ok(());
        let mut moved = Vec::new();
        for name in self.trees()? {
            let folder = versions.join(&name);
            if keep.contains(&name)
                || used.contains(&folder)
                || fs::symlink_metadata(folder.join(LIST_NAME)).is_err()
            {
                continue;
            }
            let away = self.discarded(&name).and_then(|away| {
                self.rename(&folder, &away)?;
                Ok(away)
            });
            match away {
                Ok(away) => moved.push((name, folder, away)),
                Err(error) => {
                    result = Err(error);
                    break;
                }
            }
        }
        // They are out of reach now, so look again: a program may have
        // started from one in between, and then it goes back. Processes
        // follow their folder, so it may be in use under either name.
        let mut deleted = Vec::new();
        if !moved.is_empty() {
            let again = look();
            let selected = self.link(CURRENT);
            for (name, folder, away) in moved {
                let free = again
                    .as_ref()
                    .is_ok_and(|used| !used.contains(&folder) && !used.contains(&away))
                    && selected
                        .as_ref()
                        .is_ok_and(|selected| selected.as_ref() != Some(&name));
                if free {
                    deleted.push(name);
                } else {
                    result = result.and(self.rename(&away, &folder));
                }
            }
            used = again?;
        }
        result?;
        // Also what an earlier attempt did not finish, and damaged versions
        // that were replaced while something ran from them.
        let mut doomed = Vec::new();
        match fs::read_dir(&trash) {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            entries => {
                for entry in entries.at(&trash)? {
                    let path = entry.at(&trash)?.path();
                    if !used.contains(&path) {
                        doomed.push(path);
                    }
                }
            }
        }
        drop(lock);
        // One that cannot be deleted does not keep the others.
        let removed: Vec<_> = doomed.iter().map(|path| remove(path)).collect();
        removed.into_iter().collect::<Result<()>>()?;
        Ok(deleted)
    }
}

fn remove(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotADirectory => fs::remove_file(path).at(path),
        done => done.at(path),
    }
}

/// The folders in `parents` that a process of this user runs from or names
/// on its command line.
///
/// # Errors
///
/// When a process that may be one of ours cannot be looked at, since it may
/// run from any of them.
fn in_use(parents: &[&Path]) -> io::Result<BTreeSet<PathBuf>> {
    let mut used = BTreeSet::new();
    let mut listed = false;
    let deadline = Instant::now() + ENDING;
    for pid in processes()? {
        let process = match PinnedProcess::open(pid) {
            Ok(process) => process,
            // Gone, the system's first one, or another user's.
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::NotFound | ErrorKind::InvalidInput | ErrorKind::PermissionDenied
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        // Whoever cannot see itself sees nobody.
        listed |= pid == std::process::id();
        let mut named = false;
        let command =
            command_line(&process).map(|text| named |= named_in(&text, parents, &mut used));
        // A sandboxed process hides its program and seems to be the system's,
        // but still shows its command line.
        if process.uid().is_ok_and(|uid| uid != current_uid()) {
            continue;
        }
        let program = process
            .executable()
            .map(|path| named |= named_in(path.as_os_str().as_encoded_bytes(), parents, &mut used));
        let Err(error) = command.and(program) else {
            continue;
        };
        let ours = || {
            process.command_name().map_or(true, |name| {
                [&b"cagents"[..], b"ceditor"]
                    .iter()
                    .any(|it| name.starts_with(it))
            })
        };
        // One that is ending can't be looked at for some milliseconds before
        // it is gone.
        if !named && ours() && !process.wait_for_exit_until(deadline).unwrap_or(false) {
            return Err(unseen(&process, &error));
        }
    }
    if listed {
        Ok(used)
    } else {
        Err(io::Error::other("the list of processes is incomplete"))
    }
}

/// Says which process can't be looked at. Until it ends nothing is deleted, so
/// whoever wonders why old versions stay has to find it.
fn unseen(process: &PinnedProcess, error: &io::Error) -> io::Error {
    let name = process.command_name().unwrap_or_default();
    unseen_process(process.pid(), &name, error)
}

fn unseen_process(pid: u32, name: &[u8], error: &io::Error) -> io::Error {
    let name = String::from_utf8_lossy(name);
    let process = match name.trim() {
        "" => format!("process {pid}"),
        name => format!("process {pid} ({name})"),
    };
    let message = format!(
        "can't tell which version {process} runs from: {error}. Old versions stay until that process ends."
    );
    io::Error::new(error.kind(), message)
}

/// Adds every folder in one of `parents` that `text` names, and returns
/// whether there was one. Only the parent's own name counts, since a path can
/// be spelled in several ways.
fn named_in(text: &[u8], parents: &[&Path], found: &mut BTreeSet<PathBuf>) -> bool {
    let mut named = false;
    for parent in parents {
        let mut sign = b"/".to_vec();
        sign.extend(parent.file_name().unwrap_or_default().as_encoded_bytes());
        sign.push(b'/');
        let mut rest = text;
        while let Some(at) = rest.windows(sign.len()).position(|part| part == sign) {
            // The last slash may be the first of the next one.
            rest = &rest[at + sign.len() - 1..];
            let after = &rest[1..];
            let end = after.iter().position(|byte| !plain(*byte));
            let name = &after[..end.unwrap_or(after.len())];
            found.insert(parent.join(&*String::from_utf8_lossy(name)));
            named = true;
        }
    }
    named
}

#[cfg(target_os = "linux")]
fn command_line(process: &PinnedProcess) -> io::Result<Vec<u8>> {
    fs::read(format!("/proc/{}/cmdline", process.pid()))
}

#[cfg(target_os = "macos")]
fn command_line(process: &PinnedProcess) -> io::Result<Vec<u8>> {
    process.command_line()
}

#[cfg(target_os = "linux")]
fn processes() -> io::Result<Vec<u32>> {
    Ok(fs::read_dir("/proc")?
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .collect())
}

#[cfg(target_os = "macos")]
fn processes() -> io::Result<Vec<u32>> {
    cagents_os::process::table::list(current_uid())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Staged, Tree,
        layout::tests::{Fixture, write_program},
    };
    use std::{
        cell::Cell,
        io::Read as _,
        process::{Child, Command, Stdio},
    };

    fn nothing(_: &[&Path]) -> io::Result<BTreeSet<PathBuf>> {
        Ok(BTreeSet::new())
    }

    fn trashed(install: &Install) -> usize {
        fs::read_dir(install.trash()).map_or(0, Iterator::count)
    }

    #[test]
    fn only_versions_nobody_needs_are_deleted() {
        let (fixture, trees) = Fixture::new(&["1", "2", "3", "4", "5", "6"]);
        let install = &fixture.install;
        install.keep(&fixture.lock(), &trees[1]).unwrap();
        install.set_next(&fixture.lock(), Some(&trees[2])).unwrap();
        install
            .update_state(&fixture.lock(), |state| {
                state.staged = Some(Staged {
                    tree: trees[3].name().to_owned(),
                    version: "4".into(),
                    verified: false,
                    tried: false,
                    asked: false,
                });
            })
            .unwrap();
        // What an installer has just put here, and is about to select.
        let foreign = install.prefix().join("versions/7");
        write_program(&foreign.join("bin/cagents"), "");
        let used = |_: &[&Path]| Ok(BTreeSet::from([trees[4].root().to_owned()]));
        assert_eq!(
            install.collect_unused(fixture.lock(), &used).unwrap(),
            [trees[5].name()]
        );
        assert!(!trees[5].root().exists());
        assert!(foreign.exists());
        assert!(trees[..5].iter().all(|tree| tree.complete().is_ok()));
        assert_eq!(trashed(install), 0);
    }

    #[test]
    fn a_version_started_at_the_last_moment_stays() {
        let (fixture, trees) = Fixture::new(&["1", "2"]);
        let install = &fixture.install;
        let looks = Cell::new(0);
        // Seen under the name it has by then.
        let used = |folders: &[&Path]| {
            looks.set(looks.get() + 1);
            Ok(match fs::read_dir(folders[1]) {
                Ok(moved) => moved.map(|entry| entry.unwrap().path()).collect(),
                Err(_) => BTreeSet::new(),
            })
        };
        let deleted = install.collect_unused(fixture.lock(), &used).unwrap();
        assert!(deleted.is_empty());
        assert_eq!(looks.get(), 2);
        trees[1].complete().unwrap();
        // And when nobody can tell, nothing is deleted.
        let blind = |_: &[&Path]| {
            looks.set(looks.get() + 1);
            if looks.get() == 4 {
                return nothing(&[]);
            }
            Err(io::Error::other("no"))
        };
        for _ in 0..2 {
            assert!(install.collect_unused(fixture.lock(), &blind).is_err());
            trees[1].complete().unwrap();
        }
        assert_eq!(looks.get(), 5);
    }

    #[test]
    fn the_trash_is_emptied_once_nothing_runs_from_it() {
        let (fixture, trees) = Fixture::new(&["1", "2"]);
        let install = &fixture.install;
        let away = install.discarded(trees[1].name()).unwrap();
        fs::rename(trees[1].root(), &away).unwrap();
        fs::write(install.trash().join("file"), "").unwrap();
        let used = |_: &[&Path]| Ok(BTreeSet::from([away.clone()]));
        install.collect_unused(fixture.lock(), &used).unwrap();
        assert!(away.join("bin/cagents").exists());
        assert_eq!(trashed(install), 1);
        install.collect_unused(fixture.lock(), &nothing).unwrap();
        assert_eq!(trashed(install), 0);
    }

    /// Runs until its input is closed.
    fn wait(command: &mut Command) -> Child {
        command.stdin(Stdio::piped()).spawn().unwrap()
    }

    /// Starts a process named like one of ours whose first thread has ended,
    /// so it has no program and has not exited, as one that is just ending.
    /// It ends once `held` is closed.
    #[cfg(target_os = "linux")]
    fn ending(input: &std::io::PipeReader, held: &std::io::PipeWriter) -> libc::pid_t {
        use std::os::fd::AsRawFd;

        extern "C" fn wait(input: *mut libc::c_void) -> *mut libc::c_void {
            let mut byte = 0_u8;
            // SAFETY: the byte is writable, and the descriptor is open.
            unsafe { libc::read(input as libc::c_int, (&raw mut byte).cast(), 1) };
            // SAFETY: ends the process without running what its parent registered.
            unsafe { libc::_exit(0) }
        }
        let (input, held) = (input.as_raw_fd(), held.as_raw_fd());
        // SAFETY: the child only names itself, closes its copy of a descriptor,
        // starts a thread that reads and exits, and ends its own first thread.
        match unsafe { libc::fork() } {
            0 => unsafe {
                libc::prctl(libc::PR_SET_NAME, c"cagents".as_ptr());
                libc::close(held);
                let mut thread = std::mem::zeroed();
                let input = input as *mut libc::c_void;
                libc::pthread_create(&raw mut thread, std::ptr::null(), wait, input);
                libc::syscall(libc::SYS_exit, 0);
                libc::_exit(1)
            },
            child => child,
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_that_is_ending_is_waited_for() {
        let (fixture, _) = Fixture::new(&["31"]);
        let (input, held) = std::io::pipe().unwrap();
        let child = ending(&input, &held);
        assert!(child > 0);
        let program = format!("/proc/{child}/exe");
        while fs::read_link(&program).is_ok() {
            std::thread::yield_now();
        }
        // Well within `ENDING`, as other tests look at this process too.
        let end = std::thread::spawn(move || {
            std::thread::sleep(ENDING / 5);
            drop(held);
        });
        let used = in_use(&[&fixture.install.prefix().join(VERSIONS)]);
        end.join().unwrap();
        // SAFETY: the child is this process's and has not been waited for.
        unsafe { libc::waitpid(child, std::ptr::null_mut(), 0) };
        used.unwrap();
    }

    #[test]
    fn a_process_that_cannot_be_looked_at_is_named() {
        let process = PinnedProcess::open(std::process::id()).unwrap();
        let name = String::from_utf8(process.command_name().unwrap()).unwrap();
        let error = unseen(&process, &ErrorKind::PermissionDenied.into());
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        let named = format!("process {} ({name})", process.pid());
        assert!(
            !name.is_empty() && error.to_string().contains(&named),
            "{error}"
        );
    }

    #[test]
    fn an_unreadable_process_name_leaves_just_the_pid_and_why_versions_stay() {
        let cause = io::Error::new(ErrorKind::PermissionDenied, "permission denied");
        for name in [b"".as_slice(), b"  "] {
            let error = unseen_process(123, name, &cause);
            assert_eq!(error.kind(), cause.kind());
            assert_eq!(
                error.to_string(),
                "can't tell which version process 123 runs from: permission denied. Old versions stay until that process ends."
            );
        }
    }

    fn in_use_with(fixture: &Fixture, mut child: Child) -> BTreeSet<PathBuf> {
        let versions = fixture.install.prefix().join(VERSIONS);
        let used = in_use(&[&versions, &fixture.install.trash()]);
        drop(child.stdin.take());
        child.wait().unwrap();
        used.unwrap()
    }

    #[test]
    fn a_process_keeps_the_version_it_was_told_about() {
        let (fixture, trees) = Fixture::new(&["11", "12", "13"]);
        let has = |used: &BTreeSet<PathBuf>, tree: &Tree| used.contains(tree.root());
        // This shell is not ours, but its command line names a file of one.
        let mut child = wait(
            Command::new("sh")
                .args(["-c", "echo; read -r wait"])
                .arg(trees[1].program("cagents"))
                .stdout(Stdio::piped()),
        );
        // It has no command line yet when `spawn` returns, only once it runs.
        let mut runs = [0];
        child.stdout.take().unwrap().read_exact(&mut runs).unwrap();
        let used = in_use_with(&fixture, child);
        assert!(has(&used, &trees[1]));
        assert!(!has(&used, &trees[0]) && !has(&used, &trees[2]));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_keeps_the_version_it_runs_from() {
        use std::os::unix::process::CommandExt;

        let (fixture, trees) = Fixture::new(&["21", "22"]);
        let program = trees[1].program("cat");
        // As with `write_program`, not written by this process.
        let copied = Command::new("cp").arg("/bin/cat").arg(&program).status();
        assert!(copied.unwrap().success());
        // Nothing on its command line says where it runs from.
        let child = wait(Command::new(&program).arg0("cat"));
        let away = fixture.install.discarded(trees[1].name()).unwrap();
        fs::rename(trees[1].root(), &away).unwrap();
        let used = in_use_with(&fixture, child);
        assert!(used.contains(&away), "{used:?}");
    }

    #[test]
    fn names_are_found_anywhere_in_a_command_line() {
        let (versions, trash) = (Path::new("/p/versions"), Path::new("/p/incoming/trash"));
        let mut found = BTreeSet::new();
        for text in [
            &b"a\0--x=/p/versions/1-a/bin/x\0/linked/versions/2\0"[..],
            b"sh -c '/p/versions/3' /p/incoming/trash/4~0/bin/x",
            b"/p/versions-2/5/x /versions/versions/6/bin/x",
        ] {
            assert!(named_in(text, &[versions, trash], &mut found));
        }
        assert!(!named_in(b"/p/other/1", &[versions, trash], &mut found));
        let expected = [
            "versions/1-a",
            "versions/2",
            "versions/3",
            "versions/versions",
            "versions/6",
            "incoming/trash/4~0",
        ];
        assert_eq!(
            found,
            expected.iter().map(|it| Path::new("/p").join(it)).collect()
        );
    }
}

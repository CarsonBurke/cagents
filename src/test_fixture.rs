//! Private test directories whose ancestors cannot discover a developer's Git
//! checkout or provider configuration. This module never changes the process
//! environment or repairs an unsafe temporary directory.
pub(crate) mod isolated_case;
#[cfg(target_os = "linux")]
mod session_bus;
#[doc(hidden)]
pub mod terminal;

#[cfg(target_os = "linux")]
pub use session_bus::private_session_bus_case;

use std::{
    ffi::{CStr, OsStr},
    fs, io,
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, PermissionsExt},
    },
    path::{Component, Path, PathBuf},
};

/// Names the process list that setting an update aside searches for agents.
pub const PROCESS_LIST: &str = "CAGENTS_TEST_PROCESS_LIST";

/// Names the lock that publishers of this account's installation share on
/// Darwin, wherever their data and runtime directories are.
pub const DARWIN_PUBLICATION_LOCK: &str = "CAGENTS_TEST_DARWIN_PUBLICATION_LOCK";

/// Lets a test's own process, with directories of its own, set an update aside:
/// it finds an empty process list instead of this computer's agents, and takes
/// no lock that another test or an installed cagents uses.
pub fn isolate_update(command: &mut std::process::Command, root: &Path) -> io::Result<()> {
    let processes = root.join("processes");
    fs::create_dir(&processes)?;
    command
        .env(PROCESS_LIST, processes)
        .env(DARWIN_PUBLICATION_LOCK, root.join("publication.lock"));
    Ok(())
}

/// Keeps a fish that starts with `cache_home` as its `XDG_CACHE_HOME` from
/// taking this for its first run. It would start a job in the shell's session
/// that makes completions from every man page: real work, which closing the
/// terminal or updating must wait for or ask about, and which can outlast any
/// limit in a test on a busy computer.
pub fn settle_fish(cache_home: &Path) -> io::Result<()> {
    fs::create_dir_all(cache_home.join("fish/generated_completions"))
}

pub fn tempdir() -> io::Result<tempfile::TempDir> {
    tempdir_with_prefix("cagents-test-")
}

/// The directory of a test that runs its body in a child process. A failed
/// test keeps it, as it holds the child's output; a passed one removes it.
/// Each parent directory holds only the newest `KEPT_FAILURES` of them.
pub struct KeptOnFailure(Option<tempfile::TempDir>);

/// How many failed tests' directories stay in one parent directory.
const KEPT_FAILURES: usize = 8;

/// Marks a directory as a failed test's, so that later failures may remove it.
/// It holds the directory's name, so a copy that a person saved doesn't count.
const KEPT_MARKER: &str = ".cagents-kept-failure";

impl KeptOnFailure {
    pub fn new(directory: tempfile::TempDir) -> Self {
        Self(Some(directory))
    }

    pub fn path(&self) -> &Path {
        self.0
            .as_ref()
            .expect("only closing or dropping takes the directory")
            .path()
    }

    /// Removes a passing test's directory, reporting what dropping it could
    /// only print.
    pub fn close(mut self) -> io::Result<()> {
        self.0
            .take()
            .expect("only closing or dropping takes the directory")
            .close()
    }
}

impl Drop for KeptOnFailure {
    fn drop(&mut self) {
        let Some(directory) = self.0.take() else {
            return;
        };
        // A second panic here would abort the whole test process.
        if std::thread::panicking() {
            let kept = directory.keep();
            eprintln!("kept the failed test's {}", kept.display());
            if let Err(error) = retire_older_failures(&kept) {
                eprintln!("could not retire older failed tests' directories: {error}");
            }
        } else {
            let path = directory.path().to_owned();
            if let Err(error) = directory.close() {
                eprintln!("could not remove the test's {}: {error}", path.display());
            }
        }
    }
}

/// Marks `kept` as a failed test's directory, then removes the oldest marked
/// ones beside it until `KEPT_FAILURES` remain, `kept` among them.
fn retire_older_failures(kept: &Path) -> io::Result<()> {
    let name = kept
        .file_name()
        .ok_or_else(|| io::Error::other("the kept directory has no name"))?;
    fs::write(kept.join(KEPT_MARKER), name.as_bytes())?;
    let parent = kept
        .parent()
        .ok_or_else(|| io::Error::other("the kept directory has no parent"))?;
    // SAFETY: geteuid has no pointer arguments or preconditions.
    let owner = unsafe { libc::geteuid() };
    let mut older = Vec::new();
    for entry in fs::read_dir(parent)? {
        let path = entry?.path();
        if path == kept {
            continue;
        }
        // Neither query follows a link, and a parallel failure may be
        // removing the same directory.
        let Ok(directory) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !directory.is_dir() || directory.uid() != owner {
            continue;
        }
        let marker_path = path.join(KEPT_MARKER);
        let Ok(marker) = fs::symlink_metadata(&marker_path) else {
            continue;
        };
        if marker.is_file()
            && marker.uid() == owner
            && fs::read(&marker_path)
                .is_ok_and(|name| path.file_name().is_some_and(|own| own.as_bytes() == name))
        {
            older.push(((marker.mtime(), marker.mtime_nsec()), path));
        }
    }
    older.sort_unstable();
    let excess = (older.len() + 1).saturating_sub(KEPT_FAILURES);
    for (_, path) in older.into_iter().take(excess) {
        if let Err(error) = fs::remove_dir_all(&path)
            && error.kind() != io::ErrorKind::NotFound
        {
            eprintln!("could not remove {}: {error}", path.display());
        }
    }
    Ok(())
}

/// Writes a script that a test executes, readable and executable by its owner,
/// without this process ever holding a descriptor open for writing to it. A
/// fork on a parallel test's thread copies every open descriptor until its
/// child execs, and executing a file that still has a writer fails with
/// ETXTBSY; a short-lived shell owns the only writer.
pub fn write_script(path: &Path, script: &str) -> io::Result<()> {
    let written = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            r#"umask 077; printf '%s' "$2" > "$1" && chmod 700 "$1""#,
            "write-script",
        ])
        .arg(path)
        .arg(script)
        .output()?;
    if !written.status.success() {
        return Err(io::Error::other(format!(
            "could not write {}: {}",
            path.display(),
            String::from_utf8_lossy(&written.stderr).trim()
        )));
    }
    Ok(())
}

/// Copies a program that a test then executes, its permissions included. As
/// for [`write_script`], only another process ever has the copy open for
/// writing.
pub fn copy_program(from: &Path, to: &Path) -> io::Result<()> {
    let copied = std::process::Command::new("cp")
        .arg("--")
        .args([from, to])
        .output()?;
    if !copied.status.success() {
        return Err(io::Error::other(format!(
            "could not copy {} to {}: {}",
            from.display(),
            to.display(),
            String::from_utf8_lossy(&copied.stderr).trim()
        )));
    }
    Ok(())
}

pub(crate) fn tempdir_with_prefix(prefix: &str) -> io::Result<tempfile::TempDir> {
    try_tempdir_in(&std::env::temp_dir(), prefix)
}

/// Explicit roots use the same protections as TMPDIR. In particular, changing
/// HOME does not make the account's real home an acceptable fixture location.
pub fn try_tempdir_in(root: &Path, prefix: &str) -> io::Result<tempfile::TempDir> {
    create_in(root, prefix, &protected_roots()?)
}

fn refusal(root: &Path, reason: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!(
        "unsafe test fixture root {}: {reason}; set TMPDIR to an existing writable directory outside account HOME, inherited HOME/CODEX_HOME, and Git checkouts, with no symlink components",
        root.display()
    ))
}

fn create_in(
    root: &Path,
    prefix: &str,
    protected: &[(PathBuf, &'static str)],
) -> io::Result<tempfile::TempDir> {
    validate_root(root, protected)?;
    // Native cwd and repository queries spell Darwin's sealed system links
    // through their targets. Use the same spelling, while still validating
    // the original path and checking protections on the translated path.
    let actual = crate::secure_file::sealed_system_path(root);
    if actual != root {
        validate_root(&actual, protected)?;
    }
    if prefix.chars().any(|part| matches!(part, '/' | '\\' | '\0')) {
        return Err(refusal(root, "fixture prefix must be a filename prefix"));
    }
    let directory = tempfile::Builder::new()
        .prefix(prefix)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(&actual)
        .map_err(|error| refusal(root, format!("cannot create a private directory: {error}")))?;
    let metadata = fs::symlink_metadata(directory.path())
        .map_err(|error| refusal(root, format!("cannot verify private directory: {error}")))?;
    // SAFETY: geteuid has no pointer arguments or preconditions.
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o777 != 0o700
    {
        return Err(refusal(
            root,
            "new directory must be owned by the effective user with mode0700; check the process umask",
        ));
    }
    Ok(directory)
}

fn validate_root(root: &Path, protected: &[(PathBuf, &'static str)]) -> io::Result<()> {
    if !root.is_absolute() || root.components().any(|part| part == Component::ParentDir) {
        return Err(refusal(
            root,
            "the directory must be absolute without '..' components",
        ));
    }
    for (home, source) in protected {
        if root.starts_with(home) {
            return Err(refusal(root, format!("the directory is inside {source}")));
        }
    }
    // Inspect the original path one component at a time. Canonicalizing first
    // would silently accept a TMPDIR symlink into another location.
    let mut ancestor = PathBuf::new();
    for component in root.components() {
        ancestor.push(component.as_os_str());
        let metadata = fs::symlink_metadata(&ancestor).map_err(|error| {
            refusal(
                root,
                format!("cannot inspect {}: {error}", ancestor.display()),
            )
        })?;
        let sealed = metadata.file_type().is_symlink()
            && crate::secure_file::is_sealed_system_link(&ancestor, &metadata);
        if !sealed && (!metadata.is_dir() || metadata.file_type().is_symlink()) {
            return Err(refusal(
                root,
                format!(
                    "{} must be a directory, not a symlink or file",
                    ancestor.display()
                ),
            ));
        }
        let git = ancestor.join(".git");
        match crate::git_marker::present(&git) {
            Ok(true) => {
                return Err(refusal(
                    root,
                    format!("enclosing Git marker {} exists", git.display()),
                ));
            }
            Ok(false) => {}
            Err(error) => {
                return Err(refusal(
                    root,
                    format!("cannot inspect {}: {error}", git.display()),
                ));
            }
        }
    }
    Ok(())
}

fn protected_roots() -> io::Result<Vec<(PathBuf, &'static str)>> {
    let mut roots = Vec::new();
    // SAFETY: these identity queries take no pointer arguments.
    let (real, effective) = unsafe { (libc::getuid(), libc::geteuid()) };
    roots.push((resolve_protected(&account_home(real)?)?, "the account home"));
    if effective != real {
        roots.push((
            resolve_protected(&account_home(effective)?)?,
            "the effective account home",
        ));
    }
    for variable in ["HOME", "CODEX_HOME"] {
        if let Some(value) = std::env::var_os(variable) {
            roots.push((resolve_protected(Path::new(&value))?, variable));
        }
    }
    Ok(roots)
}

/// Resolve even a not-yet-created CODEX_HOME through its existing ancestors so
/// an inherited symlink cannot hide a protected location from the root check.
fn resolve_protected(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(refusal(path, "cannot establish an absolute protected home"));
    }
    // Resolve the original components, including symlink/.. semantics. Lexical
    // normalization first could protect a different directory from HOME.
    let mut existing = path;
    let mut missing = Vec::new();
    loop {
        match existing.canonicalize() {
            Ok(mut resolved) => {
                for name in missing.into_iter().rev() {
                    resolved.push(name);
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // A dangling symlink is an existing protected location with an
                // unknown target, not a missing path component to reconstruct.
                match fs::symlink_metadata(existing) {
                    Ok(_) => {
                        return Err(refusal(path, "cannot resolve existing protected home"));
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(refusal(path, error)),
                }
                let name = existing
                    .file_name()
                    .ok_or_else(|| refusal(path, "cannot resolve protected home"))?;
                missing.push(name);
                existing = existing
                    .parent()
                    .ok_or_else(|| refusal(path, "cannot resolve protected home"))?;
            }
            Err(error) => {
                return Err(refusal(
                    path,
                    format!("cannot resolve protected home: {error}"),
                ));
            }
        }
    }
}

/// The home the system has for `uid`, whatever `HOME` says.
pub fn account_home(uid: libc::uid_t) -> io::Result<PathBuf> {
    let mut buffer = vec![0_u8; 16 * 1024];
    loop {
        let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut result = std::ptr::null_mut();
        // SAFETY: the entry, result pointer and buffer are live writable storage.
        let status = unsafe {
            libc::getpwuid_r(
                uid,
                entry.as_mut_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            )
        };
        if status == libc::ERANGE && buffer.len() < 1024 * 1024 {
            buffer.resize(buffer.len() * 2, 0);
            continue;
        }
        if status != 0 || result.is_null() {
            return Err(refusal(
                Path::new("<account home>"),
                format!("cannot look up account home for UID {uid} (status {status})"),
            ));
        }
        // SAFETY: successful getpwuid_r initialized the entry; its strings are
        // NUL-terminated and remain in the live buffer until this function exits.
        let directory = unsafe { (*result).pw_dir };
        if directory.is_null() {
            return Err(refusal(
                Path::new("<account home>"),
                "account home is unavailable",
            ));
        }
        let bytes = unsafe { CStr::from_ptr(directory) }.to_bytes();
        let path = Path::new(OsStr::from_bytes(bytes));
        if !path.is_absolute() {
            return Err(refusal(path, "account home is not absolute"));
        }
        return Ok(path.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    // No fallback to a hardcoded /tmp or /var/tmp: the outer test process must
    // select a safe TMPDIR before startup, just as the migrated fixtures do.
    fn fixture() -> tempfile::TempDir {
        tempdir_with_prefix("cagents-fixture-policy-").unwrap()
    }

    #[test]
    fn keeps_only_the_newest_failures_and_nothing_that_passed() {
        let fixture = fixture();
        let unrelated = fixture.path().join("unrelated");
        fs::create_dir(&unrelated).unwrap();
        let running = KeptOnFailure::new(try_tempdir_in(fixture.path(), "running-").unwrap());
        let fail = || {
            let directory = KeptOnFailure::new(try_tempdir_in(fixture.path(), "case-").unwrap());
            let path = directory.path().to_owned();
            let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let _directory = directory;
                // Unwinds as a failed assertion does, without its report.
                std::panic::resume_unwind(Box::new(()));
            }));
            assert!(failure.is_err());
            path
        };
        let first = fail();
        let saved = fixture.path().join("saved");
        fs::create_dir(&saved).unwrap();
        fs::copy(first.join(KEPT_MARKER), saved.join(KEPT_MARKER)).unwrap();
        // The oldest by any clock.
        for directory in [&first, &saved] {
            fs::File::options()
                .write(true)
                .open(directory.join(KEPT_MARKER))
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH)
                .unwrap();
        }
        let failed: Vec<_> = (0..KEPT_FAILURES + 3).map(|_| fail()).collect();
        assert!(!first.exists());
        assert!(failed.last().unwrap().is_dir());
        let kept = failed.iter().filter(|path| path.exists()).count();
        assert_eq!(kept, KEPT_FAILURES);
        assert!(unrelated.is_dir());
        assert!(saved.is_dir());
        assert!(running.path().is_dir());

        let passed = running.path().to_owned();
        drop(running);
        assert!(!passed.exists());
        let closed = KeptOnFailure::new(try_tempdir_in(fixture.path(), "closed-").unwrap());
        let passed = closed.path().to_owned();
        closed.close().unwrap();
        assert!(!passed.exists());
        assert!(failed.last().unwrap().is_dir());
    }

    #[test]
    fn creates_distinct_owned_private_leaves() {
        let fixture = fixture();
        let first = try_tempdir_in(fixture.path(), "first-").unwrap();
        let second = try_tempdir_in(fixture.path(), "first-").unwrap();
        assert_ne!(first.path(), second.path());
        assert_eq!(first.path().parent(), Some(fixture.path()));
        let metadata = fs::symlink_metadata(first.path()).unwrap();
        assert_eq!(metadata.mode() & 0o777, 0o700);
        assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn uses_the_resolved_name_of_a_sealed_system_root() {
        let fixture = fixture();
        let resolved = fixture.path().canonicalize().unwrap();
        let Ok(relative) = resolved.strip_prefix("/private") else {
            return; // TMPDIR is outside Darwin's sealed system links.
        };
        let Some(Component::Normal(name)) = relative.components().next() else {
            return;
        };
        let link = Path::new("/").join(name);
        if !fs::symlink_metadata(&link)
            .is_ok_and(|metadata| crate::secure_file::is_sealed_system_link(&link, &metadata))
        {
            return;
        }
        let root = Path::new("/").join(relative);
        let child = try_tempdir_in(&root, "sealed-").unwrap();
        assert_eq!(child.path().parent(), Some(resolved.as_path()));
        assert_eq!(child.path(), child.path().canonicalize().unwrap());
        let protected = [(resolved, "the protected fixture")];
        assert!(create_in(&root, "forbidden-", &protected).is_err());
    }

    #[test]
    fn refuses_relative_parent_and_file_roots() {
        let fixture = fixture();
        let file = fixture.path().join("file");
        fs::write(&file, b"owned sentinel").unwrap();
        for root in [
            PathBuf::from("relative"),
            fixture.path().join("child/.."),
            fixture.path().join("missing"),
            file.clone(),
        ] {
            let error = create_in(&root, "case-", &[]).unwrap_err().to_string();
            assert!(error.contains("set TMPDIR"), "{error}");
            assert!(error.contains(&root.display().to_string()), "{error}");
        }
        assert_eq!(fs::read(file).unwrap(), b"owned sentinel");
    }

    #[test]
    fn refuses_symlink_root_and_ancestor() {
        let fixture = fixture();
        let actual = fixture.path().join("actual");
        fs::create_dir_all(actual.join("nested")).unwrap();
        let link = fixture.path().join("link");
        symlink(&actual, &link).unwrap();
        for root in [link.clone(), link.join("nested")] {
            assert!(
                create_in(&root, "case-", &[])
                    .unwrap_err()
                    .to_string()
                    .contains("symlink")
            );
        }
        assert!(fs::symlink_metadata(link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_dir(actual.join("nested")).unwrap().count(), 0);
    }

    #[test]
    fn refuses_enclosing_git_directory_file_and_dangling_link() {
        let fixture = fixture();
        for kind in ["directory", "file", "dangling-link"] {
            let parent = fixture.path().join(kind);
            let root = parent.join("nested");
            fs::create_dir_all(&root).unwrap();
            let marker = parent.join(".git");
            match kind {
                "directory" => {
                    fs::create_dir(&marker).unwrap();
                    drop(create_in(&root, "case-", &[]).unwrap());
                    fs::write(marker.join("HEAD"), "ref: refs/heads/main\n").unwrap();
                }
                "file" => fs::write(&marker, b"gitdir: owned sentinel").unwrap(),
                _ => symlink("owned-missing-target", &marker).unwrap(),
            }
            let error = create_in(&root, "case-", &[]).unwrap_err().to_string();
            assert!(error.contains("enclosing Git marker"), "{error}");
            assert!(fs::symlink_metadata(marker).is_ok());
            assert_eq!(fs::read_dir(root).unwrap().count(), 0);
        }
    }

    #[test]
    fn refuses_account_and_inherited_home_roots() {
        let fixture = fixture();
        for source in ["the account home", "HOME", "CODEX_HOME"] {
            let home = fixture.path().join(source.replace(' ', "-"));
            fs::create_dir_all(home.join("nested")).unwrap();
            let protected = vec![(home.clone(), source)];
            for root in [&home, &home.join("nested")] {
                let error = create_in(root, "case-", &protected)
                    .unwrap_err()
                    .to_string();
                assert!(error.contains(source), "{error}");
            }
            assert_eq!(fs::read_dir(home.join("nested")).unwrap().count(), 0);
        }
    }

    #[test]
    fn allows_siblings_of_protected_homes() {
        let fixture = fixture();
        let home = fixture.path().join("home");
        let sibling = fixture.path().join("home-fixture");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&sibling).unwrap();
        let leaf = create_in(&sibling, "case-", &[(home, "HOME")]).unwrap();
        assert_eq!(leaf.path().parent(), Some(sibling.as_path()));
    }

    #[test]
    fn resolves_missing_protected_home_through_symlink_ancestor() {
        let fixture = fixture();
        let actual = fixture.path().join("actual");
        fs::create_dir(&actual).unwrap();
        let link = fixture.path().join("link");
        symlink(&actual, &link).unwrap();
        let protected = resolve_protected(&link.join("missing/home")).unwrap();
        // Resolution is canonical, as is the macOS temporary directory only
        // once its /var link is resolved.
        assert_eq!(
            protected,
            fs::canonicalize(&actual).unwrap().join("missing/home")
        );
        fs::create_dir_all(&protected).unwrap();
        assert!(create_in(&protected, "case-", &[(protected.clone(), "HOME")]).is_err());
    }

    #[test]
    fn resolves_parent_after_symlink_before_protecting_home() {
        let fixture = fixture();
        let destination = fixture.path().join("destination");
        fs::create_dir_all(destination.join("child")).unwrap();
        let link = fixture.path().join("link");
        symlink(destination.join("child"), &link).unwrap();
        let protected = resolve_protected(&link.join("../missing-home")).unwrap();
        assert_eq!(
            protected,
            fs::canonicalize(&destination).unwrap().join("missing-home")
        );
    }

    #[test]
    fn refuses_dangling_protected_home() {
        let fixture = fixture();
        let link = fixture.path().join("dangling-home");
        symlink("owned-missing-home", &link).unwrap();
        assert!(resolve_protected(&link).is_err());
        assert!(resolve_protected(&link.join("missing")).is_err());
        assert!(fs::symlink_metadata(link).unwrap().file_type().is_symlink());
    }

    #[test]
    fn refuses_unresolved_relative_home_and_escaping_prefix() {
        assert!(resolve_protected(Path::new("relative-home")).is_err());
        let fixture = fixture();
        for prefix in ["../escape", "nested/name", "bad\0name", "nested\\name"] {
            assert!(create_in(fixture.path(), prefix, &[]).is_err());
        }
        assert_eq!(fs::read_dir(fixture.path()).unwrap().count(), 0);
    }

    #[test]
    fn preserves_inherited_home_settings() {
        let before = [std::env::var_os("HOME"), std::env::var_os("CODEX_HOME")];
        let fixture = tempdir().unwrap();
        let after = [std::env::var_os("HOME"), std::env::var_os("CODEX_HOME")];
        assert_eq!(before, after);
        for (home, _) in protected_roots().unwrap() {
            assert!(!fixture.path().starts_with(home));
        }
    }

    #[test]
    #[ignore = "requires externally selected unsafe TMPDIR with real HOME/CODEX_HOME preserved; run explicitly with --ignored"]
    fn refuses_selected_unsafe_root_before_creating_fixture() {
        let root = std::env::temp_dir();
        let protected = protected_roots().expect("preserve valid inherited account homes");
        // Refuse a mistaken safe-root invocation before the API could create a
        // directory. This case needs no fixture bootstrap or environment edits.
        assert!(
            validate_root(&root, &protected).is_err(),
            "select an unsafe TMPDIR externally for this ignored negative case"
        );
        let error = tempdir()
            .expect_err("unsafe selected TMPDIR must refuse fixture creation")
            .to_string();
        assert!(error.contains("unsafe test fixture root"), "{error}");
        assert!(error.contains("set TMPDIR"), "{error}");
        assert!(error.contains(&root.display().to_string()), "{error}");
    }
}

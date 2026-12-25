//! The configuration of a Git command that only reads a repository.
//!
//! Some of Git's settings let a repository's own configuration choose what a
//! read runs. Every read of the application passes the values here on its
//! command line, where they outrank the repository's configuration, so that
//! looking at a project only looks at it.
//!
//! Git ignores a setting it doesn't know, as 2.36 and 2.37 do
//! `safe.bareRepository`. Every supported Git takes `core.fsmonitor=false` for
//! no monitor.
//!
//! Content filters stay on: status and diff need them to compare the files of
//! a checkout that uses Git LFS.

use std::{fs, os::unix::net::UnixStream, path::Path, sync::OnceLock, time::Duration};

use cagents_os::process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor};

use crate::project_location::git_directories;

/// Uses no file system monitor. Set to anything but a boolean,
/// `core.fsmonitor` names a program that Git runs when it refreshes an index.
pub const NO_MONITOR: &str = "core.fsmonitor=false";

/// Uses the file system monitor built into Git.
const BUILT_IN_MONITOR: &str = "core.fsmonitor=true";

/// Refuses a bare repository found by looking around or above a directory,
/// such as one stored among a checkout's files. It doesn't concern a checkout,
/// a linked worktree or a submodule, whose `.git` names its Git directory.
pub const NO_FOUND_BARE_REPOSITORY: &str = "safe.bareRepository=explicit";

/// Reads the Git directory the command starts in, bare or not.
///
/// A project is known by its Git directory, so the application starts many
/// reads in one. `--git-dir` would name it as well, but skips Git's check of
/// who owns the repository and, for one with a checkout, takes the Git
/// directory for its work tree. `explicit` alone would refuse a bare
/// repository, one from `--separate-git-dir` and, before Git 2.45, any other.
const NAMED_GIT_DIRECTORY: &str = "safe.bareRepository=all";

/// Runs no hook. For a read that lets Git write an index, which otherwise runs
/// `post-index-change`.
pub const NO_HOOKS: &str = "core.hooksPath=/dev/null";

/// For `git log`. A repository can ask for signatures with
/// `log.showSignature`, which runs the program its `gpg.program` names.
pub const NO_SIGNATURES: &str = "--no-show-signature";

/// For a diff whose output is a patch of the stored content, or only counts
/// or names files: neither depends on the programs that a repository's
/// attributes and configuration choose for showing a diff.
pub const PLAIN_DIFF: [&str; 2] = ["--no-ext-diff", "--no-textconv"];

/// Inherited variables that would change what Git reads, ignores, merges or
/// fetches. What decides whether work may be removed clears them: an
/// environment is not the repository's configuration.
pub const INHERITED_OVERRIDES: [&str; 16] = [
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_ATTR_SOURCE",
    "GIT_SHALLOW_FILE",
    "GIT_REPLACE_REF_BASE",
    "GIT_QUARANTINE_PATH",
    "GIT_LITERAL_PATHSPECS",
    "GIT_GLOB_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_ICASE_PATHSPECS",
    "GIT_TEST_SPLIT_INDEX",
    "GIT_LFS_SKIP_SMUDGE",
];

/// The `-c` options of a read in a directory that may be anywhere, such as the
/// folder of an opened file or a conversation's working directory.
pub const ANYWHERE: [&str; 4] = ["-c", NO_MONITOR, "-c", NO_FOUND_BARE_REPOSITORY];

/// The `-c` options of a read that only locates the repository at
/// `directory`, which the person or the application named.
pub fn locating(directory: &Path) -> [&'static str; 4] {
    ["-c", NO_MONITOR, "-c", bare_repositories(directory)]
}

/// The `safe.bareRepository` of a read in `directory`, which the person or
/// the application named: a Git directory is accepted when it is itself what
/// was named, where Git looks no further.
pub fn bare_repositories(directory: &Path) -> &'static str {
    if is_git_directory(directory) {
        NAMED_GIT_DIRECTORY
    } else {
        NO_FOUND_BARE_REPOSITORY
    }
}

/// Whether Git started in `directory` takes the directory itself for a Git
/// directory. Git looks for `.git` first.
pub(crate) fn is_git_directory(directory: &Path) -> bool {
    let has = |name| fs::symlink_metadata(directory.join(name)).is_ok();
    has("HEAD") && !has(".git") && (has("commondir") || (has("objects") && has("refs")))
}

/// The `core.fsmonitor` of a read in `directory`.
///
/// The monitor built into Git is used where the person asked for it in their
/// own configuration and it already answers for the checkout. A read doesn't
/// start one there: a monitor watches a whole checkout, and the application
/// reads every worktree of a project. Git's status of a submodule inherits
/// the setting, and may start the submodule's as the person's own would.
///
/// Their choice is read once, when a checkout first has a monitor.
pub fn monitor(directory: &Path) -> &'static str {
    static CHOSEN: OnceLock<bool> = OnceLock::new();
    monitor_if(directory, || {
        *CHOSEN.get_or_init(|| chose_built_in_monitor(&CommandSpec::new("git")))
    })
}

fn monitor_if(directory: &Path, chosen: impl FnOnce() -> bool) -> &'static str {
    let socket = git_directories(directory)
        .map(|directories| directories.private.join("fsmonitor--daemon.ipc"))
        .filter(|socket| fs::symlink_metadata(socket).is_ok());
    // One that was killed leaves its socket behind, and answers nothing.
    if socket.is_some_and(|socket| chosen() && UnixStream::connect(socket).is_ok()) {
        BUILT_IN_MONITOR
    } else {
        NO_MONITOR
    }
}

/// Whether the person's own configuration turns on the monitor built into
/// Git, and this Git has it. A repository's configuration has no say.
fn chose_built_in_monitor(git: &CommandSpec) -> bool {
    let answers = |arguments: &[&str], expected: &str| {
        SystemProcessExecutor
            .execute(
                &git.clone()
                    .args(arguments.iter().copied())
                    .cwd("/")
                    .timeout(Duration::from_secs(5)),
                &CancellationToken::new(),
            )
            .is_ok_and(|output| {
                output.success
                    && String::from_utf8_lossy(&output.stdout)
                        .lines()
                        .any(|line| line == expected)
            })
    };
    answers(
        &[
            "config",
            "--global",
            "--includes",
            "--type=bool",
            "--get",
            "core.fsmonitor",
        ],
        "true",
    ) && answers(
        &["version", "--build-options"],
        "feature: fsmonitor--daemon",
    )
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;
    use std::{
        net::Shutdown,
        os::{fd::OwnedFd, unix::net::UnixListener},
        path::PathBuf,
        process::{Command, Output, Stdio},
    };

    fn command(directory: &Path) -> Command {
        let mut git = Command::new("git");
        for (name, _) in std::env::vars_os() {
            if name.as_encoded_bytes().starts_with(b"GIT_") {
                git.env_remove(name);
            }
        }
        git.current_dir(directory)
            .stdin(Stdio::null())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Cagents Contract")
            .env("GIT_AUTHOR_EMAIL", "contract@example.invalid")
            .env("GIT_COMMITTER_NAME", "Cagents Contract")
            .env("GIT_COMMITTER_EMAIL", "contract@example.invalid");
        git
    }

    fn git(directory: &Path, arguments: &[&str]) -> Output {
        let output = command(directory).args(arguments).output().unwrap();
        assert!(
            output.status.success(),
            "git {arguments:?} in {}: {}",
            directory.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    /// The ordinary ways to keep a repository, each with a change to see, and
    /// a content filter of the kind Git LFS installs.
    struct Setups {
        _directory: tempfile::TempDir,
        root: PathBuf,
    }

    impl Setups {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().canonicalize().unwrap();
            git(&root, &["init", "-b", "main", "plain"]);
            let plain = root.join("plain");
            for setting in [
                ["filter.stored.clean", "tr a-z A-Z"],
                ["filter.stored.smudge", "tr A-Z a-z"],
                ["filter.stored.required", "true"],
            ] {
                git(&plain, &["config", setting[0], setting[1]]);
            }
            fs::write(plain.join(".gitattributes"), "*.large filter=stored\n").unwrap();
            fs::write(plain.join("asset.large"), "asset\n").unwrap();
            fs::create_dir(plain.join("folder")).unwrap();
            fs::write(plain.join("folder/file"), "file\n").unwrap();
            git(&plain, &["add", "."]);
            git(&plain, &["commit", "-m", "initial"]);
            git(&plain, &["worktree", "add", "-b", "linked", "../linked"]);

            git(&root, &["clone", "--bare", "plain", "bare.git"]);
            git(
                &root.join("bare.git"),
                &["worktree", "add", "-b", "topic", "../from-bare"],
            );
            git(
                &root,
                &[
                    "clone",
                    "--separate-git-dir",
                    "separate.git",
                    "plain",
                    "separate",
                ],
            );
            git(&root, &["init", "-b", "main", "super"]);
            git(
                &root.join("super"),
                &[
                    "-c",
                    "protocol.file.allow=always",
                    "submodule",
                    "add",
                    "../plain",
                    "sub",
                ],
            );
            git(&root.join("super"), &["commit", "-m", "submodule"]);

            for checkout in ["plain", "linked", "from-bare", "separate", "super/sub"] {
                let checkout = root.join(checkout);
                fs::write(checkout.join("folder/file"), "changed\n").unwrap();
                fs::write(checkout.join("asset.large"), "changed\n").unwrap();
                fs::write(checkout.join("untracked"), "new\n").unwrap();
            }
            Self {
                _directory: directory,
                root,
            }
        }
    }

    #[test]
    fn ordinary_repositories_read_the_same_with_the_settings() {
        let setups = Setups::new();
        // Both spellings of what the application asks: about the repository,
        // which any of its directories answers, and about a checkout's files.
        let repository: &[&[&str]] = &[
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-dir",
                "--git-common-dir",
                "--is-bare-repository",
            ],
            &["worktree", "list", "--porcelain", "-z"],
            &["for-each-ref"],
            &["log", "--format=%H %s", "--all"],
            &["diff-tree", "--root", "-r", "--numstat", "HEAD"],
        ];
        let files: &[&[&str]] = &[
            &["rev-parse", "--show-toplevel", "--show-prefix"],
            &["status", "--porcelain=v2", "--branch", "-z"],
            &["ls-files", "--stage", "-z"],
            &["diff"],
            &["diff", "--numstat", "-z"],
            &["diff", "--cached", "--quiet"],
        ];
        for (named, has_files) in [
            ("plain", true),
            ("plain/folder", true),
            ("plain/.git", false),
            ("linked", true),
            ("plain/.git/worktrees/linked", false),
            ("bare.git", false),
            ("from-bare", true),
            ("from-bare/folder", true),
            ("bare.git/worktrees/from-bare", false),
            ("separate", true),
            ("separate.git", false),
            ("super", true),
            ("super/sub", true),
            ("super/sub/folder", true),
            ("super/.git/modules/sub", false),
        ] {
            let directory = setups.root.join(named);
            let reads = repository.iter().chain(if has_files { files } else { &[] });
            for arguments in reads {
                let usual = git(&directory, arguments);
                let mut configured = locating(&directory).to_vec();
                configured.push(arguments[0]);
                if arguments[0].starts_with("diff") {
                    configured.extend(PLAIN_DIFF);
                }
                configured.extend(&arguments[1..]);
                let read = git(&directory, &configured);
                assert_eq!(
                    String::from_utf8_lossy(&read.stdout),
                    String::from_utf8_lossy(&usual.stdout),
                    "git {configured:?} in {named}"
                );
            }
        }
        // The filter had something to do: the diff is of the stored content.
        let diff = git(&setups.root.join("linked"), &["diff", "asset.large"]);
        assert!(String::from_utf8_lossy(&diff.stdout).contains("\n-ASSET\n+CHANGED\n"));
    }

    #[test]
    fn a_git_directory_is_read_only_when_it_is_what_was_named() {
        let setups = Setups::new();
        for (named, expected) in [
            ("plain", NO_FOUND_BARE_REPOSITORY),
            ("plain/folder", NO_FOUND_BARE_REPOSITORY),
            ("linked", NO_FOUND_BARE_REPOSITORY),
            ("from-bare", NO_FOUND_BARE_REPOSITORY),
            ("separate", NO_FOUND_BARE_REPOSITORY),
            ("super/sub", NO_FOUND_BARE_REPOSITORY),
            ("bare.git/refs", NO_FOUND_BARE_REPOSITORY),
            ("missing", NO_FOUND_BARE_REPOSITORY),
            ("plain/.git", NAMED_GIT_DIRECTORY),
            ("plain/.git/worktrees/linked", NAMED_GIT_DIRECTORY),
            ("bare.git", NAMED_GIT_DIRECTORY),
            ("bare.git/worktrees/from-bare", NAMED_GIT_DIRECTORY),
            ("separate.git", NAMED_GIT_DIRECTORY),
            ("super/.git/modules/sub", NAMED_GIT_DIRECTORY),
        ] {
            let directory = setups.root.join(named);
            assert_eq!(bare_repositories(&directory), expected, "{named}");
            assert_eq!(
                locating(&directory),
                ["-c", NO_MONITOR, "-c", expected],
                "{named}"
            );
        }
        assert_eq!(ANYWHERE, ["-c", NO_MONITOR, "-c", NO_FOUND_BARE_REPOSITORY]);
    }

    #[test]
    fn a_read_uses_a_running_monitor_only_where_the_person_chose_one() {
        let setups = Setups::new();
        let linked = setups.root.join("linked");
        let private = setups.root.join("plain/.git/worktrees/linked");
        assert_eq!(monitor_if(&linked, || unreachable!()), NO_MONITOR);
        assert_eq!(monitor_if(&private, || unreachable!()), NO_MONITOR);

        // Bound where its path is short enough for a socket's address.
        let socket = setups.root.join("socket");
        let listener = UnixListener::bind(&socket).unwrap();
        fs::rename(&socket, private.join("fsmonitor--daemon.ipc")).unwrap();
        assert_eq!(monitor_if(&linked, || true), BUILT_IN_MONITOR);
        assert_eq!(monitor_if(&linked, || false), NO_MONITOR);
        // The checkout it was linked from would have a monitor of its own.
        let plain = setups.root.join("plain");
        assert_eq!(monitor_if(&plain, || unreachable!()), NO_MONITOR);

        // A monitor that stopped without removing its socket. Shut down too:
        // a process another test is just starting still holds a copy of it.
        let _ = UnixStream::from(OwnedFd::from(listener)).shutdown(Shutdown::Both);
        assert!(private.join("fsmonitor--daemon.ipc").exists());
        assert_eq!(monitor_if(&linked, || true), NO_MONITOR);
    }

    #[test]
    fn only_the_persons_own_boolean_chooses_the_built_in_monitor() {
        let directory = tempfile::tempdir().unwrap();
        let build = git(directory.path(), &["version", "--build-options"]);
        let has_monitor = String::from_utf8_lossy(&build.stdout)
            .lines()
            .any(|line| line == "feature: fsmonitor--daemon");
        let global = directory.path().join("global");
        for (configured, chosen) in [
            ("", false),
            ("[core]\n\tfsmonitor = false\n", false),
            ("[core]\n\tfsmonitor = /usr/bin/own-monitor\n", false),
            ("[core]\n\tfsmonitor = true\n", has_monitor),
            ("[core]\n\tfsmonitor\n", has_monitor),
        ] {
            fs::write(&global, configured).unwrap();
            let git = CommandSpec::new("git").env("GIT_CONFIG_GLOBAL", &global);
            assert_eq!(chose_built_in_monitor(&git), chosen, "{configured:?}");
        }
    }
}

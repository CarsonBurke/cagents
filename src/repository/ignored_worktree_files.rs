//! Ignored user-file inventory; it grants no deletion authority.
use super::complete_inventory::require_complete_inventory;
use super::*;

const DISPOSABLE_CONFIG: &str = "cagents.cleanupDisposableDirectories";

/// Git prints a hint when it expands a sparse index, and an inventory that
/// prints anything counts as incomplete.
const NO_SPARSE_HINT: &str = "advice.sparseIndexExpanded=false";

pub fn default_disposable_ignored_directories() -> Vec<String> {
    [
        "node_modules",
        "target",
        "dist",
        "build",
        ".venv",
        "__pycache__",
        ".pytest_cache",
        ".mypy_cache",
        ".ruff_cache",
        ".tox",
        ".gradle",
        ".next",
        ".nuxt",
        ".svelte-kit",
        ".turbo",
        ".parcel-cache",
        "coverage",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

/// The ignored entries of a removal's inspection that a person may have made,
/// and how many of the `total` the inspection counted without listing. A
/// directory by a `disposable` name is left out, and so is one listed only
/// because all it holds is ignored: Git then lists what that is as well, such
/// as `build/.env`, and each of those is judged by itself. A name that isn't
/// text could stand for another's, so nothing is left out by one.
pub fn ignored_beyond<'a>(
    disposable: &[String],
    ignored: &'a [crate::worktree_content::IgnoredEntry],
    total: u32,
) -> (Vec<&'a str>, usize) {
    let holders: HashSet<&Path> = ignored
        .iter()
        .flat_map(|entry| Path::new(&entry.path).ancestors().skip(1))
        .collect();
    let made = ignored
        .iter()
        .filter(|entry| {
            if entry.path.contains(char::REPLACEMENT_CHARACTER) {
                return true;
            }
            let path = Path::new(&entry.path);
            let named = path
                .file_name()
                .is_some_and(|name| disposable.iter().any(|other| name == other.as_str()));
            !(entry.directory && (named || holders.contains(path)))
        })
        .map(|entry| entry.path.as_str())
        .collect();
    (made, (total as usize).saturating_sub(ignored.len()))
}

/// Names refer only to directories, at any nesting depth; an ignored file with
/// the same name is user data. Invalid configuration fails closed.
fn validate_disposable_directories(names: &[String]) -> Result<(), ValidationError> {
    if names.iter().any(|name| {
        name.is_empty()
            || matches!(name.as_str(), "." | "..")
            || name.contains(['/', '\\'])
            || name.chars().any(char::is_control)
    }) {
        return Err(ValidationError::Io(
            "Disposable ignored directories must be simple directory names".into(),
        ));
    }
    Ok(())
}

impl<E: ProcessExecutor> RepositoryService<E> {
    pub fn disposable_ignored_directories(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Vec<String>, RepositoryError> {
        Ok(self
            .configured_disposable_directories(worktree, cancellation)?
            .unwrap_or_else(default_disposable_ignored_directories))
    }

    /// The disposable directories somebody chose for this clone, if they did.
    pub fn configured_disposable_directories(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<Vec<String>>, RepositoryError> {
        let command = self.git_read(worktree, ["config", "--local", "--get", DISPOSABLE_CONFIG]);
        let output = self.run(&command, cancellation)?;
        if output.exit_code == Some(1) {
            return Ok(None);
        }
        if !output.success {
            return Err(git_failure(&command, output).into());
        }
        let names: Vec<String> = serde_json::from_slice(&output.stdout).map_err(|error| {
            ValidationError::Io(format!(
                "Invalid disposable ignored directory configuration: {error}"
            ))
        })?;
        validate_disposable_directories(&names)?;
        Ok(Some(names))
    }

    /// Stored per clone, shared by its linked worktrees without changing tracked files.
    pub fn set_disposable_ignored_directories(
        &self,
        worktree: &Path,
        names: &[String],
        cancellation: &CancellationToken,
    ) -> Result<(), RepositoryError> {
        validate_disposable_directories(names)?;
        let value =
            serde_json::to_string(names).map_err(|error| ValidationError::Io(error.to_string()))?;
        self.run_checked(
            &self.git_mutation(worktree, ["config", "--local", DISPOSABLE_CONFIG, &value]),
            cancellation,
        )?;
        Ok(())
    }

    /// Enumerate ignored files, never collapsed directories: matching a known
    /// build directory must not accidentally permit a similarly named file.
    ///
    /// A build directory's name leaves out its content only where Git ignores
    /// the directory as a whole. Otherwise a pattern picked out single files,
    /// such as `build/.env`, and those are user data.
    ///
    /// An unchanged copy of the main checkout's file is left out too, as a
    /// removal's inspection does.
    pub fn notable_ignored_files(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Vec<RepoPath>, RepositoryError> {
        let names = self.disposable_ignored_directories(worktree, cancellation)?;
        let names: HashSet<_> = names.iter().map(OsStr::new).collect();
        // Collapse ignored directories first, so target/node_modules need not
        // enumerate hundreds of thousands of disposable artifacts. Without
        // empty directories, Git would leave out an ignored file beside an
        // untracked one.
        let command = self.git_read(
            worktree,
            [
                "-c",
                NO_SPARSE_HINT,
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "--directory",
                "-z",
            ],
        );
        let listed = self.ignored_records(&command, cancellation)?;
        let (directories, mut files): (Vec<_>, Vec<_>) = self
            .without_disposable(worktree, listed, &names, cancellation)?
            .into_iter()
            .partition(|(_, directory)| *directory);
        // Git lists the folders inside an ignored one as well. Expanding the
        // outermost names everything in them.
        let listed: HashSet<&Path> = directories.iter().map(|(path, _)| path.as_path()).collect();
        let directories: Vec<_> = directories
            .iter()
            .map(|(path, _)| path)
            .filter(|path| {
                !path
                    .as_path()
                    .ancestors()
                    .skip(1)
                    .any(|parent| listed.contains(parent))
            })
            .collect();
        // Expand only non-disposable directories, keeping exact file counts
        // and fingerprints rather than treating a whole folder as one file.
        // Small batches also keep ignored-prefix queries below argv limits.
        let mut expanded = Vec::new();
        for batch in directories.chunks(64) {
            let mut arguments: Vec<OsString> = [
                "-c",
                NO_SPARSE_HINT,
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "-z",
                "--",
            ]
            .into_iter()
            .map(OsString::from)
            .collect();
            arguments.extend(batch.iter().map(|path| path.as_os_str().to_owned()));
            expanded.extend(
                self.ignored_records(&self.git_literal_read(worktree, arguments), cancellation)?,
            );
        }
        let expanded = self.without_disposable(worktree, expanded, &names, cancellation)?;
        if let Some((path, _)) = expanded.iter().find(|(_, directory)| *directory) {
            return Err(RepositoryError::InvalidOutput {
                field: "worktree_safety",
                reason: format!(
                    "Cannot inspect all files inside ignored directory {path}; worktree was kept"
                ),
            });
        }
        files.extend(expanded);
        let notable: std::collections::BTreeSet<_> =
            files.into_iter().map(|(path, _)| path).collect();
        if notable.is_empty() {
            return Ok(Vec::new());
        }
        let mut copies = self
            .list_worktrees(worktree, cancellation)
            .ok()
            .and_then(|records| UnchangedCopies::between(worktree, &records))
            .map(UnchangedCopies::remembering);
        Ok(notable
            .into_iter()
            .filter(|path| {
                !copies
                    .as_mut()
                    .is_some_and(|copies| copies.holds(path.as_path(), cancellation))
            })
            .collect())
    }

    /// The paths an ignored-file listing names, and whether each is a directory.
    fn ignored_records(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<Vec<(RepoPath, bool)>, RepositoryError> {
        let output = self.run_checked(command, cancellation)?;
        require_complete_inventory(&output)?;
        nul_fields(&output.stdout, "ignored worktree files")?
            .into_iter()
            .enumerate()
            .filter(|(_, raw)| !raw.is_empty())
            .map(|(index, raw)| {
                let path = repo_path_field(raw, "ignored worktree files", index)?;
                Ok((path, raw.ends_with(b"/")))
            })
            .collect()
    }

    /// `records` without what tools make again: the content of directories by
    /// a disposable name that Git ignores as a whole, and the bytecode Python
    /// keeps in `__pycache__`, which many projects ignore only as `*.pyc`.
    fn without_disposable(
        &self,
        worktree: &Path,
        mut records: Vec<(RepoPath, bool)>,
        names: &HashSet<&OsStr>,
        cancellation: &CancellationToken,
    ) -> Result<Vec<(RepoPath, bool)>, RepositoryError> {
        /// The directories a record is in, innermost first, itself included.
        fn within((path, directory): &(RepoPath, bool)) -> impl Iterator<Item = &Path> {
            path.as_path().ancestors().skip(usize::from(!directory))
        }
        let disposable = |path: &Path| path.file_name().is_some_and(|name| names.contains(name));
        let candidates: HashSet<PathBuf> = records
            .iter()
            .filter(|record| within(record).any(disposable))
            .flat_map(within)
            .filter(|path| !path.as_os_str().is_empty())
            .map(Path::to_owned)
            .collect();
        let whole = self.ignored_as_a_whole(worktree, candidates, cancellation)?;
        records.retain(|record| {
            let path = record.0.as_path();
            let bytecode = !record.1
                && path.extension() == Some(OsStr::new("pyc"))
                && path
                    .parent()
                    .and_then(Path::file_name)
                    .is_some_and(|name| name == "__pycache__" && names.contains(name));
            // A pattern can take a folder back out of an ignored one, as
            // `!build/icons/` does after `build/*`, so every directory up to
            // the disposable one counts.
            !bytecode
                && !within(record)
                    .take_while(|path| whole.contains(*path))
                    .any(disposable)
        });
        Ok(records)
    }

    /// Which `directories` Git ignores whatever is in them: by a pattern for
    /// the directory, for everything in it, or by its own `.gitignore`, as
    /// virtual environments have. Git answers for files that need not exist.
    fn ignored_as_a_whole(
        &self,
        worktree: &Path,
        mut directories: HashSet<PathBuf>,
        cancellation: &CancellationToken,
    ) -> Result<HashSet<PathBuf>, RepositoryError> {
        // Patterns for single files, such as `.*` or `*.log`, don't fit both:
        // some ignore every name without an extension.
        const ANY_FILES: [&str; 2] = ["cagents-any-file", "cagents-any.file"];
        if directories.is_empty() {
            return Ok(directories);
        }
        // `./` keeps a leading `:` from reading as pathspec magic.
        let probes = |directory: &Path| {
            let directory = Path::new(".").join(directory);
            ANY_FILES.map(|name| directory.join(name).into_os_string().into_encoded_bytes())
        };
        let mut input = Vec::new();
        for probe in directories.iter().flat_map(|directory| probes(directory)) {
            input.extend(probe);
            input.push(0);
        }
        // The index has no say in it, and reading a sparse one prints hints.
        let command = self
            .git_read(worktree, ["check-ignore", "--no-index", "-z", "--stdin"])
            .stdin(input);
        let output = self.run(&command, cancellation)?;
        // Exit status 1 means that none is ignored.
        if !output.success && output.exit_code != Some(1) {
            return Err(git_failure(&command, output).into());
        }
        require_complete_inventory(&output)?;
        let ignored: HashSet<_> = nul_fields(&output.stdout, "git check-ignore")?
            .into_iter()
            .collect();
        directories.retain(|directory| {
            probes(directory)
                .iter()
                .all(|probe| ignored.contains(probe.as_slice()))
        });
        // One that holds tracked files is part of the project, whatever the
        // patterns say of new ones, and what else is in it may be somebody's.
        // The index also has the files, and the ignore files, that a sparse
        // checkout leaves out.
        let mut paths = directories
            .iter()
            .enumerate()
            .map(|(index, directory)| {
                let path = directory.as_os_str().as_encoded_bytes();
                repo_path_field(path, "ignored directories", index)
            })
            .collect::<Result<Vec<_>, _>>()?;
        paths.sort();
        for batch in bounded_pathspec_batches(&paths) {
            let arguments = ["-c", NO_SPARSE_HINT, "ls-files", "--cached", "-z", "--"]
                .into_iter()
                .map(OsString::from)
                .chain(batch.iter().map(|path| path.as_os_str().to_owned()));
            let command = self.git_literal_read(worktree, arguments);
            for (tracked, _) in self.ignored_records(&command, cancellation)? {
                for directory in tracked.as_path().ancestors() {
                    directories.remove(directory);
                }
            }
        }
        Ok(directories)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn git(root: &Path, arguments: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(arguments)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    #[test]
    fn ignored_user_data_blocks_but_disposable_directories_and_nested_files_do_not() {
        let Some(_git_fixture) = isolated_git_test(concat!(
            module_path!(),
            "::ignored_user_data_blocks_but_disposable_directories_and_nested_files_do_not"
        )) else {
            return;
        };
        let fixture = super::super::retained_managed_fixture_directory();
        let root = fixture.path();
        git(root, &["init", "-b", "main"]);
        fs::write(
            root.join(".gitignore"),
            ".env\nnode_modules\ntarget/\ncache/\n",
        )
        .unwrap();
        git(root, &["add", ".gitignore"]);
        git(root, &["commit", "-m", "initial"]);
        fs::create_dir_all(root.join("target/nested")).unwrap();
        fs::write(root.join("target/nested/output"), "generated").unwrap();
        let service = RepositoryService::system("git");
        let cancellation = CancellationToken::new();
        assert!(
            service
                .notable_ignored_files(root, &cancellation)
                .unwrap()
                .is_empty()
        );
        fs::write(root.join(".env"), "secret").unwrap();
        assert_eq!(
            service.notable_ignored_files(root, &cancellation).unwrap(),
            vec![RepoPath::from_bytes(b".env").unwrap()]
        );
        fs::remove_file(root.join(".env")).unwrap();
        // A known-disposable directory name is never a disposable regular file.
        fs::write(root.join("node_modules"), "user data").unwrap();
        assert_eq!(
            service.notable_ignored_files(root, &cancellation).unwrap(),
            vec![RepoPath::from_bytes(b"node_modules").unwrap()]
        );
        fs::remove_file(root.join("node_modules")).unwrap();
        fs::create_dir_all(root.join("cache/target/nested")).unwrap();
        fs::write(root.join("cache/target/nested/generated"), "disposable").unwrap();
        assert!(
            service
                .notable_ignored_files(root, &cancellation)
                .unwrap()
                .is_empty()
        );
        fs::write(root.join("cache/data"), "custom").unwrap();
        assert!(
            !service
                .notable_ignored_files(root, &cancellation)
                .unwrap()
                .is_empty()
        );
        let mut names = default_disposable_ignored_directories();
        names.push("cache".into());
        service
            .set_disposable_ignored_directories(root, &names, &cancellation)
            .unwrap();
        assert!(
            service
                .notable_ignored_files(root, &cancellation)
                .unwrap()
                .is_empty()
        );
        // Git sorts a file cache.data before directory cache/. Preserve each
        // record's directory flag before canonical path sorting removes '/'.
        fs::write(
            root.join(".gitignore"),
            ".env\nnode_modules\ntarget/\ncache/\ncache.data\n",
        )
        .unwrap();
        fs::write(root.join("cache.data"), "user data").unwrap();
        names.push("cache.data".into());
        service
            .set_disposable_ignored_directories(root, &names, &cancellation)
            .unwrap();
        assert_eq!(
            service.notable_ignored_files(root, &cancellation).unwrap(),
            vec![RepoPath::from_bytes(b"cache.data").unwrap()]
        );
        assert!(
            service
                .set_disposable_ignored_directories(root, &["../secret".into()], &cancellation)
                .is_err()
        );
    }

    #[test]
    fn a_build_folders_name_covers_only_what_git_ignores_as_a_whole() {
        let Some(_git_fixture) = isolated_git_test(concat!(
            module_path!(),
            "::a_build_folders_name_covers_only_what_git_ignores_as_a_whole"
        )) else {
            return;
        };
        let fixture = super::super::retained_managed_fixture_directory();
        let root = fixture.path();
        let write = |path: &str, content: &str| {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        git(root, &["init", "-b", "main"]);
        write(
            ".gitignore",
            ".env\n.*.local\ntarget/\n/dist/*\n*.pyc\n\
             /assets/build/*\n!/assets/build/icons/\n!/assets/build/keep/\n\
             /programs/**\n!/programs/**/\n!/programs/**/*.*\n",
        );
        write("tracked/build/kept.txt", "tracked");
        write("assets/build/icons/a.png", "tracked");
        write("outside/file", "tracked");
        git(root, &["add", "."]);
        git(root, &["commit", "-m", "initial"]);
        // Ignored as a whole: by name, by everything in it, by itself.
        write("target/.env", "generated");
        write("dist/.env", "generated");
        write(".venv/.gitignore", "*\n");
        write(".venv/bin/python", "generated");
        write("tools/__pycache__/a.pyc", "generated");
        let service = RepositoryService::system("git");
        let notable = || {
            service
                .notable_ignored_files(root, &CancellationToken::new())
                .unwrap()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(notable(), Vec::<String>::new());
        // Only the file is ignored: alone in the folder, deeper, beside a
        // tracked or an untracked file, in a folder taken back out of an
        // ignored one, and by a pattern for hidden files or for names without
        // an extension.
        write("notes/build/untracked.txt", "untracked");
        let made = [
            ":build/build/.env",
            "assets/build/icons/.env",
            "assets/build/keep/.env",
            "build/.env",
            "coverage/.secrets.local",
            "notes/build/.env",
            "programs/build/tool",
            "src/build/deep/.env",
            "tools/__pycache__/.env",
            "tracked/build/.env",
        ];
        for path in made {
            write(path, "secret");
        }
        assert_eq!(notable(), made);
        // Patterns that ignore the folder say nothing of one that holds
        // tracked files, whether they came first or name what to keep.
        write("whole/build/Dockerfile", "tracked");
        git(root, &["add", "--force", "whole/build/Dockerfile"]);
        git(root, &["commit", "-m", "forced"]);
        write(".git/info/exclude", "/whole/build/\n");
        write("whole/build/.env", "secret");
        let made: Vec<_> = made.into_iter().chain(["whole/build/.env"]).collect();
        assert_eq!(notable(), made);
        // Git prints hints when it has to expand a sparse index.
        git(
            root,
            &[
                "sparse-checkout",
                "set",
                "--cone",
                "--sparse-index",
                "assets",
                "tracked",
                "whole",
            ],
        );
        assert!(!root.join("outside").exists());
        assert_eq!(notable(), made);
        // An ignored folder outside the sparse cone makes listing expand it.
        write("outside/.kept.local/deep/plan", "secret");
        write("outside/target/output", "generated");
        let mut outside = notable();
        outside.retain(|path| path.starts_with("outside/"));
        assert_eq!(outside, ["outside/.kept.local/deep/plan"]);
    }

    #[test]
    fn an_unchanged_copy_of_the_main_checkouts_file_is_left_out() {
        let Some(_git_fixture) = isolated_git_test(concat!(
            module_path!(),
            "::an_unchanged_copy_of_the_main_checkouts_file_is_left_out"
        )) else {
            return;
        };
        let fixture = super::super::retained_managed_fixture_directory();
        let root = fixture.path().join("main");
        let worktree = fixture.path().join("linked");
        fs::create_dir(&root).unwrap();
        git(&root, &["init", "-b", "main"]);
        fs::write(root.join(".gitignore"), ".env\nsecrets/\n").unwrap();
        git(&root, &["add", ".gitignore"]);
        git(&root, &["commit", "-m", "initial"]);
        git(&root, &["worktree", "add", worktree.to_str().unwrap()]);
        for checkout in [&root, &worktree] {
            fs::create_dir(checkout.join("secrets")).unwrap();
            for file in [".env", "secrets/key", "secrets/other"] {
                fs::write(checkout.join(file), "secret").unwrap();
            }
        }
        let service = RepositoryService::system("git");
        let notable = |checkout: &Path| {
            service
                .notable_ignored_files(checkout, &CancellationToken::new())
                .unwrap()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(notable(&worktree), Vec::<String>::new());
        // The main checkout's own files are no copies of themselves.
        assert_eq!(notable(&root), [".env", "secrets/key", "secrets/other"]);
        fs::write(worktree.join(".env"), "edited").unwrap();
        fs::remove_file(root.join("secrets/key")).unwrap();
        assert_eq!(notable(&worktree), [".env", "secrets/key"]);
    }

    #[test]
    fn unreadable_inventory_warnings_never_authorize_removal() {
        let Some(_git_fixture) = isolated_git_test(concat!(
            module_path!(),
            "::unreadable_inventory_warnings_never_authorize_removal"
        )) else {
            return;
        };
        use std::os::unix::fs::PermissionsExt;
        // Root bypasses directory permissions. The fw16 validation runs as
        // the ordinary user and exercises each real Git warning below.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let fixture = super::super::retained_managed_fixture_directory();
        let root = fixture.path();
        git(root, &["init", "-b", "main"]);
        fs::write(root.join(".gitignore"), "ignored/\n").unwrap();
        git(root, &["add", ".gitignore"]);
        git(root, &["commit", "-m", "initial"]);
        let service = RepositoryService::system("git");
        let cancel = CancellationToken::new();
        for name in ["ignored", "ignored/locked", "untracked"] {
            let unreadable = root.join(name);
            fs::create_dir_all(&unreadable).unwrap();
            fs::write(unreadable.join("secret"), "preserve").unwrap();
            // Git can return a partial listing and a warning together.
            if name == "ignored/locked" {
                fs::write(root.join("ignored/readable"), "preserve").unwrap();
            }
            fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o300)).unwrap();
            let result = if name == "untracked" {
                service.status_for_removal(root, &cancel).map(|_| ())
            } else {
                service.notable_ignored_files(root, &cancel).map(|_| ())
            };
            fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o700)).unwrap();
            let error = result.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("Git could not inspect every file"),
                "{error}"
            );
            assert_eq!(
                fs::read_to_string(unreadable.join("secret")).unwrap(),
                "preserve"
            );
            fs::remove_dir_all(root.join(if name.starts_with("ignored") {
                "ignored"
            } else {
                "untracked"
            }))
            .unwrap();
        }
        struct LocksAfterCollapsedInventory(PathBuf);
        impl ProcessExecutor for LocksAfterCollapsedInventory {
            fn execute(
                &self,
                command: &CommandSpec,
                cancellation: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                let output = SystemProcessExecutor.execute(command, cancellation)?;
                if command
                    .arguments
                    .iter()
                    .any(|argument| argument == "--directory")
                {
                    assert!(output.success && output.stderr.is_empty());
                    fs::set_permissions(&self.0, fs::Permissions::from_mode(0o300)).unwrap();
                }
                Ok(output)
            }
        }
        // Change permissions after a complete collapsed scan. This forces
        // the production expansion call to receive the real Git warning.
        let locked = root.join("ignored/locked");
        fs::create_dir_all(&locked).unwrap();
        fs::write(locked.join("secret"), "preserve").unwrap();
        let service = RepositoryService::new(
            "git",
            Arc::new(LocksAfterCollapsedInventory(locked.clone())),
        );
        let result = service.notable_ignored_files(root, &cancel);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Git could not inspect every file")
        );
        assert_eq!(
            fs::read_to_string(locked.join("secret")).unwrap(),
            "preserve"
        );
    }
}

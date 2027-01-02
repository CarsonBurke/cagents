use super::*;

/// How long a cancelled push may ask its remotes what they hold.
const CANCELLED_PUSH_CHECK: Duration = Duration::from_secs(3);

/// Whether the destinations of a push hold the commit it sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PushEvidence {
    /// Every one of them.
    Held,
    /// Each was read, and none does.
    Missing,
    /// They differ, or one of them could not be read.
    Unclear,
}

/// The configuration that decides where a repository's branches publish.
#[derive(Default)]
struct PublishingConfig {
    remotes: Vec<RemoteRecord>,
    values: BTreeMap<String, String>,
}

impl PublishingConfig {
    fn remote(&self, branch: &ValidatedBranchName) -> Option<&RemoteRecord> {
        let branch = branch.as_str();
        let selected = self
            .values
            .get(&format!("branch.{branch}.pushremote"))
            .or_else(|| self.values.get("remote.pushdefault"))
            .or_else(|| self.values.get(&format!("branch.{branch}.remote")));
        let named = |name: &str| self.remotes.iter().find(|remote| remote.name == name);
        match selected {
            Some(name) => named(name),
            None => named("origin").or(match self.remotes.as_slice() {
                [only] => Some(only),
                _ => None,
            }),
        }
    }

    /// Whether an `includeIf` can give another checkout other values. Git
    /// lists one whether or not its condition holds here.
    fn is_conditional(&self) -> bool {
        self.values.keys().any(|key| key.starts_with("includeif."))
    }
}

/// The common Git directory `worktree` takes its configuration from, or `None`
/// when it may have some of its own in a `config.worktree`.
fn shared_configuration(worktree: &Path) -> Option<PathBuf> {
    let directories = crate::project_location::git_directories(worktree)?;
    let own = directories.private.join("config.worktree");
    matches!(fs::exists(own), Ok(false)).then_some(directories.common)
}

impl RepositoryService<SystemProcessExecutor> {
    /// Git on this machine. Status reads go through this process's private
    /// index copies once [`PrivateIndexes::enable`] has been called.
    pub fn system(git: impl Into<PathBuf>) -> Self {
        Self {
            indexes: PrivateIndexes::enabled(),
            ..Self::new(git, Arc::new(SystemProcessExecutor)).with_shell_tools()
        }
    }

    /// Reads status through `indexes` rather than this process's own.
    #[doc(hidden)]
    pub fn with_private_indexes(self, indexes: Arc<PrivateIndexes>) -> Self {
        Self {
            indexes: Some(indexes),
            ..self
        }
    }
}

/// A Git read with the same command environment and failure diagnostics as
/// [`RepositoryService`]. Callers supply the query they own.
pub struct GitQuery<'a, E> {
    service: &'a RepositoryService<E>,
    command: CommandSpec,
    /// The index copy the command reads, kept until it has finished.
    copy: Option<Arc<IndexCopy>>,
}

impl<E: ProcessExecutor> GitQuery<'_, E> {
    /// Read only objects already present in a partial clone.
    pub fn local_objects(mut self) -> Self {
        self.command = self.command.env("GIT_NO_LAZY_FETCH", "1");
        self
    }

    /// Read through this process's private copy of `worktree`'s index, if it
    /// has one, instead of `.git/index`. With `refresh`, one is made where that
    /// pays, and Git may rewrite its stale stat data under the copy's own lock,
    /// which a read of the real index must never do.
    pub fn private_index(mut self, worktree: &Path, refresh: bool) -> Self {
        let (command, copy) = self
            .service
            .through_private_index(worktree, self.command, refresh);
        self.command = command;
        self.copy = copy;
        self
    }

    pub fn stdin(mut self, input: impl Into<Vec<u8>>) -> Self {
        self.command = self.command.stdin(input);
        self
    }

    /// Gives up on the command after this long rather than the usual time.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.command = self.command.timeout(timeout);
        self
    }

    pub fn output_limits(mut self, stdout: usize, stderr: usize) -> Self {
        self.command = self.command.output_limits(stdout, stderr);
        self
    }

    pub fn run(self, cancellation: &CancellationToken) -> Result<ProcessOutput, ProcessFailure> {
        let output = self.service.run_checked(&self.command, cancellation);
        drop(self.copy);
        output
    }

    /// For Git predicates, exit status 1 means there was no match.
    pub fn matching(
        self,
        cancellation: &CancellationToken,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        let output = self.service.run(&self.command, cancellation)?;
        drop(self.copy);
        match output.exit_code {
            Some(0) => Ok(Some(output)),
            Some(1) => Ok(None),
            _ => Err(git_failure(&self.command, output)),
        }
    }

    pub fn parse<T>(
        self,
        cancellation: &CancellationToken,
        parser: impl FnOnce(&[u8]) -> Result<T, GitParseError>,
    ) -> Result<T, RepositoryError> {
        let output = self.run(cancellation)?;
        invalid_output(parser(&output.stdout), output)
    }
}

impl<E: ProcessExecutor> RepositoryService<E> {
    pub fn new(git: impl Into<PathBuf>, executor: Arc<E>) -> Self {
        Self {
            git: git.into(),
            executor,
            indexes: None,
            waits_for_hooks: false,
            tool_path: || None,
            accepts_git_directories: true,
        }
    }

    /// Lets a commit, push or continued operation run for as long as its
    /// hooks or the remote take, rather than stopping it at the usual limit.
    /// Only for a caller whose user can cancel it.
    pub fn waits_for_hooks(self) -> Self {
        Self {
            waits_for_hooks: true,
            ..self
        }
    }

    /// Runs changes with the `PATH` a terminal has, once the person's shell
    /// has said it: hooks and filters name tools that only its startup files
    /// add. Only for a service whose Git runs on this computer.
    pub fn with_shell_tools(self) -> Self {
        #[cfg(any(feature = "ui", feature = "host"))]
        {
            Self {
                tool_path: crate::account::probe::shell_tool_path,
                ..self
            }
        }
        // The command line has its terminal's already.
        #[cfg(not(any(feature = "ui", feature = "host")))]
        {
            self
        }
    }

    fn with_tools(&self, command: CommandSpec) -> CommandSpec {
        match (self.tool_path)() {
            Some(path) => command.env("PATH", path),
            None => command,
        }
    }

    /// Construct a read without optional index locks or index refreshes.
    pub fn query<I, S>(&self, repository: &Path, arguments: I) -> GitQuery<'_, E>
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        GitQuery {
            service: self,
            command: self.git_read(repository, arguments),
            copy: None,
        }
    }

    /// `command`, a read of `worktree`, pointed at this process's private
    /// copy of its index, with the copy it must hold until the command
    /// finishes. Without a copy the command reads the real index unchanged.
    ///
    /// With `refresh`, Git may rewrite the copy, so the command gets its
    /// optional locks back, unless Git would also read submodules' status. It
    /// writes the copy whole: a split index would otherwise put a new shared
    /// index file in the checkout's Git directory.
    /// The copy keeps the real index's mtime, which Git's racy-entry check
    /// compares file times against, so the output is the real index's.
    pub(super) fn through_private_index(
        &self,
        worktree: &Path,
        mut command: CommandSpec,
        refresh: bool,
    ) -> (CommandSpec, Option<Arc<IndexCopy>>) {
        // The status Git runs in each populated submodule or other nested
        // repository inherits the optional locks, but not the index file,
        // and would refresh that repository's real index under its lock.
        let skips_nested = command.arguments.iter().any(|argument| {
            argument == "--ignore-submodules=dirty" || argument == "--ignore-submodules=all"
        });
        let copy = self.indexes.as_ref().and_then(|indexes| {
            if refresh {
                indexes.copy_to_refresh(worktree, skips_nested)
            } else {
                indexes.copy(worktree)
            }
        });
        let Some(copy) = copy else {
            return (command, None);
        };
        command = command.env("GIT_INDEX_FILE", copy.path());
        if refresh && (skips_nested || !copy.may_have_gitlinks()) {
            let arguments = &mut command.arguments;
            if let Some(at) = arguments
                .iter()
                .position(|argument| argument == "--no-optional-locks")
            {
                arguments.splice(
                    at..=at,
                    [
                        OsString::from("-c"),
                        OsString::from("core.splitIndex=false"),
                        // Writing the copy would run the repository's
                        // `post-index-change` hook.
                        OsString::from("-c"),
                        OsString::from(git_read::NO_HOOKS),
                    ],
                );
            }
            command = command.env("GIT_OPTIONAL_LOCKS", "1");
        }
        (command, Some(copy))
    }

    /// The query every repository load starts from, in the order
    /// [`Self::discover`] consumes its lines.
    ///
    /// `--show-toplevel` is deliberately absent. It is the one query that is
    /// not valid everywhere a repository can be selected from: run inside a
    /// Git directory it exits 128 with "this operation must be run in a work
    /// tree", and a reopened project hands its common directory —
    /// `<root>/.git` — straight back here, so batching it in failed a Git call
    /// on every single load. `--is-inside-work-tree` answers the same question
    /// from anywhere without failing, so discovery asks all four queries in
    /// one `rev-parse` invocation and resolves the root separately.
    pub fn discovery_commands(&self, selected_path: &Path) -> Vec<CommandSpec> {
        vec![self.git_read(
            selected_path,
            [
                "rev-parse",
                "--path-format=absolute",
                "--is-bare-repository",
                "--is-inside-work-tree",
                "--git-common-dir",
                "--git-dir",
            ],
        )]
    }

    /// The root of the work tree containing `directory`, or configured by
    /// `core.worktree` when `directory` is a Git directory.
    pub fn worktree_root_command(&self, directory: &Path) -> CommandSpec {
        self.git_read(
            directory,
            ["rev-parse", "--path-format=absolute", "--show-toplevel"],
        )
    }

    pub fn worktree_list_command(&self, repository: &Path) -> CommandSpec {
        self.git_read(repository, ["worktree", "list", "--porcelain", "-z"])
    }

    pub fn status_command(&self, worktree: &Path) -> CommandSpec {
        self.status_command_with_untracked(worktree, true)
    }

    pub fn status_command_with_untracked(&self, worktree: &Path, untracked: bool) -> CommandSpec {
        self.git_read(worktree, Self::status_arguments(untracked))
    }

    /// Like [`Self::status_command`], but asks Git for `--untracked-files=normal`
    /// so untracked directories are reported once instead of walked file by file.
    pub fn status_summary_command(&self, worktree: &Path) -> CommandSpec {
        self.git_read(
            worktree,
            Self::status_arguments_with("--untracked-files=normal"),
        )
    }

    pub(super) fn status_arguments(untracked: bool) -> [&'static str; 6] {
        // Every untracked file individually, not just the directory
        // that contains them: staging and discarding act on files.
        Self::status_arguments_with(if untracked {
            "--untracked-files=all"
        } else {
            "--untracked-files=no"
        })
    }

    fn status_arguments_with(untracked: &'static str) -> [&'static str; 6] {
        [
            "status",
            "--porcelain=v2",
            "--branch",
            "--ahead-behind",
            untracked,
            "-z",
        ]
    }

    /// Every file the working tree offers: tracked entries plus untracked ones
    /// that are not ignored, which is exactly what the file tree shows.
    ///
    /// `-t` prefixes each record with a status tag, and that tag is what lets
    /// the two be told apart: `-o` is "others", i.e. untracked, so a combined
    /// list counted as tracked overstates the tracked total by exactly the
    /// number of untracked files. `-z` keeps every path byte-exact.
    pub fn working_files_command(&self, worktree: &Path) -> CommandSpec {
        self.git_read(worktree, ["ls-files", "-tco", "--exclude-standard", "-z"])
    }

    /// Lists ignored files and collapsed folders without walking build trees.
    pub fn ignored_files(
        &self,
        worktree: &Path,
        known_files: &[RepoPath],
        cancellation: &CancellationToken,
    ) -> Result<WorkingFiles, RepositoryError> {
        let output = self.run_checked(
            &self.git_read(
                worktree,
                [
                    "ls-files",
                    "--others",
                    "--ignored",
                    "--exclude-standard",
                    "--directory",
                    "-z",
                ],
            ),
            cancellation,
        )?;
        let parsed = (|| {
            let mut files = WorkingFiles::default();
            for (record, field) in nul_fields(&output.stdout, "git ls-files --ignored")?
                .into_iter()
                .enumerate()
            {
                if field.is_empty() {
                    continue;
                }
                let (name, directory) = field
                    .strip_suffix(b"/")
                    .map_or((field, false), |name| (name, true));
                let path = repo_path_field(name, "git ls-files --ignored", record)?;
                if directory {
                    files.ignored_directories.push(path);
                } else {
                    files.ignored.push(path);
                }
            }
            Ok(files)
        })();
        let mut files = invalid_output(parsed, output)?;
        // A force-tracked child makes Git list an ignored folder's contents
        // instead of the folder itself. Classify their ancestors as well so
        // the folder retains its own ignored styling.
        let candidates: std::collections::BTreeSet<_> = files
            .ignored
            .iter()
            .chain(&files.ignored_directories)
            .chain(known_files)
            .flat_map(|path| path.as_path().ancestors().skip(1))
            .filter(|path| !path.as_os_str().is_empty())
            .collect();
        if !candidates.is_empty() {
            let input: Vec<u8> = candidates
                .into_iter()
                .flat_map(|path| {
                    path.as_os_str()
                        .as_encoded_bytes()
                        .iter()
                        .copied()
                        .chain([0])
                })
                .collect();
            let command = self
                .git_read(worktree, ["check-ignore", "--no-index", "-z", "--stdin"])
                .stdin(input);
            let output = self.run(&command, cancellation)?;
            if !output.success && output.exit_code != Some(1) {
                return Err(git_failure(&command, output).into());
            }
            let parsed = parse_path_list(&output.stdout, "git check-ignore");
            files
                .ignored_directories
                .extend(invalid_output(parsed, output)?);
            files.ignored_directories.sort();
            files.ignored_directories.dedup();
        }
        Ok(files)
    }

    /// What the index of `worktree` tracks, for watching it. Entry modes tell
    /// submodules apart without a `stat` per path.
    pub fn index_paths(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<IndexPaths, RepositoryError> {
        let output = self.run_checked(
            &self.git_read(worktree, ["ls-files", "-s", "-z"]),
            cancellation,
        )?;
        let parsed = parse_index_paths(&output.stdout);
        invalid_output(parsed, output)
    }

    /// Reads remote URLs from configuration rather than parsing `git remote
    /// -v`, whose columns are ambiguous for a URL containing whitespace.
    ///
    /// It also reads what branches were started from ([`created_base`]), which
    /// spares every snapshot a second process.
    pub fn remotes_command(&self, worktree: &Path) -> CommandSpec {
        self.git_read(
            worktree,
            [
                "config",
                "-z",
                "--get-regexp",
                r"^(remote\.|branch\..*\.cagents-base$)",
            ],
        )
    }

    pub fn refs_command(&self, worktree: &Path) -> CommandSpec {
        self.refs_command_over(worktree, &["refs/heads", "refs/remotes"])
    }

    pub(super) fn refs_command_over(&self, worktree: &Path, patterns: &[&str]) -> CommandSpec {
        let mut arguments = vec![
            "for-each-ref",
            // `%00` separates the fields; a ref name can contain neither a
            // NUL nor a newline, so record framing stays unambiguous.
            "--format=%(refname)%00%(objectname)%00%(symref)%00%(upstream)%00%(HEAD)",
        ];
        arguments.extend(patterns);
        self.git_read(worktree, arguments)
    }

    /// Every local and remote-tracking ref in one read, for a caller
    /// deciding which worktrees a shared-ref change can have moved.
    pub fn ref_listing(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<RefListing, RepositoryError> {
        let output = self.run_checked(&self.refs_command(worktree), cancellation)?;
        let parsed = parse_refs(&output.stdout);
        invalid_output(parsed, output)
    }

    /// The listing a shared-ref change is judged against, or `None` when
    /// replace refs rewrite the graph that listing would be judged from:
    /// status and rev-list both honor them, the listing cannot, so no
    /// recorded count can be trusted against it.
    pub fn change_ref_listing(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<RefListing>, RepositoryError> {
        let command =
            self.refs_command_over(worktree, &["refs/heads", "refs/remotes", "refs/replace"]);
        let output = self.run_checked(&command, cancellation)?;
        let replaced = output
            .stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .any(|line| {
                line.split(|byte| *byte == 0)
                    .next()
                    .is_some_and(|name| name.starts_with(b"refs/replace/"))
            });
        if replaced {
            return Ok(None);
        }
        let parsed = parse_refs(&output.stdout);
        invalid_output(parsed, output).map(Some)
    }

    /// How far `head` is ahead of and behind `upstream`, counted once for
    /// that pair rather than as part of a whole status read.
    pub fn ahead_behind(
        &self,
        worktree: &Path,
        head: &Oid,
        upstream: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<(u64, u64), RepositoryError> {
        self.count_ahead_behind(
            self.ahead_behind_command(worktree, head, upstream),
            cancellation,
        )
    }

    /// The same, but counting only commits this repository already has: a
    /// partial clone would otherwise ask its remote for one it lacks.
    pub fn ahead_behind_here(
        &self,
        worktree: &Path,
        head: &Oid,
        upstream: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<(u64, u64), RepositoryError> {
        self.count_ahead_behind(
            self.ahead_behind_command(worktree, head, upstream)
                .env("GIT_NO_LAZY_FETCH", "1"),
            cancellation,
        )
    }

    fn ahead_behind_command(&self, worktree: &Path, head: &Oid, upstream: &Oid) -> CommandSpec {
        let range = format!("{head}...{upstream}");
        self.git_read(
            worktree,
            ["rev-list", "--left-right", "--count", range.as_str()],
        )
    }

    fn count_ahead_behind(
        &self,
        command: CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<(u64, u64), RepositoryError> {
        let output = self.run_checked(&command, cancellation)?;
        let parsed = parse_ahead_behind_counts(&output.stdout);
        invalid_output(parsed, output)
    }

    /// Refuses removing `worktree` while its detached HEAD holds commits that
    /// none of [`Self::keeping_revisions`] contains. Removing the worktree
    /// drops its HEAD, the one thing sure to point at them, so they could be
    /// lost without a word. A worktree on a branch keeps its commits on that
    /// branch and is never refused.
    ///
    /// The count runs from `repository` against the commit Git listed, so it
    /// works for a worktree whose directory is already gone. A count that
    /// fails or times out refuses too: removal is never authorized blind.
    pub fn refuse_losing_detached_commits(
        &self,
        repository: &Path,
        worktree: &WorktreeRecord,
        cancellation: &CancellationToken,
    ) -> Result<(), String> {
        match self.unkept_commits(repository, worktree, cancellation)? {
            None => Ok(()),
            Some((short, count)) => Err(format!(
                "Detached HEAD {short} has {count} commit{} on no branch or tag here, which \
                 deleting the worktree could lose, pushed or not. Keep {} on a branch \
                 first, for example with `git branch NAME {short}`.",
                if count == 1 { "" } else { "s" },
                if count == 1 { "it" } else { "them" },
            )),
        }
    }

    /// The detached HEAD of `worktree`, shortened, and how many commits of its
    /// none of [`Self::keeping_revisions`] contains, when there are any.
    pub(super) fn unkept_commits(
        &self,
        repository: &Path,
        worktree: &WorktreeRecord,
        cancellation: &CancellationToken,
    ) -> Result<Option<(String, u64)>, String> {
        if !worktree.detached {
            return Ok(None);
        }
        let Some(head) = worktree.head_oid.as_deref() else {
            return Err(
                "Git listed this worktree's HEAD as detached without a commit, \
                 so the worktree was kept."
                    .into(),
            );
        };
        let short = head.get(..12).unwrap_or(head);
        let count = self
            .keeping_revisions(repository, cancellation)
            .and_then(|keeping| {
                let command = self
                    .git_read(repository, ["rev-list", "--count", head, "--not"])
                    .args(keeping)
                    .timeout(Duration::from_secs(30))
                    .output_limits(64, 64 * 1024);
                let output = self.run_checked(&command, cancellation)?;
                parse_utf8_line(&output.stdout, "rev-list count")?
                    .parse::<u64>()
                    .map_err(|_| RepositoryError::InvalidOutput {
                        field: "rev-list count",
                        reason: "count is not a number".into(),
                    })
            })
            .map_err(|error| {
                format!(
                    "Could not check whether detached HEAD {short} has commits on no branch \
                     or tag, so the worktree was kept: {error}"
                )
            })?;
        Ok((count > 0).then(|| (short.to_owned(), count)))
    }

    /// Hold the checkout's HEAD writer lock through the final removal check.
    pub fn lock_worktree_head(
        &self,
        worktree: &Path,
        admin: &fs_safety::Root,
        cancellation: &CancellationToken,
    ) -> Result<WorktreeHeadLock, String> {
        let lock = match self
            .ref_storage(worktree, cancellation)
            .map_err(|error| error.to_string())?
        {
            RefStorage::Files => GitFileLock::acquire_beneath(admin, OsStr::new("HEAD"))?,
            RefStorage::Reftable => {
                // The linked worktree's reftable stack owns its HEAD. Git locks
                // the stack list, while the HEAD file is only a placeholder.
                let stack = fs_safety::open_directory_beneath(admin, Path::new("reftable"))
                    .map_err(|error| error.to_string())?;
                GitFileLock::acquire_beneath(&stack, OsStr::new("tables.list"))?
            }
            RefStorage::Unsupported => {
                return Err(
                    "This repository uses an unsupported Git reference storage format, so nothing \
                     was deleted."
                        .into(),
                );
            }
        };
        Ok(WorktreeHeadLock(lock))
    }

    /// The last branch or tag can disappear after the removal preflight.
    /// Keep the approved detached tip outside the checkout's administration.
    pub fn preserve_detached_removal_head(
        &self,
        repository: &Path,
        head: &str,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<(), String> {
        if !is_hex_oid(head) {
            return Err("Git reported an invalid detached worktree HEAD.".into());
        }
        let reference = format!("{REMOVED_WORKTREE_HEADS}{head}");
        let command = self
            .git_mutation(
                repository,
                [
                    "update-ref",
                    "--no-deref",
                    "-m",
                    "cagents: retain detached worktree HEAD before removal",
                    &reference,
                    head,
                ],
            )
            .timeout(timeout);
        self.run_checked(&command, cancellation)
            .map(|_| ())
            .map_err(|error| error.reported_detail())
    }

    /// Line counts for one uncommitted area. The staged form compares HEAD to
    /// the index and also works on an unborn branch, where Git compares against
    /// the empty tree.
    pub fn numstat_command(&self, worktree: &Path, staged: bool) -> CommandSpec {
        let mut arguments = vec![OsString::from("diff")];
        arguments.extend(git_read::PLAIN_DIFF.map(OsString::from));
        if staged {
            arguments.push(OsString::from("--cached"));
        }
        arguments.extend([
            OsString::from("--numstat"),
            OsString::from("-z"),
            OsString::from("--find-renames"),
            OsString::from("--no-color"),
        ]);
        self.git_read(worktree, arguments)
    }

    /// Resolve the current worktree without gathering repository metadata.
    /// Selecting the Git directory itself still uses full discovery to find
    /// its registered checkout.
    pub fn discover_worktree_root(
        &self,
        selected_path: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<PathBuf>, RepositoryError> {
        match self.invocation_worktree(selected_path, cancellation) {
            Ok(root) => Ok(Some(root)),
            Err(error) if cancellation.is_cancelled() => Err(error),
            Err(_) => Ok(self.discover(selected_path, cancellation)?.worktree_root),
        }
    }

    /// [`Self::discover_worktree_root`] for the folder of an opened file,
    /// which nobody named as a repository: a file in a bare repository opens
    /// on its own. One in a checkout's `.git` belongs to the checkout.
    pub fn discover_file_worktree_root(
        &self,
        folder: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<PathBuf>, RepositoryError> {
        Self {
            git: self.git.clone(),
            executor: Arc::clone(&self.executor),
            indexes: self.indexes.clone(),
            waits_for_hooks: self.waits_for_hooks,
            tool_path: self.tool_path,
            accepts_git_directories: folder.file_name() == Some(OsStr::new(".git")),
        }
        .discover_worktree_root(folder, cancellation)
    }

    pub fn discover(
        &self,
        selected_path: &Path,
        cancellation: &CancellationToken,
    ) -> Result<RepositoryInfo, RepositoryError> {
        let commands = self.discovery_commands(selected_path);
        let output = self.run_checked(&commands[0], cancellation)?;
        let lines: Vec<&[u8]> = trim_one_line_ending(&output.stdout)
            .split(|byte| *byte == b'\n')
            .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
            .collect();
        let (bare, inside_work_tree, common_dir, git_dir) =
            if let [bare_line, inside_line, common_line, git_dir_line] = lines.as_slice() {
                let bare = attach_repository_process(parse_bool_line(bare_line, "bare"), &output)?;
                let inside_work_tree = attach_repository_process(
                    parse_bool_line(inside_line, "inside_work_tree"),
                    &output,
                )?;
                let common_dir =
                    attach_repository_process(parse_path_line(common_line, "common_dir"), &output)?;
                let git_dir =
                    attach_repository_process(parse_path_line(git_dir_line, "git_dir"), &output)?;
                (bare, inside_work_tree, common_dir, git_dir)
            } else if lines.len() > 4 {
                // A directory name containing a literal newline splits across
                // lines in the combined query; fall back to separate queries
                // so byte-exact paths are preserved.
                let bare = attach_repository_process(parse_bool_line(lines[0], "bare"), &output)?;
                let inside_work_tree = attach_repository_process(
                    parse_bool_line(lines[1], "inside_work_tree"),
                    &output,
                )?;
                let common_output = self.run_checked(
                    &self.git_read(
                        selected_path,
                        ["rev-parse", "--path-format=absolute", "--git-common-dir"],
                    ),
                    cancellation,
                )?;
                let common_dir = attach_repository_process(
                    parse_path_line(&common_output.stdout, "common_dir"),
                    &common_output,
                )?;
                let git_dir_output = self.run_checked(
                    &self.git_read(
                        selected_path,
                        ["rev-parse", "--path-format=absolute", "--git-dir"],
                    ),
                    cancellation,
                )?;
                let git_dir = attach_repository_process(
                    parse_path_line(&git_dir_output.stdout, "git_dir"),
                    &git_dir_output,
                )?;
                (bare, inside_work_tree, common_dir, git_dir)
            } else {
                return attach_repository_process(
                    Err(RepositoryError::InvalidOutput {
                        field: "discover",
                        reason: format!("expected 4 rev-parse lines, got {}", lines.len()),
                    }),
                    &output,
                );
            };
        // A bare repository has no work tree, so `--show-toplevel` is not
        // asked: it would fail there exactly as it does inside a Git directory.
        let worktree_root = if bare {
            None
        } else {
            Some(if inside_work_tree {
                self.invocation_worktree(selected_path, cancellation)?
            } else {
                // The selected path is the Git directory itself, which has no
                // current work tree to be asked about. The repository still
                // has one, and a non-bare repository must never be rooted at
                // its Git directory: that is what titles a reopened card
                // `.git` and points its file tree at the repository's own
                // metadata.
                self.worktree_root_of(selected_path, &git_dir, cancellation)?
            })
        };
        Ok(RepositoryInfo {
            id: RepositoryId(stable_path_uuid(&common_dir)),
            selected_path: selected_path.to_path_buf(),
            common_dir,
            git_dir,
            worktree_root,
            is_bare: bare,
        })
    }

    /// The work tree a Git directory belongs to, resolved from outside every
    /// work tree.
    ///
    /// `git worktree list` answers from inside a Git directory. Match each
    /// candidate by its Git directory, then ask Git for the actual root: the
    /// main entry can name the metadata directory for a custom Git directory,
    /// while `--show-toplevel` respects `core.worktree`. A linked work tree's
    /// Git directory is `<common>/worktrees/<id>`, and `<id>` cannot be derived
    /// from the work tree's path. Deleted candidates cannot answer and are
    /// skipped; cancellation belongs to the whole request and ends the search.
    pub(super) fn worktree_root_of(
        &self,
        git_directory: &Path,
        git_dir: &Path,
        cancellation: &CancellationToken,
    ) -> Result<PathBuf, RepositoryError> {
        let canonical_git_dir = fs::canonicalize(git_dir).unwrap_or_else(|_| git_dir.to_path_buf());
        for candidate in self.list_worktrees(git_directory, cancellation)? {
            if candidate.bare {
                continue;
            }
            let matches_git_dir =
                if let Some(dirs) = crate::project_location::git_directories(&candidate.path) {
                    dirs.private == canonical_git_dir
                } else {
                    let command = self.git_read(
                        &candidate.path,
                        ["rev-parse", "--path-format=absolute", "--git-dir"],
                    );
                    let output = match self.run_checked(&command, cancellation) {
                        Ok(output) => output,
                        Err(failure) if failure.kind == ProcessFailureKind::Cancelled => {
                            return Err(failure.into());
                        }
                        Err(_) => continue,
                    };
                    let Ok(candidate_git_dir) = parse_path_line(&output.stdout, "git_dir") else {
                        continue;
                    };
                    candidate_git_dir.as_path() == git_dir
                };
            if matches_git_dir {
                let command = self.worktree_root_command(&candidate.path);
                let output = match self.run_checked(&command, cancellation) {
                    Ok(output) => output,
                    Err(failure) if failure.kind == ProcessFailureKind::Cancelled => {
                        return Err(failure.into());
                    }
                    Err(_) => continue,
                };
                return attach_repository_process(
                    parse_path_line(&output.stdout, "worktree_root"),
                    &output,
                );
            }
        }
        // Git knows no way from a `--separate-git-dir` one to its checkout,
        // but that is recorded where the checkout itself was opened.
        crate::project_location::remembered_checkout(git_dir, cancellation).ok_or_else(|| {
            RepositoryError::NoWorkTree {
                git_dir: git_dir.to_path_buf(),
            }
        })
    }

    pub fn list_worktrees(
        &self,
        repository: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Vec<WorktreeRecord>, RepositoryError> {
        let command = self.worktree_list_command(repository);
        let output = self.run_checked(&command, cancellation)?;
        let parsed = parse_worktree_list(&output.stdout);
        match parsed {
            Ok(mut worktrees) => {
                for worktree in &mut worktrees {
                    worktree.created_at_unix_ms = std::fs::metadata(&worktree.path)
                        .ok()
                        .and_then(|metadata| worktree_birth_time(&metadata));
                }
                Ok(worktrees)
            }
            Err(error) => Err(RepositoryError::InvalidGitOutput {
                error,
                process: Box::new(output),
            }),
        }
    }

    /// [`Self::list_worktrees`] by the folders a person works in: a
    /// submodule's main checkout, which Git lists as the directory holding
    /// its data, takes the path of its own folder. So does one made with
    /// `--separate-git-dir`, if `repository` is that folder.
    pub(crate) fn list_checkouts(
        &self,
        repository: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Vec<WorktreeRecord>, RepositoryError> {
        let mut worktrees = self.list_worktrees(repository, cancellation)?;
        // Git lists the main checkout first.
        let key = worktrees
            .first()
            .map(|main| main.path.clone())
            .filter(|path| path.join("HEAD").is_file());
        if let Some(key) = key {
            crate::project_location::resolve_primary_row(
                &mut worktrees,
                repository,
                None,
                &key,
                cancellation,
            );
        }
        Ok(worktrees)
    }

    pub fn status(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<StatusSnapshot, RepositoryError> {
        self.status_with_untracked(worktree, true, cancellation)
    }

    /// Reads the file list and v2 status through the bounded, cancellable executor.
    ///
    /// It runs only `git ls-files` and `git status` and adds no enrichment of its
    /// own: no file contents, line counts, remote queries or ahead/behind
    /// counts. `git status` may still hash changed files to tell whether they
    /// were modified. Each Git command uses
    /// [`MAX_FILE_INVENTORY_OUTPUT_BYTES`]; a process, output-limit or parse
    /// failure returns an error rather than an incomplete inventory.
    ///
    /// When both outputs hash to `previous`, nothing is parsed and the read
    /// reports [`FileInventoryRead::Unchanged`]: a periodic refresh of an idle
    /// worktree then costs two Git reads and a hash rather than a path
    /// allocation for every file in it.
    pub fn file_inventory(
        &self,
        worktree: &Path,
        previous: Option<FileInventoryDigest>,
        cancellation: &CancellationToken,
    ) -> Result<FileInventoryRead, RepositoryError> {
        let files_output = self.run_checked(
            &self
                .working_files_command(worktree)
                .output_limits(MAX_FILE_INVENTORY_OUTPUT_BYTES, DEFAULT_STDERR_LIMIT),
            cancellation,
        )?;
        // `--no-ahead-behind`: a file list has no use for the walk that
        // counts commits against the upstream, and without the counts a
        // fetch changes the digest only when the branch starts or stops
        // matching its upstream.
        let status_output = self
            .query(
                worktree,
                [
                    "status",
                    "--porcelain=v2",
                    "--branch",
                    "--no-ahead-behind",
                    "--untracked-files=all",
                    "-z",
                ],
            )
            .output_limits(MAX_FILE_INVENTORY_OUTPUT_BYTES, DEFAULT_STDERR_LIMIT)
            .private_index(worktree, true)
            .run(cancellation)?;
        let digest = file_inventory_digest(&files_output.stdout, &status_output.stdout);
        if previous == Some(digest) {
            return Ok(FileInventoryRead::Unchanged);
        }
        let files = invalid_output(parse_working_files(&files_output.stdout), files_output)?;
        let status = invalid_output(parse_status(&status_output.stdout), status_output)?;
        Ok(FileInventoryRead::Changed(Box::new(FileInventory {
            files,
            status,
            digest,
        })))
    }

    pub fn status_with_untracked(
        &self,
        worktree: &Path,
        untracked: bool,
        cancellation: &CancellationToken,
    ) -> Result<StatusSnapshot, RepositoryError> {
        self.status_with_output(worktree, untracked, cancellation)
            .map(|(status, _)| status)
    }

    /// Reads a checkout's head, upstream comparison, tracked changes, and
    /// untracked files without descending into untracked directories
    /// (`--untracked-files=normal`). Clears per-path `entries` since only
    /// summary counts are kept, and falls back to tracked changes only when
    /// even the collapsed untracked listing exceeds the output bound.
    pub fn status_summary(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<StatusSnapshot, RepositoryError> {
        let mut status = match self.run_status_command(
            worktree,
            self.status_summary_command(worktree),
            false,
            cancellation,
        ) {
            Ok((status, _)) => status,
            Err(RepositoryError::Process(failure))
                if failure.kind == ProcessFailureKind::OutputLimit =>
            {
                let mut status = self.status_with_untracked(worktree, false, cancellation)?;
                status.untracked_overflow = true;
                status
            }
            Err(error) => return Err(error),
        };
        status.entries.clear();
        Ok(status)
    }

    /// [`Self::status_with_untracked`] with the streaming SHA-256 digest of
    /// the raw status output it parsed.
    pub(super) fn status_with_output(
        &self,
        worktree: &Path,
        untracked: bool,
        cancellation: &CancellationToken,
    ) -> Result<(StatusSnapshot, [u8; 32]), RepositoryError> {
        self.run_status_command(
            worktree,
            self.status_command_with_untracked(worktree, untracked),
            !untracked,
            cancellation,
        )
    }

    fn run_status_command(
        &self,
        worktree: &Path,
        command: CommandSpec,
        untracked_omitted: bool,
        cancellation: &CancellationToken,
    ) -> Result<(StatusSnapshot, [u8; 32]), RepositoryError> {
        let command = command.output_limits(MAX_STREAMED_STATUS_BYTES, DEFAULT_STDERR_LIMIT);
        let (command, copy) = self.through_private_index(worktree, command, true);
        let mut parser = StatusStreamParser::new();
        let streamed =
            self.executor
                .execute_streaming_stdout(&command, cancellation, &mut |chunk| {
                    parser.push_chunk(chunk)
                });
        drop(copy);
        let streamed = streamed?;
        if (!streamed.stopped_early || (parser.has_error() && streamed.output.exit_code.is_some()))
            && !streamed.output.success
        {
            return Err(RepositoryError::Process(git_failure(
                &command,
                streamed.output,
            )));
        }
        let parsed = parser.finish(streamed.stopped_early);
        match parsed {
            Ok((mut status, status_hash)) => {
                status.untracked_omitted = untracked_omitted;
                Ok((status, status_hash))
            }
            Err(error) => Err(RepositoryError::InvalidGitOutput {
                error,
                process: Box::new(streamed.output),
            }),
        }
    }

    /// Everything the source-control surfaces need about one worktree.
    pub fn snapshot(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<RepositorySnapshot, RepositoryError> {
        self.snapshot_with_options(worktree, SnapshotOptions::default(), cancellation)
    }

    /// Collapsed source-control groups do not enumerate or read untracked files.
    /// File browsing can still request the complete working-file list separately.
    pub fn snapshot_with_options(
        &self,
        worktree: &Path,
        options: SnapshotOptions,
        cancellation: &CancellationToken,
    ) -> Result<RepositorySnapshot, RepositoryError> {
        let worktree = physical_worktree(worktree);
        let worktree = worktree.as_ref();
        let listing = self.snapshot_listing(worktree, options, cancellation)?;
        self.complete_snapshot(worktree, listing, cancellation)
    }

    /// [`Self::snapshot_with_options`] for a caller that already holds the
    /// snapshot `previous` describes.
    ///
    /// Status, the file listing, remotes and refs are always read: together
    /// with the identity of every changed file they are what decides whether
    /// anything changed. Only when something did are the two `diff --numstat`
    /// walks run and untracked files read for their line counts, which on a
    /// large change set cost several times the status read itself.
    ///
    /// The digest covers each changed path's inode, size, mode, mtime and
    /// ctime, so rewriting a file that was already modified, which leaves its
    /// status line exactly as it was, still reads as a change. A file written
    /// within [`SNAPSHOT_RACY_WINDOW`] of the read could be written again
    /// within the same timestamp tick, so such a read returns no digest and
    /// the next one is read in full. The window is measured on this
    /// machine's clock, so a network filesystem whose server runs more than
    /// that far behind can defeat it.
    pub fn snapshot_if_changed(
        &self,
        worktree: &Path,
        options: SnapshotOptions,
        previous: Option<&SnapshotDigest>,
        cancellation: &CancellationToken,
    ) -> Result<SnapshotRead, RepositoryError> {
        self.snapshot_if_changed_with_files(worktree, options, previous, true, cancellation)
    }

    /// Like [`Self::snapshot_if_changed`], but when `include_files` is `false`
    /// avoids listing every tracked file path and reads `tracked_count`
    /// directly from `.git/index` when possible (falling back to `ls-files`
    /// for conflicts, split indexes, or sparse checkouts).
    pub fn snapshot_if_changed_with_files(
        &self,
        worktree: &Path,
        options: SnapshotOptions,
        previous: Option<&SnapshotDigest>,
        include_files: bool,
        cancellation: &CancellationToken,
    ) -> Result<SnapshotRead, RepositoryError> {
        let racy_after = std::time::SystemTime::now()
            .checked_sub(SNAPSHOT_RACY_WINDOW)
            .unwrap_or(std::time::UNIX_EPOCH);
        self.snapshot_settled_before_with_files(
            worktree,
            options,
            previous,
            include_files,
            racy_after,
            cancellation,
        )
    }

    /// [`Self::snapshot_if_changed`] trusting the identity of files last
    /// written before `racy_after`.
    #[cfg(test)]
    pub(super) fn snapshot_settled_before(
        &self,
        worktree: &Path,
        options: SnapshotOptions,
        previous: Option<&SnapshotDigest>,
        racy_after: std::time::SystemTime,
        cancellation: &CancellationToken,
    ) -> Result<SnapshotRead, RepositoryError> {
        self.snapshot_settled_before_with_files(
            worktree,
            options,
            previous,
            true,
            racy_after,
            cancellation,
        )
    }

    pub(super) fn snapshot_settled_before_with_files(
        &self,
        worktree: &Path,
        options: SnapshotOptions,
        previous: Option<&SnapshotDigest>,
        include_files: bool,
        racy_after: std::time::SystemTime,
        cancellation: &CancellationToken,
    ) -> Result<SnapshotRead, RepositoryError> {
        let worktree = physical_worktree(worktree);
        let worktree = worktree.as_ref();
        let listing =
            self.snapshot_listing_with_files(worktree, options, include_files, cancellation)?;
        let digest = snapshot_digest(worktree, options, &listing, racy_after);
        if digest.is_some() && digest.as_ref() == previous {
            return Ok(SnapshotRead::Unchanged);
        }
        let snapshot = self.complete_snapshot(worktree, listing, cancellation)?;
        Ok(SnapshotRead::Changed {
            snapshot: Box::new(snapshot),
            digest,
        })
    }

    /// [`Self::snapshot_if_changed`] for a file browser, which also shows
    /// the worktree's ignored entries ([`Self::ignored_files`]). The digest
    /// leaves them out, so they are read on every call, an unchanged one
    /// too, and returned beside the read rather than in its snapshot.
    pub fn browsing_snapshot_if_changed(
        &self,
        worktree: &Path,
        options: SnapshotOptions,
        previous: Option<&SnapshotDigest>,
        cancellation: &CancellationToken,
    ) -> Result<(SnapshotRead, WorkingFiles), RepositoryError> {
        let racy_after = std::time::SystemTime::now()
            .checked_sub(SNAPSHOT_RACY_WINDOW)
            .unwrap_or(std::time::UNIX_EPOCH);
        self.browsing_snapshot_settled_before(worktree, options, previous, racy_after, cancellation)
    }

    /// [`Self::browsing_snapshot_if_changed`] trusting the identity of files
    /// last written before `racy_after`.
    pub(super) fn browsing_snapshot_settled_before(
        &self,
        worktree: &Path,
        options: SnapshotOptions,
        previous: Option<&SnapshotDigest>,
        racy_after: std::time::SystemTime,
        cancellation: &CancellationToken,
    ) -> Result<(SnapshotRead, WorkingFiles), RepositoryError> {
        let worktree = physical_worktree(worktree);
        let worktree = worktree.as_ref();
        let listing = self.snapshot_listing(worktree, options, cancellation)?;
        let digest = snapshot_digest(worktree, options, &listing, racy_after);
        if digest.is_some() && digest.as_ref() == previous {
            let SnapshotFiles::Listed(files) = listing.files else {
                unreachable!("browsing_snapshot_settled_before always requests file paths");
            };
            let parsed = parse_working_files(&files.stdout);
            let known = invalid_output(parsed, files)?;
            let ignored = self.ignored_files(worktree, &known.paths, cancellation)?;
            return Ok((SnapshotRead::Unchanged, ignored));
        }
        let snapshot = self.complete_snapshot(worktree, listing, cancellation)?;
        let ignored = self.ignored_files(worktree, &snapshot.files.paths, cancellation)?;
        Ok((
            SnapshotRead::Changed {
                snapshot: Box::new(snapshot),
                digest,
            },
            ignored,
        ))
    }

    /// The reads that decide whether a snapshot changed, parsed only as far
    /// as finding the changed paths.
    pub(super) fn snapshot_listing(
        &self,
        worktree: &Path,
        options: SnapshotOptions,
        cancellation: &CancellationToken,
    ) -> Result<SnapshotListing, RepositoryError> {
        self.snapshot_listing_with_files(worktree, options, true, cancellation)
    }

    pub(super) fn snapshot_listing_with_files(
        &self,
        worktree: &Path,
        options: SnapshotOptions,
        include_files: bool,
        cancellation: &CancellationToken,
    ) -> Result<SnapshotListing, RepositoryError> {
        // A folder of dependencies nobody ignored holds more files than are
        // worth listing. What Git tracks is still worth showing then.
        let read_status = || -> Result<(StatusSnapshot, [u8; 32]), RepositoryError> {
            match self.status_with_output(worktree, options.untracked_changes, cancellation) {
                Err(RepositoryError::Process(failure))
                    if options.untracked_changes
                        && failure.kind == ProcessFailureKind::OutputLimit =>
                {
                    let (mut status, hash) =
                        self.status_with_output(worktree, false, cancellation)?;
                    status.untracked_overflow = true;
                    Ok((status, hash))
                }
                read => read,
            }
        };
        let tracked_files = || {
            self.run_checked(
                &self
                    .git_read(worktree, ["ls-files", "-tc", "--exclude-standard", "-z"])
                    .output_limits(MAX_FILE_INVENTORY_OUTPUT_BYTES, DEFAULT_STDERR_LIMIT),
                cancellation,
            )
        };
        // Changes shows only so many untracked files, but the list of files
        // holds every one Git could list.
        let unlistable = |status: &StatusSnapshot| {
            status.untracked_overflow
                && (status.untracked_omitted || status.untracked_overflow_at_least)
        };
        let read_operation = || -> Result<Option<InProgressOperation>, RepositoryError> {
            // The panel is still worth showing without it: a failure to read
            // the operation only costs its banner.
            match self.in_progress_operation(worktree, cancellation) {
                Ok(operation) => Ok(operation),
                Err(error) if cancellation.is_cancelled() => Err(error),
                Err(error) => {
                    tracing::warn!(%error, "could not read the operation in progress");
                    Ok(None)
                }
            }
        };
        let remotes_command = self.remotes_command(worktree);

        if self.executor.supports_concurrent_reads() {
            let (status_res, files_res, remotes_res, refs_res, op_res) =
                std::thread::scope(|scope| {
                    let status_handle = scope.spawn(read_status);
                    let files_handle = include_files.then(|| {
                        scope.spawn(|| {
                            if options.untracked_files {
                                match self.run_checked(
                                    &self.working_files_command(worktree),
                                    cancellation,
                                ) {
                                    Err(failure)
                                        if failure.kind == ProcessFailureKind::OutputLimit =>
                                    {
                                        tracked_files().map(|out| (out, true))
                                    }
                                    read => read.map(|out| (out, false)),
                                }
                            } else {
                                tracked_files().map(|out| (out, true))
                            }
                        })
                    });
                    let remotes_handle = scope.spawn(|| self.run(&remotes_command, cancellation));
                    let refs_handle = scope
                        .spawn(|| self.run_checked(&self.refs_command(worktree), cancellation));
                    let op_res = read_operation();
                    (
                        status_handle.join().unwrap(),
                        files_handle.map(|handle| handle.join().unwrap()),
                        remotes_handle.join().unwrap(),
                        refs_handle.join().unwrap(),
                        op_res,
                    )
                });
            let (status, status_hash) = status_res?;
            let files = match files_res {
                Some(res) if unlistable(&status) => match res {
                    Ok((output, true)) => SnapshotFiles::Listed(output),
                    Err(failure) if failure.kind == ProcessFailureKind::Cancelled => {
                        return Err(failure.into());
                    }
                    Ok((_, false)) | Err(_) => SnapshotFiles::Listed(tracked_files()?),
                },
                Some(res) => {
                    let (output, _) = res?;
                    SnapshotFiles::Listed(output)
                }
                None => {
                    if status.dirty.conflicted == 0
                        && let Some(count) = read_index_tracked_count(worktree)
                    {
                        SnapshotFiles::TrackedCount(count)
                    } else {
                        SnapshotFiles::Listed(tracked_files()?)
                    }
                }
            };
            let remotes = remotes_res?;
            let refs = refs_res?;
            let operation = op_res?;
            return Ok(SnapshotListing {
                status,
                status_hash,
                files,
                remotes_command,
                remotes,
                refs,
                operation,
            });
        }

        let (status, status_hash) = read_status()?;
        let files = if !include_files {
            if status.dirty.conflicted == 0
                && let Some(count) = read_index_tracked_count(worktree)
            {
                SnapshotFiles::TrackedCount(count)
            } else {
                SnapshotFiles::Listed(tracked_files()?)
            }
        } else if options.untracked_files && !unlistable(&status) {
            SnapshotFiles::Listed(match self
                .run_checked(&self.working_files_command(worktree), cancellation)
            {
                Err(failure) if failure.kind == ProcessFailureKind::OutputLimit => tracked_files(),
                read => read,
            }?)
        } else {
            SnapshotFiles::Listed(tracked_files()?)
        };
        let remotes = self.run(&remotes_command, cancellation)?;
        let refs = self.run_checked(&self.refs_command(worktree), cancellation)?;
        let operation = read_operation()?;
        Ok(SnapshotListing {
            status,
            status_hash,
            files,
            remotes_command,
            remotes,
            refs,
            operation,
        })
    }

    /// Everything a listing leaves out: line counts and the parsed records.
    pub(super) fn complete_snapshot(
        &self,
        worktree: &Path,
        listing: SnapshotListing,
        cancellation: &CancellationToken,
    ) -> Result<RepositorySnapshot, RepositoryError> {
        let SnapshotListing {
            mut status,
            files,
            remotes_command,
            remotes,
            refs,
            operation,
            ..
        } = listing;
        for (staged, area) in [(true, ChangeArea::Staged), (false, ChangeArea::Unstaged)] {
            if !status.entries.iter().any(|entry| entry.area == area) {
                continue;
            }
            // The unstaged diff compares the working tree against the index,
            // so it hashes racily clean files too unless it reads the copy
            // the status above refreshed.
            let (command, copy) =
                self.through_private_index(worktree, self.numstat_command(worktree, staged), false);
            let output = self.run_checked(&command, cancellation);
            drop(copy);
            let output = output?;
            let parsed = parse_numstat(&output.stdout);
            let records = invalid_output(parsed, output)?;
            merge_numstat(&mut status.entries, area, &records);
        }
        measure_untracked(worktree, &mut status.entries, cancellation);

        let files = match files {
            SnapshotFiles::Listed(files) => {
                let parsed = parse_working_files(&files.stdout);
                invalid_output(parsed, files)?
            }
            SnapshotFiles::TrackedCount(tracked_count) => WorkingFiles {
                tracked_count,
                ..WorkingFiles::default()
            },
        };
        let recorded_base = status
            .branch()
            .and_then(|branch| created_base::recorded_base(&remotes.stdout, branch));
        let remotes = remote_records(&remotes_command, remotes)?;
        let parsed = parse_refs(&refs.stdout);
        let refs = invalid_output(parsed, refs)?;
        let diverged = matches!(
            status.tracking,
            TrackingState::Compared { ahead, behind, .. } if ahead > 0 && behind > 0
        );
        // The refs are read after the status, and a checkout between the two
        // leaves them on different branches, with different upstreams.
        let same_branch = refs
            .local
            .iter()
            .find(|local| local.head)
            .and_then(|local| local.name.as_str().strip_prefix("refs/heads/"))
            == status.branch();
        let branch = status
            .branch()
            .filter(|_| diverged && same_branch)
            .and_then(|name| ValidatedBranchName::parse(name).ok());
        let (upstream_replaced, upstream_others) = match branch {
            Some(branch) => {
                match self.compare_replaced(worktree, &branch, &mut status, &refs, cancellation) {
                    Ok(compared) => compared,
                    Err(error) if cancellation.is_cancelled() => return Err(error),
                    Err(error) => {
                        tracing::warn!(%error, "could not tell whether the branch replaced its upstream");
                        (0, None)
                    }
                }
            }
            None => (0, None),
        };

        let mut snapshot = RepositorySnapshot {
            status,
            files,
            remotes,
            local_refs: refs.local,
            remote_refs: refs.remote,
            remote_heads: refs.remote_heads,
            operation,
            upstream_replaced,
            upstream_others,
            created_base: None,
        };
        if let Some(recorded) = recorded_base {
            snapshot.created_base = match self.created_base(
                worktree,
                &snapshot,
                &recorded,
                cancellation,
            ) {
                Ok(base) => base,
                Err(error) if cancellation.is_cancelled() => return Err(error),
                Err(error) => {
                    tracing::warn!(%error, "could not compare the branch with what it was started from");
                    None
                }
            };
        }
        Ok(snapshot)
    }

    /// [`RepositorySnapshot::upstream_replaced`] and
    /// [`RepositorySnapshot::upstream_others`] of `branch`.
    ///
    /// Where it replaced any, what `status` says of the upstream is counted
    /// again from the commit `refs` has for it. A fetch between the two reads
    /// leaves the older count beside the newer commit, which a person may be
    /// told to replace.
    fn compare_replaced(
        &self,
        worktree: &Path,
        branch: &ValidatedBranchName,
        status: &mut StatusSnapshot,
        refs: &RefListing,
        cancellation: &CancellationToken,
    ) -> Result<(u64, Option<UpstreamOthers>), RepositoryError> {
        let (replaced, had) = self.replaced_upstream(worktree, branch, cancellation)?;
        if replaced == 0 {
            return Ok((0, None));
        }
        let upstream = refs
            .local
            .iter()
            .find(|local| local.head)
            .and_then(|local| local.upstream.as_ref())
            .and_then(|name| refs.remote.iter().find(|remote| remote.name == *name));
        let (
            Some(upstream),
            HeadState::Branch { oid, .. },
            TrackingState::Compared { ahead, behind, .. },
        ) = (upstream, &status.head, &mut status.tracking)
        else {
            return Ok((replaced, None));
        };
        let head =
            Oid::parse_object(oid.clone()).map_err(|error| RepositoryError::InvalidOutput {
                field: "HEAD",
                reason: error.to_string(),
            })?;
        (*ahead, *behind) = self.ahead_behind(worktree, &head, &upstream.oid, cancellation)?;
        /// Telling copies reads what every commit on either side changed.
        const MOST: u64 = 500;
        if *behind <= replaced || *ahead + *behind > MOST {
            return Ok((replaced, None));
        }
        let others = match self.upstream_others(worktree, &head, &upstream.oid, &had, cancellation)
        {
            Ok(others) => others,
            Err(error) if cancellation.is_cancelled() => return Err(error),
            Err(error) => {
                tracing::warn!(%error, "could not tell which commits only the upstream has");
                None
            }
        };
        Ok((replaced, others))
    }

    /// See [`RepositorySnapshot::upstream_others`]; `had` are commits of
    /// `upstream` that the branch replaced.
    fn upstream_others(
        &self,
        worktree: &Path,
        head: &Oid,
        upstream: &Oid,
        had: &[String],
        cancellation: &CancellationToken,
    ) -> Result<Option<UpstreamOthers>, RepositoryError> {
        /// More than this is another line of work, to look through first.
        const FEW: usize = 20;
        let between = format!("{head}...{upstream}");
        let had = had.iter().map(|oid| format!("^{oid}")).collect::<Vec<_>>();
        let read = |options: &[&str], range: &str, had: &[String]| {
            let arguments = options
                .iter()
                .copied()
                .chain([range])
                .chain(had.iter().map(String::as_str));
            self.run_checked(
                &here_and_brief(self.git_read(worktree, arguments)),
                cancellation,
            )
        };
        let theirs = read(
            &[
                "log",
                "--no-show-signature",
                "--right-only",
                "--topo-order",
                "--reverse",
                "--no-renames",
                "--name-only",
                "--format=%x00%H %P",
            ],
            &between,
            &had,
        )?;
        let theirs = String::from_utf8_lossy(&theirs.stdout);
        // Each with the files it changed.
        let mut others = Vec::new();
        for record in theirs.split('\0').skip(1) {
            let mut lines = record.lines();
            let mut commits = lines.next().unwrap_or_default().split_whitespace();
            let Some(commit) = commits.next() else {
                continue;
            };
            // Git can't pick a merge without being told which side of it.
            if commits.count() > 1 {
                return Ok(None);
            }
            let files = lines.filter(|line| !line.is_empty());
            others.push((commit, files.collect::<HashSet<_>>()));
        }
        // Git's own comparison ignores white space, so what it finds is
        // compared again, exactly.
        let marked = read(
            &["rev-list", "--cherry-mark", "--left-right", "--no-merges"],
            &between,
            &had,
        )?;
        let marked = String::from_utf8_lossy(&marked.stdout);
        let alike = marked
            .lines()
            .filter_map(|line| line.strip_prefix('='))
            .collect::<Vec<_>>();
        if !alike.is_empty() {
            let changes = self.exact_changes(worktree, &alike, cancellation)?;
            let right = others
                .iter()
                .map(|(commit, _)| *commit)
                .collect::<HashSet<_>>();
            let ours = alike
                .iter()
                .filter(|commit| !right.contains(*commit))
                .filter_map(|commit| changes.get(*commit))
                .collect::<HashSet<_>>();
            others.retain(|(commit, _)| {
                changes
                    .get(*commit)
                    .is_none_or(|change| !ours.contains(change))
            });
        }
        let unverified = others.len();
        if unverified > 0 {
            // `git cherry-pick -x` says of which commit one is a copy, whatever
            // a conflict made of it.
            let notes = read(
                &[
                    "log",
                    "--no-show-signature",
                    "--no-renames",
                    "--name-only",
                    "--format=%x00%B%x00",
                    "--fixed-strings",
                    "--grep=(cherry picked from commit ",
                ],
                &format!("{upstream}..{head}"),
                &[],
            )?;
            let notes = String::from_utf8_lossy(&notes.stdout);
            let mut copied = HashMap::<&str, HashSet<&str>>::new();
            let mut fields = notes.split('\0').skip(1);
            while let (Some(message), Some(files)) = (fields.next(), fields.next()) {
                let files = files.lines().filter(|line| !line.is_empty());
                for line in message.lines() {
                    if let Some(commit) = line
                        .trim()
                        .strip_prefix("(cherry picked from commit ")
                        .and_then(|rest| rest.strip_suffix(')'))
                    {
                        copied.entry(commit).or_default().extend(files.clone());
                    }
                }
            }
            // A copy that touches none of the files kept nothing of them.
            others.retain(|(commit, files)| {
                copied
                    .get(commit)
                    .is_none_or(|kept| !files.is_empty() && files.is_disjoint(kept))
            });
        }
        let noted = others.len() < unverified;
        if others.len() > FEW {
            return Ok(None);
        }
        let missing = others
            .into_iter()
            .map(|(commit, _)| {
                Oid::parse_object(commit).map_err(|error| RepositoryError::InvalidOutput {
                    field: "log",
                    reason: error.to_string(),
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(Some(UpstreamOthers { missing, noted }))
    }

    /// What each of `commits` changed, to the byte, but not at which line.
    /// One that changed nothing is left out.
    fn exact_changes(
        &self,
        worktree: &Path,
        commits: &[&str],
        cancellation: &CancellationToken,
    ) -> Result<HashMap<String, Vec<u8>>, RepositoryError> {
        let command = here_and_brief(self.git_read(
            worktree,
            [
                "diff-tree",
                "--stdin",
                "--root",
                "-p",
                "--binary",
                "--full-index",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
            ],
        ))
        .output_limits(8 * 1024 * 1024, DEFAULT_STDERR_LIMIT)
        .stdin(format!("{}\n", commits.join("\n")).into_bytes());
        let output = self.run_checked(&command, cancellation)?;
        let mut changes = HashMap::<String, Vec<u8>>::new();
        let mut current = None;
        // A line of a file starts with a space, a sign or a backslash, so none
        // is taken for one of Git's own.
        for line in output.stdout.split_inclusive(|byte| *byte == b'\n') {
            if let Some(commit) = std::str::from_utf8(line.trim_ascii_end())
                .ok()
                .filter(|line| matches!(line.len(), 40 | 64) && commits.contains(line))
            {
                current = Some(changes.entry(commit.to_owned()).or_default());
            } else if let Some(change) = &mut current
                && !line.starts_with(b"index ")
            {
                let line: &[u8] = if line.starts_with(b"@@ ") {
                    b"@@\n"
                } else {
                    line
                };
                change.extend_from_slice(line);
            }
        }
        Ok(changes)
    }

    /// How many commits `branch`'s upstream has that `branch`, the one checked
    /// out, had and no longer has, by the branch's reflog. Any others its
    /// upstream has are someone else's.
    pub fn upstream_replaced(
        &self,
        worktree: &Path,
        branch: &ValidatedBranchName,
        cancellation: &CancellationToken,
    ) -> Result<u64, RepositoryError> {
        self.replaced_upstream(worktree, branch, cancellation)
            .map(|(replaced, _)| replaced)
    }

    /// [`Self::upstream_replaced`], with the commits among them that `branch`
    /// was at. The rest are beneath those.
    fn replaced_upstream(
        &self,
        worktree: &Path,
        branch: &ValidatedBranchName,
        cancellation: &CancellationToken,
    ) -> Result<(u64, Vec<String>), RepositoryError> {
        /// How far back in the reflog to look.
        const MOVES: &str = "--max-count=1000";
        let lines = |arguments: &[&str]| {
            self.run_checked(
                &self.git_read(worktree, arguments.iter().copied()),
                cancellation,
            )
        };
        let theirs = lines(&["rev-list", MOVES, "HEAD..@{upstream}"])?.stdout;
        let theirs: HashSet<_> = theirs.split(|byte| *byte == b'\n').collect();
        let was_at = lines(&["rev-list", "--walk-reflogs", MOVES, &branch.full_ref()])?.stdout;
        let replaced = was_at
            .split(|byte| *byte == b'\n')
            .filter(|oid| !oid.is_empty() && theirs.contains(oid))
            .filter_map(|oid| std::str::from_utf8(oid).ok())
            .collect::<HashSet<_>>();
        if replaced.is_empty() {
            return Ok((0, Vec::new()));
        }
        // The branch was only ever at the last of the commits a pull or a
        // rebase brought, so those beneath it count too.
        let mut arguments = vec!["rev-list", "--count", "^HEAD"];
        arguments.extend(&replaced);
        let count = lines(&arguments)?.stdout;
        let count = std::str::from_utf8(&count)
            .ok()
            .and_then(|count| count.trim().parse().ok())
            .unwrap_or(1);
        Ok((count, replaced.into_iter().map(str::to_owned).collect()))
    }

    /// The remotes configured for one worktree.
    ///
    /// Separate from [`Self::snapshot`] because a caller that only needs to
    /// know whether a repository has a remote at all must not be made to pay
    /// for a status, two numstats, a file listing and a ref walk.
    pub fn remotes(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Vec<RemoteRecord>, RepositoryError> {
        let command = self.remotes_command(worktree);
        let output = self.run(&command, cancellation)?;
        remote_records(&command, output)
    }

    /// The commit HEAD points at, or `None` on an unborn branch.
    pub fn resolve_head(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<Oid>, RepositoryError> {
        self.resolve_optional_revision(worktree, "HEAD", cancellation)
    }

    /// The full symbolic branch named by HEAD, including on an unborn
    /// branch. Detached HEAD returns None without scanning worktree files.
    pub fn symbolic_head(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<ValidatedRefName>, RepositoryError> {
        let command = self.git_read(worktree, ["symbolic-ref", "--quiet", "HEAD"]);
        let output = self.run(&command, cancellation)?;
        if !output.success {
            return if output.exit_code == Some(1) {
                Ok(None)
            } else {
                Err(git_failure(&command, output).into())
            };
        }
        let reference = parse_utf8_line(&output.stdout, "HEAD branch")?;
        ValidatedRefName::parse(reference)
            .map(Some)
            .map_err(|error| RepositoryError::InvalidOutput {
                field: "HEAD branch",
                reason: error.to_string(),
            })
    }

    /// Resolves a revision to a commit id, or `None` when it does not exist.
    ///
    /// `--quiet` makes an unresolvable revision exit 1 with no output, which is
    /// how an unborn branch is distinguished from a broken repository.
    pub(super) fn resolve_optional_revision(
        &self,
        worktree: &Path,
        revision: &str,
        cancellation: &CancellationToken,
    ) -> Result<Option<Oid>, RepositoryError> {
        let command = self
            .git_read(
                worktree,
                [
                    OsString::from("rev-parse"),
                    OsString::from("--verify"),
                    OsString::from("--quiet"),
                    OsString::from("--end-of-options"),
                    format!("{revision}^{{commit}}").into(),
                ],
            )
            .env("GIT_NO_LAZY_FETCH", "1");
        let output = self.run(&command, cancellation)?;
        if !output.success {
            return if output.exit_code == Some(1) {
                Ok(None)
            } else {
                Err(git_failure(&command, output).into())
            };
        }
        let line = parse_utf8_line(&output.stdout, "revision")?;
        Oid::parse_object(line)
            .map(Some)
            .map_err(|error| RepositoryError::InvalidOutput {
                field: "revision",
                reason: error.to_string(),
            })
    }

    /// Looks up an exact ref path without Git's revision-name fallbacks.
    pub(super) fn resolve_exact_ref_oid(
        &self,
        worktree: &Path,
        reference: &str,
        cancellation: &CancellationToken,
    ) -> Result<Oid, RepositoryError> {
        let command = self
            .git_read(
                worktree,
                ["show-ref", "--verify", "--hash", "--", reference],
            )
            .env("GIT_NO_LAZY_FETCH", "1");
        let output = self.run_checked(&command, cancellation)?;
        Oid::parse_object(parse_utf8_line(&output.stdout, "reference_oid")?).map_err(|error| {
            RepositoryError::InvalidOutput {
                field: "reference_oid",
                reason: error.to_string(),
            }
        })
    }

    /// Resolves an exact ref to a commit, distinguishing absence from a Git
    /// failure. Peeling the captured object cannot select a similarly named tag
    /// if the ref disappears between these reads.
    pub(super) fn resolve_optional_ref(
        &self,
        worktree: &Path,
        reference: &str,
        cancellation: &CancellationToken,
    ) -> Result<Option<Oid>, RepositoryError> {
        let command = self
            .git_read(
                worktree,
                ["show-ref", "--verify", "--quiet", "--", reference],
            )
            .env("GIT_NO_LAZY_FETCH", "1");
        let output = self.run(&command, cancellation)?;
        if !output.success {
            return if output.exit_code == Some(1) {
                Ok(None)
            } else {
                Err(git_failure(&command, output).into())
            };
        }
        let oid = self.resolve_exact_ref_oid(worktree, reference, cancellation)?;
        self.resolve_optional_revision(worktree, oid.as_str(), cancellation)
    }

    /// The `git log` page for one history request.
    pub fn history_command(
        &self,
        worktree: &Path,
        start: &Oid,
        page: u32,
        path: Option<&RepoPath>,
    ) -> CommandSpec {
        let skip = u64::from(page) * u64::from(HISTORY_PAGE_SIZE);
        self.log_command(worktree, start, skip, HISTORY_PAGE_SIZE, path)
    }

    fn log_command(
        &self,
        worktree: &Path,
        start: &Oid,
        skip: u64,
        count: u32,
        path: Option<&RepoPath>,
    ) -> CommandSpec {
        let mut arguments = log_arguments();
        arguments.extend([
            format!("--skip={skip}").into(),
            format!("--max-count={count}").into(),
            OsString::from(start.as_str()),
        ]);
        if let Some(path) = path {
            arguments.push(OsString::from("--"));
            arguments.push(path.as_os_str().to_owned());
        }
        self.git_literal_read(worktree, arguments)
    }

    /// One page of history, newest first.
    pub fn history(
        &self,
        request: &HistoryRequest,
        cancellation: &CancellationToken,
    ) -> Result<Vec<CommitSummary>, RepositoryError> {
        let start = match &request.revision {
            // Resolved before walking so that every page of one paging session
            // is taken from the same starting commit, and so that an unborn
            // branch is an empty history rather than a `git log` failure.
            HistoryRevision::Head => match self.resolve_head(&request.worktree, cancellation)? {
                Some(oid) => oid,
                None => return Ok(Vec::new()),
            },
            HistoryRevision::Object { oid } => oid.clone(),
            HistoryRevision::Reference { name } => {
                match self.resolve_optional_revision(
                    &request.worktree,
                    name.as_str(),
                    cancellation,
                )? {
                    Some(oid) => oid,
                    None => return Ok(Vec::new()),
                }
            }
        };
        let command = self.history_command(
            &request.worktree,
            &start,
            request.page,
            request.path.as_ref(),
        );
        let output = self.run_checked(&command, cancellation)?;
        let parsed = parse_history(&output.stdout);
        invalid_output(parsed, output)
    }

    /// The commit `HEAD` names, or with `path` the newest one it reaches that
    /// changed the path. The walk stops there.
    pub fn last_commit(
        &self,
        worktree: &Path,
        path: Option<&RepoPath>,
        cancellation: &CancellationToken,
    ) -> Result<Option<CommitSummary>, RepositoryError> {
        let Some(start) = self.resolve_head(worktree, cancellation)? else {
            return Ok(None);
        };
        let command = self.log_command(worktree, &start, 0, 1, path);
        let output = self.run_checked(&command, cancellation)?;
        let commits: Vec<CommitSummary> = invalid_output(parse_history(&output.stdout), output)?;
        Ok(commits.into_iter().next())
    }

    /// What `head` adds to `base`: the commits it reaches and `base` doesn't,
    /// and the files they change since the two parted. `None` when either
    /// names no commit this repository has, as none is fetched, or the two
    /// have no history in common. Everything is read for the commits the two
    /// named when it began.
    pub fn work_range(
        &self,
        worktree: &Path,
        base: &HistoryRevision,
        head: &HistoryRevision,
        cancellation: &CancellationToken,
    ) -> Result<Option<WorkRange>, RepositoryError> {
        let resolve = |revision: &HistoryRevision| {
            let name = match revision {
                HistoryRevision::Head => return self.resolve_head(worktree, cancellation),
                HistoryRevision::Object { oid } => oid.as_str(),
                HistoryRevision::Reference { name } => name.as_str(),
            };
            self.resolve_optional_revision(worktree, name, cancellation)
        };
        let Some((base, head)) = resolve(base)?.zip(resolve(head)?) else {
            return Ok(None);
        };
        let Some(merge_base) = self.merge_base(worktree, &base, &head, cancellation)? else {
            return Ok(None);
        };
        let entries = self.range_entries(worktree, Some(&merge_base), &head, cancellation)?;
        let mut arguments = log_arguments();
        arguments.extend([
            // Bringing the base up to date is no work of the branch's own.
            OsString::from("--no-merges"),
            format!("--max-count={}", WORK_RANGE_COMMITS + 1).into(),
            format!("{base}..{head}").into(),
        ]);
        let command = self
            .git_literal_read(worktree, arguments)
            .env("GIT_NO_LAZY_FETCH", "1");
        let output = self.run_checked(&command, cancellation)?;
        let parsed = parse_history(&output.stdout);
        let mut commits = invalid_output(parsed, output)?;
        let more_commits = commits.len() > WORK_RANGE_COMMITS;
        commits.truncate(WORK_RANGE_COMMITS);
        let earlier_commits = if more_commits {
            self.earlier_commits(worktree, &base, &head, cancellation)
        } else {
            None
        };
        Ok(Some(WorkRange {
            head,
            merge_base,
            entries,
            commits,
            more_commits,
            earlier_commits,
        }))
    }

    /// How many commits a [`WorkRange`] of `base..head` has beyond those it
    /// lists; `None` past [`WORK_RANGE_COUNTED`], or when Git doesn't say.
    fn earlier_commits(
        &self,
        worktree: &Path,
        base: &Oid,
        head: &Oid,
        cancellation: &CancellationToken,
    ) -> Option<u32> {
        let command = self
            .git_literal_read(
                worktree,
                [
                    "rev-list".to_owned(),
                    "--count".to_owned(),
                    "--no-merges".to_owned(),
                    format!("--max-count={}", WORK_RANGE_COUNTED + 1),
                    format!("{base}..{head}"),
                ],
            )
            .env("GIT_NO_LAZY_FETCH", "1");
        let output = self.run_checked(&command, cancellation).ok()?;
        let counted: usize = std::str::from_utf8(&output.stdout)
            .ok()?
            .trim()
            .parse()
            .ok()?;
        if counted > WORK_RANGE_COUNTED {
            return None;
        }
        u32::try_from(counted.checked_sub(WORK_RANGE_COMMITS)?).ok()
    }

    /// Whether `HEAD` reaches `commit`, `None` for one the repository doesn't
    /// have.
    pub fn in_history(
        &self,
        worktree: &Path,
        commit: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<Option<bool>, RepositoryError> {
        let command = self
            .git_read(
                worktree,
                ["merge-base", "--is-ancestor", commit.as_str(), "HEAD"],
            )
            .env("GIT_NO_LAZY_FETCH", "1");
        let output = self.run(&command, cancellation)?;
        match output.exit_code {
            Some(0) => return Ok(Some(true)),
            Some(1) => return Ok(Some(false)),
            _ => {}
        }
        // Git fails alike for a commit it doesn't have, a branch without
        // commits and anything else.
        let named = self.resolve_optional_revision(worktree, commit.as_str(), cancellation)?;
        if named.is_none() {
            Ok(None)
        } else if self.resolve_head(worktree, cancellation)?.is_none() {
            Ok(Some(false))
        } else {
            Err(git_failure(&command, output).into())
        }
    }

    /// Where the history of two commits parted, if they have any in common.
    pub(super) fn merge_base(
        &self,
        worktree: &Path,
        base: &Oid,
        head: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<Option<Oid>, RepositoryError> {
        let command = self
            .git_read(worktree, ["merge-base", base.as_str(), head.as_str()])
            .env("GIT_NO_LAZY_FETCH", "1");
        let output = self.run(&command, cancellation)?;
        if !output.success {
            return if output.exit_code == Some(1) {
                Ok(None)
            } else {
                Err(git_failure(&command, output).into())
            };
        }
        let line = parse_utf8_line(&output.stdout, "merge_base")?;
        Oid::parse_object(line)
            .map(Some)
            .map_err(|error| RepositoryError::InvalidOutput {
                field: "merge_base",
                reason: error.to_string(),
            })
    }

    /// The merge base of `base_ref` and HEAD, which is what a branch
    /// comparison must diff against: comparing against the base tip would also
    /// show every commit the base gained since this branch left it.
    pub fn resolve_compare_base(
        &self,
        worktree: &Path,
        base_ref: &ValidatedRefName,
        cancellation: &CancellationToken,
    ) -> Result<Oid, RepositoryError> {
        self.resolve_branch_range(worktree, base_ref, cancellation)
            .map(|(_, merge_base, _)| merge_base)
    }

    /// Resolves `(head, merge_base, base_tip)` for an immutable branch diff.
    pub fn resolve_branch_range(
        &self,
        worktree: &Path,
        base_ref: &ValidatedRefName,
        cancellation: &CancellationToken,
    ) -> Result<(Oid, Oid, Oid), RepositoryError> {
        let head =
            self.resolve_head(worktree, cancellation)?
                .ok_or(RepositoryError::InvalidOutput {
                    field: "head",
                    reason: "an unborn branch has nothing to compare".into(),
                })?;
        let base = self
            .resolve_optional_ref(worktree, base_ref.as_str(), cancellation)?
            .ok_or_else(|| RepositoryError::InvalidOutput {
                field: "base_ref",
                reason: format!("{base_ref} does not resolve to a commit"),
            })?;
        let merge_base = self
            .merge_base(worktree, &base, &head, cancellation)?
            .ok_or_else(|| RepositoryError::InvalidOutput {
                field: "merge_base",
                reason: format!("{base_ref} and HEAD have no history in common"),
            })?;
        Ok((head, merge_base, base))
    }

    /// Files that differ between the merge base and HEAD.
    pub fn branch_diff_entries(
        &self,
        worktree: &Path,
        base_ref: &ValidatedRefName,
        cancellation: &CancellationToken,
    ) -> Result<Vec<DiffEntry>, RepositoryError> {
        self.branch_comparison(worktree, base_ref, cancellation)
            .map(|comparison| comparison.entries)
    }

    /// Compares locally resolved immutable commits, without fetching missing
    /// objects. The returned HEAD is the one actually used by both diff reads.
    pub fn branch_comparison(
        &self,
        worktree: &Path,
        base_ref: &ValidatedRefName,
        cancellation: &CancellationToken,
    ) -> Result<BranchComparison, RepositoryError> {
        let (head, merge_base, base_oid) =
            self.resolve_branch_range(worktree, base_ref, cancellation)?;
        let entries = self.range_entries(worktree, Some(&merge_base), &head, cancellation)?;
        Ok(BranchComparison {
            base_ref: base_ref.clone(),
            base_oid,
            head,
            merge_base,
            entries,
        })
    }

    /// Updates the tracking refs of a configured remote using its fetch refspecs.
    ///
    /// Setting `prune` also asks Git to prune stale tracking refs. Otherwise
    /// Git uses its configured pruning policy. A failure or cancellation
    /// carries Git's diagnostics and may leave ref updates already made.
    /// A name shared with a remote group is refused before contacting a remote.
    pub fn fetch(
        &self,
        worktree: &Path,
        remote: &str,
        prune: bool,
        cancellation: &CancellationToken,
    ) -> Result<(), RepositoryError> {
        // A rejected argument or transport diagnostic can contain a URL with
        // credentials. Keep Git's output with the caller.
        let execute = |command: &CommandSpec| self.executor.execute(command, cancellation);
        // Require a configured remote. Fetch itself also accepts URLs, paths
        // and remote groups in this position.
        let lookup = self.git_read(worktree, ["remote", "get-url", "--", remote]);
        execute(&lookup)?.require_success(&lookup.program)?;
        // Git can expand a group even when a configured remote shares its name.
        let groups = self.git_read(
            worktree,
            [
                "config",
                "--null",
                "--name-only",
                "--get-regexp",
                r"^remotes\.",
            ],
        );
        let output = execute(&groups)?;
        if output.exit_code != Some(1) {
            let group_key = format!("remotes.{remote}");
            if output
                .require_success(&groups.program)?
                .stdout
                .split(|byte| *byte == 0)
                .any(|key| key == group_key.as_bytes())
            {
                return Err(RepositoryError::FetchRemoteIsGroup {
                    remote: remote.to_owned(),
                });
            }
        }
        // A fetch can start detached maintenance after updating refs. Keep
        // this operation within the process group the executor can cancel.
        let mut command = self.git_mutation(worktree, ["fetch", "--no-auto-maintenance"]);
        if prune {
            command = command.arg("--prune");
        }
        // How long it takes is the network's to say, as with a push.
        let command = self.running_hooks(command.args(["--", remote]));
        execute(&command)?.require_success(&command.program)?;
        Ok(())
    }

    /// Fetches one pull request's head and base into the private
    /// [`PULL_REQUEST_REF_NAMESPACE`] and resolves the range to review.
    ///
    /// The base is asked for by its commit, which GitHub serves whether or not
    /// a ref still leads to it; see [`PullRequestFetch::base`].
    ///
    /// The fetch names exactly two refspecs and forces only the private refs,
    /// with `--no-tags`, no submodule recursion and no `FETCH_HEAD` write, so
    /// no branch, tag or remote-tracking ref of the user's can move. The empty
    /// `--refmap=` is what keeps the remote-tracking refs still: given a
    /// command-line refspec, Git otherwise also applies the remote's
    /// configured fetch mapping to every ref it transferred, so fetching the
    /// base branch would advance `refs/remotes/<remote>/<base>` as well, and
    /// with it the ahead/behind counts and the expectation an implicit
    /// `--force-with-lease` checks. Both ends come in one fetch, so opening a
    /// pull request waits on one connection to the remote, not two. Fetches
    /// for one repository are serialized process-wide: two review panes
    /// opening at once would otherwise race Git's own ref lock and one of
    /// them would fail for no reason the user can see.
    ///
    /// When the remote now serves another head than [`PullRequestFetch::head`],
    /// the fetch has still updated the private refs, and the caller gets
    /// [`RepositoryError::PullRequestHeadMoved`] rather than a range whose line
    /// numbers no longer match the review comments it was about to anchor.
    pub fn fetch_pull_request_range(
        &self,
        worktree: &Path,
        fetch: &PullRequestFetch,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestRange, RepositoryError> {
        self.fetch_pull_request_range_within(worktree, fetch, None, cancellation)
    }

    /// [`Self::fetch_pull_request_range`], whose fetch may run for `limit`
    /// rather than the usual time.
    pub(super) fn fetch_pull_request_range_within(
        &self,
        worktree: &Path,
        fetch: &PullRequestFetch,
        limit: Option<Duration>,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestRange, RepositoryError> {
        let remote = fetch.remote.as_str();
        let _remote = self.checked_remote(worktree, remote, cancellation)?;
        let (head_ref, base_ref) = pull_request_refs(fetch.number)?;
        let output = self.run_checked(
            &self.git_read(
                worktree,
                ["rev-parse", "--path-format=absolute", "--git-common-dir"],
            ),
            cancellation,
        )?;
        let common_dir = parse_path_line(&output.stdout, "common_dir")?;
        let base_source = fetch.base_source();
        // `fetch_lacks` reads Git's refusals.
        let mut command = self
            .git_mutation(
                worktree,
                [
                    "fetch",
                    "--quiet",
                    "--no-tags",
                    "--no-recurse-submodules",
                    "--no-write-fetch-head",
                    // It could remove the unfinished record of a worktree that
                    // is made meanwhile.
                    "--no-auto-maintenance",
                    "--refmap=",
                    "--end-of-options",
                    remote,
                    &format!("+refs/pull/{}/head:{head_ref}", fetch.number),
                    &format!("+{base_source}:{base_ref}"),
                ],
            )
            .env("LC_ALL", "C");
        if let Some(limit) = limit {
            command = command.timeout(limit);
        }
        let _guard = PULL_REQUEST_FETCH_LOCKS
            .lock_unless_cancelled(&common_dir, cancellation)
            .ok_or_else(|| {
                crate::process::process_failure(
                    &command,
                    ProcessFailureKind::Cancelled,
                    "operation was cancelled before launch",
                    false,
                )
            })?;
        self.run_checked(&command, cancellation)
            .map_err(|failure| {
                if fetch_lacks(&failure, &base_source) {
                    RepositoryError::PullRequestBaseUnavailable {
                        base: fetch.base_label(),
                        failure: Box::new(failure),
                    }
                } else {
                    failure.into()
                }
            })?;
        let resolve = |reference: &ValidatedRefName, field: &'static str| {
            self.resolve_optional_revision(worktree, reference.as_str(), cancellation)?
                .ok_or_else(|| RepositoryError::InvalidOutput {
                    field,
                    reason: format!("{reference} was not written by the fetch"),
                })
        };
        let head = resolve(&head_ref, "pull_request_head")?;
        if head != fetch.head {
            return Err(RepositoryError::PullRequestHeadMoved {
                expected: fetch.head.clone(),
                actual: head,
            });
        }
        let base_tip = resolve(&base_ref, "pull_request_base")?;
        let command = self
            .git_read(worktree, ["merge-base", base_tip.as_str(), head.as_str()])
            .env("GIT_NO_LAZY_FETCH", "1");
        let output = self.run_checked(&command, cancellation)?;
        let line = parse_utf8_line(&output.stdout, "merge_base")?;
        let merge_base =
            Oid::parse_object(line).map_err(|error| RepositoryError::InvalidOutput {
                field: "merge_base",
                reason: error.to_string(),
            })?;
        Ok(PullRequestRange {
            number: fetch.number,
            base_branch: fetch.base_branch.clone(),
            head_mirror: head_ref,
            base_mirror: base_ref,
            head,
            base_tip,
            merge_base,
        })
    }

    /// The range `fetch` names, if this repository has all of it already, as
    /// it does for work done in one of its worktrees. Asks no remote, so it is
    /// for ends the forge named a moment ago. `None` leaves it to
    /// [`Self::fetch_pull_request_range`], also when it can't be told.
    #[doc(hidden)]
    pub fn pull_request_range_here(
        &self,
        worktree: &Path,
        fetch: &PullRequestFetch,
        cancellation: &CancellationToken,
    ) -> Option<PullRequestRange> {
        // A branch's tip here may be behind the remote's.
        let base_tip = fetch.base.as_ref()?;
        self.checked_remote(worktree, &fetch.remote, cancellation)
            .ok()?;
        let (head_ref, base_ref) = pull_request_refs(fetch.number).ok()?;
        let read = |arguments: &[&str]| {
            self.run_checked(
                &self
                    .git_read(worktree, arguments)
                    .env("GIT_NO_LAZY_FETCH", "1"),
                cancellation,
            )
            .ok()
        };
        // As Git's own fetch decides that it needs no objects: both commits
        // and everything they lead to are here.
        read(&[
            "rev-list",
            "--quiet",
            "--objects",
            fetch.head.as_str(),
            base_tip.as_str(),
            "--not",
            "--all",
        ])?;
        let merge_base = read(&["merge-base", base_tip.as_str(), fetch.head.as_str()])?;
        let merge_base =
            Oid::parse_object(parse_utf8_line(&merge_base.stdout, "merge_base").ok()?).ok()?;
        let common_dir = read(&["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
        let common_dir = parse_path_line(&common_dir.stdout, "common_dir").ok()?;
        let _guard = PULL_REQUEST_FETCH_LOCKS.lock_unless_cancelled(&common_dir, cancellation)?;
        // The refs keep the commits here for as long as they are reviewed.
        self.run_checked(
            &self
                .git_mutation(worktree, ["update-ref", "--no-deref", "--stdin"])
                .stdin(format!(
                    "update {head_ref} {}\nupdate {base_ref} {base_tip}\n",
                    fetch.head
                )),
            cancellation,
        )
        .ok()?;
        Some(PullRequestRange {
            number: fetch.number,
            base_branch: fetch.base_branch.clone(),
            head_mirror: head_ref,
            base_mirror: base_ref,
            head: fetch.head.clone(),
            base_tip: base_tip.clone(),
            merge_base,
        })
    }

    /// Deletes the private pull request refs whose number `retain` rejects,
    /// returning the numbers it removed.
    ///
    /// A fetched pair pins its objects against `gc` for as long as it exists,
    /// so a caller that knows which pull requests are still worth reviewing —
    /// typically the open ones — prunes the rest. Refs outside
    /// [`PULL_REQUEST_REF_NAMESPACE`], and anything in it that is not a
    /// `<number>/head` or `<number>/base` pair this application writes, are
    /// never touched.
    pub fn prune_pull_request_refs(
        &self,
        worktree: &Path,
        retain: impl Fn(u64) -> bool,
        cancellation: &CancellationToken,
    ) -> Result<Vec<u64>, RepositoryError> {
        let output = self.run_checked(
            &self.git_read(
                worktree,
                ["rev-parse", "--path-format=absolute", "--git-common-dir"],
            ),
            cancellation,
        )?;
        let common_dir = parse_path_line(&output.stdout, "common_dir")?;
        let _guard = PULL_REQUEST_FETCH_LOCKS.lock(&common_dir);
        let listing = self.run_checked(
            &self.git_read(
                worktree,
                [
                    "for-each-ref",
                    "--format=%(refname)",
                    &format!("{PULL_REQUEST_REF_NAMESPACE}/"),
                ],
            ),
            cancellation,
        )?;
        let listing =
            String::from_utf8(listing.stdout).map_err(|error| RepositoryError::InvalidOutput {
                field: "pull_request_refs",
                reason: error.to_string(),
            })?;
        let mut pruned = Vec::new();
        for name in listing.lines() {
            let Some(number) = pull_request_ref_number(name) else {
                continue;
            };
            if retain(number) {
                continue;
            }
            let reference = ValidatedRefName::parse(name)?;
            self.run_checked(
                &self.git_mutation(
                    worktree,
                    ["update-ref", "-d", "--end-of-options", reference.as_str()],
                ),
                cancellation,
            )?;
            if !pruned.contains(&number) {
                pruned.push(number);
            }
        }
        Ok(pruned)
    }

    /// Files that differ between two commits' trees, with rename detection and
    /// line counts, in the same form the branch and commit listings use.
    pub fn range_diff_entries(
        &self,
        worktree: &Path,
        old: &Oid,
        new: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<Vec<DiffEntry>, RepositoryError> {
        self.range_entries(worktree, Some(old), new, cancellation)
    }

    /// Files a commit changed relative to `parent`, or to the empty tree when
    /// `parent` is `None`.
    pub fn commit_diff_entries(
        &self,
        worktree: &Path,
        oid: &Oid,
        parent: Option<&Oid>,
        cancellation: &CancellationToken,
    ) -> Result<Vec<DiffEntry>, RepositoryError> {
        self.range_entries(worktree, parent, oid, cancellation)
    }

    pub(super) fn range_entries(
        &self,
        worktree: &Path,
        old: Option<&Oid>,
        new: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<Vec<DiffEntry>, RepositoryError> {
        let command = self.range_diff_command(worktree, old, new, "--name-status");
        let output = self.run_checked(&command, cancellation)?;
        let parsed = parse_name_status(&output.stdout);
        let mut entries = invalid_output(parsed, output)?;
        let command = self.range_diff_command(worktree, old, new, "--numstat");
        let output = self.run_checked(&command, cancellation)?;
        let parsed = parse_numstat(&output.stdout);
        let records = invalid_output(parsed, output)?;
        merge_diff_numstat(&mut entries, &records);
        Ok(entries)
    }

    pub(super) fn range_diff_command(
        &self,
        worktree: &Path,
        old: Option<&Oid>,
        new: &Oid,
        format: &str,
    ) -> CommandSpec {
        let mut arguments = vec![
            OsString::from("diff-tree"),
            OsString::from("-r"),
            OsString::from("-z"),
            OsString::from("--no-commit-id"),
            OsString::from("--find-renames"),
            OsString::from("--no-color"),
            OsString::from(format),
        ];
        arguments.extend(git_read::PLAIN_DIFF.map(OsString::from));
        match old {
            Some(old) => {
                arguments.extend([OsString::from(old.as_str()), OsString::from(new.as_str())])
            }
            // `--root` compares a root commit against the empty tree without
            // this service having to know the repository's hash algorithm and
            // therefore its empty-tree id.
            None => arguments.extend([OsString::from("--root"), OsString::from(new.as_str())]),
        }
        self.git_read(worktree, arguments)
            .env("GIT_NO_LAZY_FETCH", "1")
    }

    /// Reads both sides of one path's comparison.
    ///
    /// Blobs are read lazily, one path at a time, because a repository-wide
    /// prefetch would read megabytes the user never looks at.
    pub fn diff(
        &self,
        request: &DiffRequest,
        cancellation: &CancellationToken,
    ) -> Result<DiffContent, RepositoryError> {
        let worktree = request.worktree.as_path();
        let old_path = request.old_path.as_ref().unwrap_or(&request.path);
        match &request.basis {
            DiffBasis::IndexToWorktree => {
                let worktree = physical_worktree(worktree);
                let worktree = worktree.as_ref();
                // Keep the filesystem side on the root observed before Git's
                // index read, even if that pathname is replaced afterward.
                let root = fs_safety::Root::open(worktree);
                let stages = self.index_entries(worktree, old_path, cancellation)?;
                let stage = |number: u8| stages.iter().find(|entry| entry.stage == number);
                let unmerged = stage(0).is_none() && (1..=3).any(|number| stage(number).is_some());
                // The sides are still worth showing when this can't be read:
                // only choosing one isn't offered.
                #[cfg(any(feature = "ui", feature = "host"))]
                let conflict = match &root {
                    Ok(root) if unmerged => self
                        .named_conflict(root, &request.path, &stages, cancellation)
                        .ok()
                        .map(Box::new),
                    _ => None,
                };
                #[cfg(not(any(feature = "ui", feature = "host")))]
                let conflict = None;
                let mut worktree_side = match root {
                    Ok(root) => read_worktree_side(&root, &request.path),
                    Err(error) => DiffSide::Unreadable {
                        reason: error.to_string(),
                    },
                };
                if unmerged {
                    // An unmerged path has no stage 0. Treating that absence as
                    // an empty old side would claim the file was added, so the
                    // three conflict stages are reported instead.
                    return Ok(DiffContent::Unmerged {
                        base: self.entry_side(worktree, stage(1), cancellation)?,
                        ours: self.entry_side(worktree, stage(2), cancellation)?,
                        theirs: self.entry_side(worktree, stage(3), cancellation)?,
                        worktree: worktree_side,
                        conflict,
                    });
                }
                let mut staged = self.entry_side(worktree, stage(0), cancellation)?;
                if let (DiffSide::Text { text: stored, .. }, DiffSide::Text { text: disk, .. }) =
                    (&mut staged, &worktree_side)
                    && let Some(converted) =
                        self.stored_with_crlf(worktree, &request.path, stored, disk, cancellation)?
                {
                    *stored = converted;
                }
                if let (
                    DiffSide::Text {
                        executable: recorded,
                        ..
                    },
                    DiffSide::Text { executable, .. },
                ) = (&staged, &mut worktree_side)
                    && recorded != executable
                    && !self.trusts_file_modes(worktree, cancellation)?
                {
                    *executable = *recorded;
                }
                Ok(DiffContent::Comparison {
                    old: staged,
                    new: worktree_side,
                    old_label: "Index".into(),
                    new_label: "Working tree".into(),
                })
            }
            DiffBasis::HeadToIndex => {
                let old = match self.resolve_head(worktree, cancellation)? {
                    Some(head) => self.tree_side(worktree, &head, old_path, cancellation)?,
                    None => DiffSide::Absent,
                };
                let stages = self.index_entries(worktree, &request.path, cancellation)?;
                let staged = stages.iter().find(|entry| entry.stage == 0);
                Ok(DiffContent::Comparison {
                    old,
                    new: self.entry_side(worktree, staged, cancellation)?,
                    old_label: "HEAD".into(),
                    new_label: "Index".into(),
                })
            }
            DiffBasis::MergeBaseToHead {
                base_ref,
                head,
                merge_base,
            } => Ok(DiffContent::Comparison {
                old: self.tree_side(worktree, merge_base, old_path, cancellation)?,
                new: self.tree_side(worktree, head, &request.path, cancellation)?,
                old_label: format!("{} ({})", base_ref.short_name(), merge_base.short()),
                new_label: format!("HEAD ({})", head.short()),
            }),
            DiffBasis::CommitToParent { oid, parent } => {
                let old = match parent {
                    Some(parent) => self.tree_side(worktree, parent, old_path, cancellation)?,
                    None => DiffSide::Absent,
                };
                Ok(DiffContent::Comparison {
                    old,
                    new: self.tree_side(worktree, oid, &request.path, cancellation)?,
                    old_label: match parent {
                        Some(parent) => parent.short().to_owned(),
                        None => "root commit".into(),
                    },
                    new_label: oid.short().to_owned(),
                })
            }
            DiffBasis::PullRequest {
                number,
                base_ref,
                head,
                merge_base,
            } => Ok(DiffContent::Comparison {
                old: self.tree_side(worktree, merge_base, old_path, cancellation)?,
                new: self.tree_side(worktree, head, &request.path, cancellation)?,
                old_label: format!("{} ({})", base_ref.short_name(), merge_base.short()),
                new_label: format!("#{number} ({})", head.short()),
            }),
            DiffBasis::PullRequestSince { .. } => self.diff(
                &DiffRequest {
                    basis: request.basis.to_read(),
                    ..request.clone()
                },
                cancellation,
            ),
        }
    }

    /// `stored`, which the index has with LF, with the CRLF that `disk` has,
    /// if Git leaves that difference out as `core.autocrlf` or an `eol`
    /// attribute has it do. Every line would read as changed otherwise.
    fn stored_with_crlf(
        &self,
        worktree: &Path,
        path: &RepoPath,
        stored: &str,
        disk: &str,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError> {
        let endings = disk.matches("\r\n").count();
        // The few lines that end otherwise in a file with both do read as changed.
        if endings * 2 <= disk.matches('\n').count()
            || stored.contains('\r')
            || stored.len() + stored.matches('\n').count() > MAX_DIFF_SIDE_BYTES as usize
        {
            return Ok(None);
        }
        let hash = |filter: OsString, text: &str| {
            let arguments = [OsString::from("hash-object"), filter, "--stdin".into()];
            let command = self
                .git_literal_read(worktree, arguments)
                .stdin(text.as_bytes());
            match self.run(&command, cancellation) {
                Ok(output) => Ok(output.success.then_some(output.stdout)),
                Err(failure) if failure.kind == ProcessFailureKind::Cancelled => Err(failure),
                // A clean filter that doesn't end keeps nobody from the diff.
                Err(_) => Ok(None),
            }
        };
        let mut filtered = OsString::from("--path=");
        filtered.push(path.as_os_str());
        let Some(recorded) = hash(filtered, disk)? else {
            return Ok(None);
        };
        let unconverted = hash("--no-filters".into(), &disk.replace("\r\n", "\n"))?;
        Ok((unconverted == Some(recorded)).then(|| stored.replace('\n', "\r\n")))
    }

    /// Whether Git takes a file's own mode for whether it can be run. Where
    /// the file system doesn't keep modes, it leaves that as recorded.
    fn trusts_file_modes(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<bool, RepositoryError> {
        let command = self.git_read(
            worktree,
            ["config", "--type=bool", "--get", "core.fileMode"],
        );
        let output = self.run(&command, cancellation)?;
        Ok(!output.success || output.stdout.trim_ascii() != b"false")
    }

    /// Index entries for exactly one path, including every conflict stage.
    pub(super) fn index_entries(
        &self,
        worktree: &Path,
        path: &RepoPath,
        cancellation: &CancellationToken,
    ) -> Result<Vec<IndexEntry>, RepositoryError> {
        let command = self.git_literal_read(
            worktree,
            [
                OsString::from("ls-files"),
                OsString::from("-s"),
                OsString::from("-z"),
                OsString::from("--"),
                path.as_os_str().to_owned(),
            ],
        );
        let output = self.run_checked(&command, cancellation)?;
        let parsed = parse_index_entries(&output.stdout);
        let entries = invalid_output(parsed, output)?;
        // A pathspec also matches everything beneath a directory of the same
        // name, so only the exact path is kept.
        Ok(entries
            .into_iter()
            .filter(|entry| entry.path == *path)
            .collect())
    }

    pub(super) fn entry_side(
        &self,
        worktree: &Path,
        entry: Option<&IndexEntry>,
        cancellation: &CancellationToken,
    ) -> Result<DiffSide, RepositoryError> {
        match entry {
            Some(entry) => self.object_side(worktree, entry.mode, &entry.oid, cancellation),
            None => Ok(DiffSide::Absent),
        }
    }

    pub(super) fn tree_side(
        &self,
        worktree: &Path,
        revision: &Oid,
        path: &RepoPath,
        cancellation: &CancellationToken,
    ) -> Result<DiffSide, RepositoryError> {
        let command = self.git_literal_read(
            worktree,
            [
                OsString::from("ls-tree"),
                OsString::from("-z"),
                OsString::from(revision.as_str()),
                OsString::from("--"),
                path.as_os_str().to_owned(),
            ],
        );
        let output = self.run_checked(&command, cancellation)?;
        let parsed = parse_tree_entries(&output.stdout);
        let entries = invalid_output(parsed, output)?;
        match entries.into_iter().find(|entry| entry.path == *path) {
            Some(entry) => self.object_side(worktree, entry.mode, &entry.oid, cancellation),
            None => Ok(DiffSide::Absent),
        }
    }

    /// One side read from the object database, classified by its file mode.
    pub(super) fn object_side(
        &self,
        worktree: &Path,
        mode: u32,
        oid: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<DiffSide, RepositoryError> {
        if mode == GITLINK_MODE {
            // A gitlink's object is a commit in another repository, not
            // content this repository can read.
            return Ok(DiffSide::Submodule {
                oid: Some(oid.clone()),
            });
        }
        let command = self
            .git_read(worktree, ["cat-file", "--batch"])
            .stdin(format!("{oid}\n").into_bytes())
            // The header arrives before the content, so even a truncated read
            // still carries the true size and can report oversize precisely.
            .output_limits(
                MAX_DIFF_SIDE_BYTES as usize + BATCH_HEADER_SLACK,
                DEFAULT_STDERR_LIMIT,
            );
        let output = match self.executor.execute(&command, cancellation) {
            Ok(output) if output.success => output,
            Ok(output) => return Err(git_failure(&command, output).into()),
            // An object too large for one side of a comparison is an answer,
            // not a failure, so this one kind is deliberately not logged as
            // one.
            Err(failure) if failure.kind == ProcessFailureKind::OutputLimit => {
                return Ok(DiffSide::Oversize {
                    bytes: batch_header_size(&failure.stdout).unwrap_or(MAX_DIFF_SIDE_BYTES + 1),
                });
            }
            Err(failure) => {
                log_git_failure(&command, &failure);
                return Err(failure.into());
            }
        };
        let parsed = parse_batch_blobs(&output.stdout, "git cat-file --batch");
        let mut objects = invalid_output(parsed, output)?;
        let bytes = match objects.pop() {
            Some(BatchObject::Content(bytes)) => bytes,
            // Git understood itself perfectly well; the object simply is not
            // here. Reporting that as malformed output blamed the wrong thing
            // and hid the only actionable fact, which is that this side of the
            // comparison cannot be read from this repository.
            Some(BatchObject::Missing) => {
                return Ok(DiffSide::Unreadable {
                    reason: format!("{oid} is not in this repository"),
                });
            }
            None => {
                return Err(RepositoryError::InvalidOutput {
                    field: "cat_file_batch",
                    reason: "no object was returned".into(),
                });
            }
        };
        if bytes.len() as u64 > MAX_DIFF_SIDE_BYTES {
            return Ok(DiffSide::Oversize {
                bytes: bytes.len() as u64,
            });
        }
        if mode == SYMLINK_MODE {
            // A symlink's blob is its target, which is a path rather than file
            // content and must keep its bytes.
            return Ok(DiffSide::Symlink {
                target: bytes_to_path(&bytes),
            });
        }
        Ok(classify_bytes(bytes, mode))
    }

    /// Stages exactly these paths with one index write.
    ///
    /// `git add` matches every pathspec against every index entry, which
    /// takes tens of seconds for tens of thousands of selected files; `update-index`
    /// looks each path up directly. `--remove` stages deletions and
    /// `--replace` a file that became a directory or the reverse, as `add -A`
    /// does. Skip-worktree entries are absent by design, so they are left
    /// alone rather than staged as deletions. A path it cannot stage,
    /// such as a plain directory or one beyond a symlink, stops it before the
    /// index is written.
    pub fn stage_command(
        &self,
        worktree: &Path,
        paths: &[RepoPath],
    ) -> Result<CommandSpec, ValidationError> {
        if paths.is_empty() {
            return Err(ValidationError::EmptySelection);
        }
        Ok(self
            .git_literal_mutation(
                worktree,
                [
                    "update-index",
                    "--add",
                    "--remove",
                    "--replace",
                    "--ignore-skip-worktree-entries",
                    "-z",
                    "--stdin",
                ],
            )
            .stdin(pathspec_input(paths)))
    }

    /// True when the index differs from HEAD.
    ///
    /// `git diff --cached --quiet` exits 1 to mean "there are differences", and
    /// works on an unborn branch because Git compares against the empty tree.
    pub fn has_staged_changes(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<bool, RepositoryError> {
        let [no_ext_diff, no_textconv] = git_read::PLAIN_DIFF;
        let command = self.git_read(
            worktree,
            ["diff", no_ext_diff, no_textconv, "--cached", "--quiet"],
        );
        let output = self.run(&command, cancellation)?;
        match output.exit_code {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err(git_failure(&command, output).into()),
        }
    }

    /// True when Git has a merge waiting to be concluded by a commit.
    ///
    /// This is how `git commit` itself decides whether an index identical to
    /// HEAD's tree may still be committed: a merge conflict resolved in
    /// favour of ours leaves nothing staged, and `git status` reports nothing
    /// changed, yet the merge commit is still required and plain `git commit`
    /// still creates it. A cherry-pick or revert gets no such allowance; Git
    /// calls that commit empty and refuses it.
    ///
    /// `MERGE_HEAD` is per-worktree, so its location comes from Git rather
    /// than from an assumed `.git/` layout: a linked worktree keeps it in its
    /// own administrative directory, and every ref backend writes it as a
    /// file.
    pub fn has_pending_merge(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<bool, RepositoryError> {
        let command = self.git_read(worktree, ["rev-parse", "--git-path", "MERGE_HEAD"]);
        let output = self.run_checked(&command, cancellation)?;
        let path = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
        // `--git-path` answers relative to the working directory it ran in,
        // which is the worktree.
        Ok(!path.is_empty() && worktree.join(bytes_to_path(path)).exists())
    }

    /// The merge, rebase, cherry-pick or revert this worktree stopped in, or
    /// `None` when it is in none of them.
    ///
    /// One `rev-parse --git-path` locates the state files, since a linked
    /// worktree keeps them in its own administrative directory, and the rest
    /// is reading those few small files; Git is asked again only while a
    /// cherry-pick or revert may be stopped, to resolve its pseudo-ref. A
    /// rebase is reported ahead of the merge or pick it is replaying, because
    /// `--continue` and `--abort` belong to the rebase. `git am`, which
    /// shares `rebase-apply`, is not one of these operations and is reported
    /// as none.
    pub fn in_progress_operation(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<InProgressOperation>, RepositoryError> {
        self.operation_state(worktree, true, cancellation)
    }

    /// The current sequencer operation, without reading its commit message.
    pub fn operation_kind(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<OperationKind>, RepositoryError> {
        self.operation_state(worktree, false, cancellation)
            .map(|operation| operation.map(|operation| operation.kind))
    }

    /// The step the current sequencer operation is at, of how many, where Git
    /// counts them.
    pub fn operation_progress(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<(u32, u32)>, RepositoryError> {
        self.operation_state(worktree, false, cancellation)
            .map(|operation| operation.and_then(|operation| operation.progress))
    }

    pub(super) fn operation_state(
        &self,
        worktree: &Path,
        read_message: bool,
        cancellation: &CancellationToken,
    ) -> Result<Option<InProgressOperation>, RepositoryError> {
        let mut arguments = vec![OsString::from("rev-parse")];
        for state in OPERATION_STATE_PATHS {
            arguments.push(OsString::from("--git-path"));
            arguments.push(OsString::from(state));
        }
        let command = self.git_read(worktree, arguments);
        let output = self.run_checked(&command, cancellation)?;
        let located: Vec<PathBuf> = output
            .stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| worktree.join(bytes_to_path(line)))
            .collect();
        let [merge_head, rebase_merge, rebase_apply, sequencer, merge_msg] = located.as_slice()
        else {
            return Err(RepositoryError::InvalidOutput {
                field: "git-path",
                reason: format!(
                    "expected {} paths, got {}",
                    OPERATION_STATE_PATHS.len(),
                    located.len()
                ),
            });
        };
        let read_line = |path: &Path| {
            fs::read(path).ok().and_then(|bytes| {
                let line = String::from_utf8_lossy(&bytes).trim().to_owned();
                (!line.is_empty()).then_some(line)
            })
        };
        let read_number = |path: &Path| read_line(path).and_then(|line| line.parse::<u32>().ok());

        let rebase = if rebase_merge.is_dir() {
            Some((
                rebase_merge.join("msgnum"),
                rebase_merge.join("end"),
                rebase_merge,
            ))
        } else if rebase_apply.is_dir() && !rebase_apply.join("applying").exists() {
            Some((
                rebase_apply.join("next"),
                rebase_apply.join("last"),
                rebase_apply,
            ))
        } else {
            None
        };
        let merging = merge_head.exists();
        // A stopped cherry-pick or revert always leaves the message it
        // prepared, so without one there is no pseudo-ref to resolve.
        let picking = if rebase.is_none() && !merging && merge_msg.exists() {
            self.pending_pick(worktree, cancellation)?
        } else {
            None
        };
        let (kind, pending_commit, subject, progress) =
            if let Some((step, steps, directory)) = rebase {
                let subject = read_line(&directory.join("head-name")).map(|name| {
                    name.strip_prefix("refs/heads/")
                        .map_or_else(|| name.clone(), str::to_owned)
                });
                let progress = read_number(&step).zip(read_number(&steps));
                (OperationKind::Rebase, false, subject, progress)
            } else if merging {
                (OperationKind::Merge, true, None, None)
            } else if let Some(kind) = picking {
                (kind, true, None, None)
            } else if sequencer.is_dir() {
                // Between two steps of a sequence: the last pick was committed
                // and `--continue` applies the next. The to-do list says which
                // command the sequence runs; the sequencer spells `revert`
                // out, and its abbreviations are those of `pick`.
                let next = fs::read(sequencer.join("todo")).unwrap_or_default();
                let next = String::from_utf8_lossy(&next);
                let Some(command) = next
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty() && !line.starts_with('#'))
                else {
                    return Ok(None);
                };
                let kind = match command.split_whitespace().next() {
                    Some("revert") => OperationKind::Revert,
                    _ => OperationKind::CherryPick,
                };
                (kind, false, None, None)
            } else {
                return Ok(None);
            };

        let message = match (read_message, kind) {
            (false, _) => None,
            // The stopped commit's message, with the conflict list Git
            // appends to it as comments.
            (true, OperationKind::Rebase) => {
                self.prepared_message(worktree, &rebase_merge.join("message"), cancellation)?
            }
            (true, _) if pending_commit => {
                self.prepared_message(worktree, merge_msg, cancellation)?
            }
            (true, _) => None,
        };
        // A cherry-pick or revert is named by the commit it applies, whose
        // subject opens the message Git prepared from it.
        let subject = subject.or_else(|| {
            matches!(kind, OperationKind::CherryPick | OperationKind::Revert)
                .then(|| message.as_deref()?.lines().next().map(str::to_owned))
                .flatten()
        });
        let extra_changed_files = if read_message {
            self.extra_changed_files_for_operation(worktree, kind, cancellation)
                .unwrap_or(0)
        } else {
            0
        };
        Ok(Some(InProgressOperation {
            kind,
            pending_commit,
            sequence: matches!(kind, OperationKind::CherryPick | OperationKind::Revert)
                && sequencer.is_dir(),
            subject,
            progress,
            message,
            extra_changed_files,
        }))
    }

    /// The tree beyond which changes in a worktree stopped in `kind` may be
    /// the user's, or `None` where `HEAD` has no commit.
    ///
    /// `AUTO_MERGE` tells the operation's own changes from the user's, but
    /// `git stash pop` writes it too, with the user's changes in it, and some
    /// strategies leave an old one behind. It is the base only when this stop
    /// is shown to have written it, else `HEAD` is: that counts the operation's
    /// own changes as the user's, but never the other way around.
    pub fn operation_base(
        &self,
        worktree: &Path,
        kind: OperationKind,
        cancellation: &CancellationToken,
    ) -> Result<Option<OperationBase>, RepositoryError> {
        let tree = |name: &str| -> Result<Option<String>, RepositoryError> {
            let command = self.git_read(worktree, ["rev-parse", "-q", "--verify", name]);
            let output = self.run(&command, cancellation)?;
            Ok(output
                .success
                .then(|| String::from_utf8_lossy(output.stdout.trim_ascii()).into_owned()))
        };
        let Some(head) = tree("HEAD^{tree}")? else {
            return Ok(None);
        };
        if let Some(applied) = self.commit_applied_by_auto_merge(worktree, kind, cancellation)?
            && let Some(auto_merge) = tree("AUTO_MERGE^{tree}")?
            && self.changes_only_what_was_applied(
                worktree,
                kind,
                &applied,
                [&head, &auto_merge],
                cancellation,
            )?
        {
            return Ok(Some(OperationBase {
                tree: auto_merge,
                left_by_operation: true,
            }));
        }
        Ok(Some(OperationBase {
            tree: head,
            left_by_operation: false,
        }))
    }

    /// The commit that `kind` stopped at applying, if `AUTO_MERGE` was last
    /// written before Git recorded the stop. Git records it right after
    /// merging, so what anyone runs afterwards writes a newer `AUTO_MERGE`.
    fn commit_applied_by_auto_merge(
        &self,
        worktree: &Path,
        kind: OperationKind,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError> {
        let stop = match kind {
            OperationKind::Merge => "MERGE_HEAD",
            OperationKind::CherryPick => "CHERRY_PICK_HEAD",
            OperationKind::Revert => "REVERT_HEAD",
            OperationKind::Rebase => "rebase-merge/stopped-sha",
        };
        let command = self.git_read(
            worktree,
            [
                "rev-parse",
                "--git-path",
                "AUTO_MERGE",
                "--git-path",
                stop,
                "--git-path",
                "rebase-merge/done",
            ],
        );
        let output = self.run_checked(&command, cancellation)?;
        let located: Vec<PathBuf> = output
            .stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| worktree.join(bytes_to_path(line)))
            .collect();
        let [auto_merge, stop, done] = located.as_slice() else {
            return Ok(None);
        };
        let written_at = |path: &Path| path.metadata().and_then(|found| found.modified()).ok();
        let (Some(merged_at), Some(stopped_at)) = (written_at(auto_merge), written_at(stop)) else {
            return Ok(None);
        };
        // Where files carry whole seconds, one second doesn't tell the order.
        let whole_second = merged_at
            .duration_since(std::time::UNIX_EPOCH)
            .is_ok_and(|since| since.subsec_nanos() == 0);
        if merged_at > stopped_at || (merged_at == stopped_at && whole_second) {
            return Ok(None);
        }
        // A rebase lists a step as done before it applies it, so an older
        // `AUTO_MERGE` is an earlier step's.
        if kind == OperationKind::Rebase
            && written_at(done).is_none_or(|begun_at| merged_at < begun_at)
        {
            return Ok(None);
        }
        // Merging several branches names several commits.
        Ok(fs::read_to_string(stop)
            .ok()
            .map(|commit| commit.trim().to_owned())
            .filter(|commit| {
                !commit.is_empty() && commit.bytes().all(|byte| byte.is_ascii_hexdigit())
            }))
    }

    /// Whether `merged` differs from `head` only in files that `applied`
    /// changes. An `AUTO_MERGE` from before the operation doesn't. Where a
    /// rename moved a change to another file, this says no as well.
    fn changes_only_what_was_applied(
        &self,
        worktree: &Path,
        kind: OperationKind,
        applied: &str,
        [head, merged]: [&str; 2],
        cancellation: &CancellationToken,
    ) -> Result<bool, RepositoryError> {
        let command = if kind == OperationKind::Merge {
            self.git_read(worktree, ["merge-base", "--all", "HEAD", applied])
        } else {
            self.git_read(worktree, ["rev-parse", &format!("{applied}^@")])
        };
        let output = self.run(&command, cancellation)?;
        let bases = String::from_utf8_lossy(&output.stdout);
        let mut bases = bases.lines();
        let (true, Some(base), None) = (output.success, bases.next(), bases.next()) else {
            return Ok(false);
        };
        let changed = |from: &str, to: &str| -> Result<_, RepositoryError> {
            let command = self
                .git_read(
                    worktree,
                    [
                        "diff-tree",
                        "-r",
                        "-z",
                        "--name-only",
                        "--no-renames",
                        "--ignore-submodules=none",
                        from,
                        to,
                    ],
                )
                .output_limits(MAX_FILE_INVENTORY_OUTPUT_BYTES, DEFAULT_STDERR_LIMIT);
            let listed = self.run_checked(&command, cancellation)?.stdout;
            Ok(listed
                .split(|byte| *byte == 0)
                .filter(|path| !path.is_empty())
                .map(<[u8]>::to_vec)
                .collect::<std::collections::HashSet<_>>())
        };
        Ok(changed(head, merged)?.is_subset(&changed(base, applied)?))
    }

    /// Counts the files with staged or unstaged changes beyond
    /// [`Self::operation_base`].
    fn extra_changed_files_for_operation(
        &self,
        worktree: &Path,
        kind: OperationKind,
        cancellation: &CancellationToken,
    ) -> Result<u32, RepositoryError> {
        let Some(base) = self.operation_base(worktree, kind, cancellation)? else {
            return Ok(0);
        };
        let mut paths = std::collections::HashSet::<Vec<u8>>::new();
        for compared in [&["diff"][..], &["diff", "--cached"]] {
            let command = self
                .git_read(worktree, compared)
                .args([
                    "--no-ext-diff",
                    "--no-textconv",
                    "--name-only",
                    "--no-renames",
                    // Aborting leaves the files in submodules alone.
                    "--ignore-submodules=dirty",
                    "--diff-filter=ACDMRT",
                    "-z",
                    &base.tree,
                    "--",
                ])
                .output_limits(MAX_FILE_INVENTORY_OUTPUT_BYTES, DEFAULT_STDERR_LIMIT);
            let output = self.run_checked(&command, cancellation)?;
            paths.extend(
                output
                    .stdout
                    .split(|byte| *byte == 0)
                    .filter(|entry| !entry.is_empty())
                    .map(<[u8]>::to_vec),
            );
        }
        // Older Git (e.g. 2.43) can still report unmerged index entries in
        // `git diff AUTO_MERGE`. Those that match the operation's own stopped
        // state aren't counted as extra edits.
        if base.left_by_operation && !paths.is_empty() {
            let unmerged_command = self
                .git_literal_read(worktree, ["ls-files", "--unmerged", "-z"])
                .output_limits(MAX_FILE_INVENTORY_OUTPUT_BYTES, DEFAULT_STDERR_LIMIT);
            let unmerged = self.run_checked(&unmerged_command, cancellation)?;
            let mut unmerged_in_paths: Vec<Vec<u8>> = unmerged
                .stdout
                .split(|byte| *byte == 0)
                .filter_map(|record| {
                    let tab = record.iter().position(|byte| *byte == b'\t')?;
                    Some(record[tab + 1..].to_vec())
                })
                .filter(|path| paths.contains(path))
                .collect();
            unmerged_in_paths.dedup();
            if !unmerged_in_paths.is_empty() {
                let entries = self.ls_tree_entries(worktree, &base.tree, cancellation)?;
                for path in unmerged_in_paths {
                    if self.worktree_matches_tree_entry(
                        worktree,
                        &path,
                        entries.get(&path),
                        cancellation,
                    )? {
                        paths.remove(&path);
                    }
                }
            }
        }
        Ok(u32::try_from(paths.len()).unwrap_or(u32::MAX))
    }

    fn ls_tree_entries(
        &self,
        worktree: &Path,
        tree_ish: &str,
        cancellation: &CancellationToken,
    ) -> Result<std::collections::HashMap<Vec<u8>, (Vec<u8>, Vec<u8>)>, RepositoryError> {
        let command = self
            .git_read(worktree, ["ls-tree", "-r", "-z", "--full-tree", tree_ish])
            .output_limits(MAX_FILE_INVENTORY_OUTPUT_BYTES, DEFAULT_STDERR_LIMIT);
        let output = self.run_checked(&command, cancellation)?;
        let mut entries = std::collections::HashMap::new();
        for record in output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|record| !record.is_empty())
        {
            let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
                continue;
            };
            let mut header = record[..tab].split(|byte| *byte == b' ');
            let (Some(mode), Some(_kind), Some(oid)) =
                (header.next(), header.next(), header.next())
            else {
                continue;
            };
            entries.insert(record[tab + 1..].to_vec(), (mode.to_vec(), oid.to_vec()));
        }
        Ok(entries)
    }

    fn worktree_matches_tree_entry(
        &self,
        worktree: &Path,
        path: &[u8],
        expected: Option<&(Vec<u8>, Vec<u8>)>,
        cancellation: &CancellationToken,
    ) -> Result<bool, RepositoryError> {
        #[cfg(unix)]
        let rel = Path::new(<OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(path));
        #[cfg(not(unix))]
        let rel = match std::str::from_utf8(path) {
            Ok(text) => Path::new(text),
            Err(_) => return Ok(false),
        };
        let full = worktree.join(rel);
        match std::fs::symlink_metadata(&full) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(expected.is_none()),
            Err(_) => Ok(false),
            Ok(meta) if meta.is_file() => {
                let Some((mode, expected_oid)) = expected else {
                    return Ok(false);
                };
                if mode != b"100644" && mode != b"100755" {
                    return Ok(false);
                }
                let command = self.git_literal_read(
                    worktree,
                    [OsStr::new("hash-object"), OsStr::new("--"), rel.as_os_str()],
                );
                let output = self.run(&command, cancellation)?;
                Ok(output.success && output.stdout.trim_ascii() == expected_oid.as_slice())
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                let Some((mode, expected_oid)) = expected else {
                    return Ok(false);
                };
                if mode != b"120000" {
                    return Ok(false);
                }
                let Ok(target) = std::fs::read_link(&full) else {
                    return Ok(false);
                };
                #[cfg(unix)]
                let bytes =
                    <OsStr as std::os::unix::ffi::OsStrExt>::as_bytes(target.as_os_str()).to_vec();
                #[cfg(not(unix))]
                let bytes = target.to_string_lossy().into_owned().into_bytes();
                let command = self
                    .git_read(worktree, ["hash-object", "--stdin"])
                    .stdin(bytes);
                let output = self.run(&command, cancellation)?;
                Ok(output.success && output.stdout.trim_ascii() == expected_oid.as_slice())
            }
            Ok(_) => Ok(false),
        }
    }

    /// The cherry-pick or revert whose pseudo-ref Git holds, resolved
    /// through Git so the reftable backend, which keeps no file for it, is
    /// read too.
    pub(super) fn pending_pick(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<OperationKind>, RepositoryError> {
        let command = self
            .git_read(worktree, ["cat-file", "--batch-check=%(objecttype)"])
            .stdin(b"CHERRY_PICK_HEAD\nREVERT_HEAD\n".to_vec());
        let output = self.run_checked(&command, cancellation)?;
        let mut answers = output.stdout.split(|byte| *byte == b'\n');
        // Each line is the object's type, or `<name> missing`.
        let resolved = |answer: Option<&[u8]>| answer == Some(b"commit".as_slice());
        Ok(if resolved(answers.next()) {
            Some(OperationKind::CherryPick)
        } else if resolved(answers.next()) {
            Some(OperationKind::Revert)
        } else {
            None
        })
    }

    /// A message Git prepared, `MERGE_MSG` or a stopped rebase step's, as
    /// the commit it prepares would record it: Git's own `stripspace`
    /// removes the conflict list and every other comment line, honouring the
    /// repository's `core.commentChar`.
    pub(super) fn prepared_message(
        &self,
        worktree: &Path,
        path: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError> {
        let Some(message) = read_bounded_message(path) else {
            return Ok(None);
        };
        let command = self
            .git_read(worktree, ["stripspace", "--strip-comments"])
            .stdin(message.into_bytes());
        let output = self.run_checked(&command, cancellation)?;
        let message = String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_owned();
        Ok((!message.is_empty()).then_some(message))
    }

    /// The conflicted paths in `selection` whose working-tree file still
    /// holds a conflict marker; see [`scan_conflict_markers`].
    ///
    /// Only an unmerged path is scanned. A resolved or ordinary file may
    /// legitimately contain marker-like lines, such as a test fixture or this
    /// very documentation, and staging it is not resolving a conflict. Each
    /// is scanned for markers of the width its `conflict-marker-size`
    /// attribute gives, which is the width Git wrote.
    pub fn conflict_marker_paths(
        &self,
        worktree: &Path,
        selection: &[PathSelection],
        cancellation: &CancellationToken,
    ) -> Result<Vec<RepoPath>, RepositoryError> {
        let worktree = physical_worktree(worktree);
        self.scan_worktree_conflict_markers(&worktree, selection, cancellation)
    }

    #[doc(hidden)]
    pub fn scan_worktree_conflict_markers(
        &self,
        worktree: &Path,
        selection: &[PathSelection],
        cancellation: &CancellationToken,
    ) -> Result<Vec<RepoPath>, RepositoryError> {
        // Unmerged entries are few even in a large index, so they are listed
        // whole rather than matched against a long selection.
        let command = self.git_literal_read(worktree, ["ls-files", "--unmerged", "-z"]);
        let output = self.run_checked(&command, cancellation)?;
        if output.stdout.is_empty() {
            return Ok(Vec::new());
        }
        let unmerged: HashSet<&[u8]> = output
            .stdout
            .split(|byte| *byte == 0)
            .filter_map(|record| record.splitn(2, |byte| *byte == b'\t').nth(1))
            .collect();
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        for entry in selection {
            let path = &entry.path;
            if unmerged.contains(path.as_bytes()) && seen.insert(path) {
                candidates.push(path);
            }
        }
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let widths = self.conflict_marker_sizes(worktree, &candidates, cancellation)?;
        let root = fs_safety::Root::open(worktree)
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        let mut marked = Vec::new();
        for path in candidates {
            // A conflict that deleted the file on one side may leave no
            // file at all, and a symlink or directory holds no text.
            let Ok(metadata) = fs_safety::metadata_beneath(&root, path.as_path()) else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let width = widths
                .get(path.as_bytes())
                .copied()
                .unwrap_or(DEFAULT_CONFLICT_MARKER_SIZE);
            let mut file = fs_safety::open_beneath(&root, path.as_path())
                .map_err(|error| ValidationError::Io(format!("{path}: {error}")))?;
            if scan_conflict_markers(&mut file, width, cancellation)
                .map_err(|error| ValidationError::Io(format!("{path}: {error}")))?
            {
                marked.push(path.clone());
            }
        }
        Ok(marked)
    }

    /// Each path's `conflict-marker-size` attribute, where one is set to a
    /// number. The paths go on standard input, so their count is unbounded.
    pub(super) fn conflict_marker_sizes(
        &self,
        worktree: &Path,
        paths: &[&RepoPath],
        cancellation: &CancellationToken,
    ) -> Result<HashMap<Vec<u8>, usize>, RepositoryError> {
        let mut input = Vec::new();
        for path in paths {
            input.extend_from_slice(path.as_bytes());
            input.push(0);
        }
        let command = self
            .git_literal_read(
                worktree,
                ["check-attr", "-z", "--stdin", "conflict-marker-size"],
            )
            .stdin(input);
        let output = self.run_checked(&command, cancellation)?;
        // Records are `<path> NUL <attribute> NUL <value> NUL`.
        let fields: Vec<&[u8]> = output.stdout.split(|byte| *byte == 0).collect();
        Ok(fields
            .chunks_exact(3)
            .filter_map(|record| {
                let width = std::str::from_utf8(record[2]).ok()?.parse::<usize>().ok()?;
                (width > 0).then(|| (record[0].to_vec(), width))
            })
            .collect())
    }

    /// The branch's configured upstream as an explicit push target, or `None`
    /// when it has no upstream and the user must choose one.
    pub fn upstream_push_target(
        &self,
        worktree: &Path,
        branch: &ValidatedBranchName,
        cancellation: &CancellationToken,
    ) -> Result<Option<PushTarget>, RepositoryError> {
        let remote = self.branch_config(worktree, branch, "remote", cancellation)?;
        let merge = self.branch_config(worktree, branch, "merge", cancellation)?;
        let (Some(remote), Some(merge)) = (remote, merge) else {
            return Ok(None);
        };
        let _remote = self.checked_remote(worktree, &remote, cancellation)?;
        Ok(Some(PushTarget::Upstream {
            remote,
            remote_ref: ValidatedRefName::parse(merge)?,
        }))
    }

    /// The repository a local branch publishes to, independent of the forge's
    /// default base repository (which can be the upstream of a fork).
    pub fn branch_remote(
        &self,
        worktree: &Path,
        branch: &ValidatedBranchName,
        cancellation: &CancellationToken,
    ) -> Result<Option<RemoteRecord>, RepositoryError> {
        let config = self.publishing_config(worktree, cancellation)?;
        Ok(config.remote(branch).cloned())
    }

    /// What [`Self::branch_remote`] answers for each checkout and its branch,
    /// in their order, with `None` for one it can't read. Checkouts of one
    /// repository share a read of its configuration, unless theirs may differ.
    pub fn branch_remotes<'a>(
        &self,
        checkouts: impl IntoIterator<Item = (&'a Path, &'a str)>,
        cancellation: &CancellationToken,
    ) -> Vec<Option<RemoteRecord>> {
        let mut shared = HashMap::new();
        checkouts
            .into_iter()
            .map(|(worktree, branch)| {
                let branch = ValidatedBranchName::parse(branch).ok()?;
                if let Some(common) = shared_configuration(worktree)
                    && let Some(config) = shared.entry(common).or_insert_with(|| {
                        self.publishing_config(worktree, cancellation)
                            .ok()
                            .filter(|config| !config.is_conditional())
                    })
                {
                    return config.remote(&branch).cloned();
                }
                self.branch_remote(worktree, &branch, cancellation)
                    .ok()
                    .flatten()
            })
            .collect()
    }

    fn publishing_config(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<PublishingConfig, RepositoryError> {
        let command = self.git_read(
            worktree,
            [
                "config",
                "-z",
                "--get-regexp",
                r"^(remote|branch|includeif)\.",
            ],
        );
        let output = self.run(&command, cancellation)?;
        if !output.success {
            return if output.exit_code == Some(1) {
                Ok(PublishingConfig::default())
            } else {
                Err(git_failure(&command, output).into())
            };
        }
        let values = String::from_utf8_lossy(&output.stdout)
            .split('\0')
            .filter_map(|entry| entry.split_once('\n'))
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect();
        let remotes = invalid_output(parse_remote_config(&output.stdout), output)?;
        Ok(PublishingConfig { remotes, values })
    }

    pub(super) fn branch_config(
        &self,
        worktree: &Path,
        branch: &ValidatedBranchName,
        key: &str,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError> {
        let command = self.git_read(
            worktree,
            [
                OsString::from("config"),
                OsString::from("-z"),
                OsString::from("--get"),
                format!("branch.{}.{key}", branch.as_str()).into(),
            ],
        );
        let output = self.run(&command, cancellation)?;
        if !output.success {
            return if output.exit_code == Some(1) {
                Ok(None)
            } else {
                Err(git_failure(&command, output).into())
            };
        }
        let value = output
            .stdout
            .strip_suffix(&[0])
            .unwrap_or(&output.stdout)
            .to_vec();
        if value.is_empty() {
            return Ok(None);
        }
        Ok(Some(String::from_utf8_lossy(&value).into_owned()))
    }

    /// Validates a proposed remote branch name with Git itself.
    pub fn check_ref_format_command(&self, worktree: &Path, reference: &str) -> CommandSpec {
        self.git_read(
            worktree,
            [OsString::from("check-ref-format"), reference.into()],
        )
    }

    pub fn push_command(&self, request: &PushRequest) -> Result<CommandSpec, ValidationError> {
        let remote = CheckedRemote::simple(request.target.remote())?;
        Ok(self.push_command_to(request, None, &request.target.remote_side_ref()?, remote))
    }

    /// The push command for one already-resolved destination, so the ref that
    /// goes on the wire and the ref every outcome check consults are one value
    /// rather than two derivations that could drift apart.
    pub(super) fn push_command_to(
        &self,
        request: &PushRequest,
        commit: Option<(&Oid, SubmoduleCheck)>,
        destination: &RemoteSideRef,
        remote: CheckedRemote<'_>,
    ) -> CommandSpec {
        let mut arguments = vec![OsString::from("push"), OsString::from("--porcelain")];
        // Git only sets the upstream of a branch it is given by name.
        if request.target.sets_upstream() && commit.is_none() {
            arguments.push(OsString::from("--set-upstream"));
        }
        if let Some((_, submodules)) = commit {
            // Whatever the configuration adds to a push was not shown. What
            // it refuses stays refused.
            arguments.push(OsString::from("--no-follow-tags"));
            arguments.push(OsString::from(match submodules {
                SubmoduleCheck::Off => "--recurse-submodules=no",
                SubmoduleCheck::On => "--recurse-submodules=check",
            }));
        }
        arguments.push(OsString::from(remote.0));
        // An explicit refspec, never a push default: the remote-side ref this
        // updates must be the one the user was shown. `--set-upstream` records
        // this refspec's own destination as `branch.<name>.merge`, so the
        // fully qualified `refs/heads/<branch>` here is also what makes the
        // tracking configuration land in the form Git expects to read back.
        // Force is never offered.
        let refspec = push_refspec(
            &request.branch,
            commit.map(|(commit, _)| commit),
            destination,
        );
        arguments.push(refspec.into());
        self.running_hooks(self.git_mutation(&request.worktree, arguments))
    }

    /// Pushes one branch, reconciling an uncertain outcome against the remote.
    pub fn push(
        &self,
        request: &PushRequest,
        cancellation: &CancellationToken,
    ) -> Result<PushOutcome, RepositoryError> {
        self.push_from(request, None, cancellation)
    }

    /// Pushes `commit`, which the branch must still be at, and nothing
    /// committed since: for a person shown exactly what goes and where. A
    /// remote that pushes to several addresses is refused, as whoever showed
    /// it can name only one.
    pub fn push_commit(
        &self,
        request: &PushRequest,
        commit: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<PushOutcome, RepositoryError> {
        self.push_from(request, Some(commit), cancellation)
    }

    /// Whether the configuration has a push look for submodule commits that no
    /// remote has. One that has it push them too is held to the look alone:
    /// what goes to other repositories was not shown.
    pub(super) fn submodule_check(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<SubmoduleCheck, RepositoryError> {
        let command = self.git_read(
            worktree,
            [
                "config",
                "-z",
                "--get-regexp",
                r"^(push\.recursesubmodules|submodule\.recurse)$",
            ],
        );
        let output = self.run(&command, cancellation)?;
        if output.success {
            Ok(SubmoduleCheck::configured(&output.stdout))
        } else if output.exit_code == Some(1) {
            Ok(SubmoduleCheck::Off)
        } else {
            Err(git_failure(&command, output).into())
        }
    }

    fn push_from(
        &self,
        request: &PushRequest,
        commit: Option<&Oid>,
        cancellation: &CancellationToken,
    ) -> Result<PushOutcome, RepositoryError> {
        // Keep the actual mutation protected even if its UI task is dropped.
        let _protection = crate::worktree_cleanup::protect(&request.worktree)
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        // Resolved exactly once: the refspec Git is given, the name Git is
        // asked to validate, the ref reconciliation looks up on the remote,
        // and the ref this reports as updated are all this one value.
        let destination = request.target.remote_side_ref()?;
        let remote =
            self.checked_remote(&request.worktree, request.target.remote(), cancellation)?;
        let shown = match commit {
            Some(commit) => Some((
                commit,
                self.submodule_check(&request.worktree, cancellation)?,
            )),
            None => None,
        };
        let command = self.push_command_to(request, shown, &destination, remote);
        if request.target.sets_upstream() {
            // The remote-side name is user text on a first publish, so Git
            // validates it before anything leaves the machine.
            let check = self.check_ref_format_command(&request.worktree, destination.as_str());
            if !self.run(&check, cancellation)?.success {
                return Ok(PushOutcome::NotPushed {
                    failure: MutationFailure::Rejected {
                        reason: format!("{destination} is not a valid ref name"),
                    },
                });
            }
        }
        // Load-bearing beyond reporting the branch's object id: this is the
        // check that stops a branch label recovered lossily from Git's own
        // output — see the `branch.head` note in `parse_status` — from ever
        // reaching a `git push`. `ValidatedBranchName::parse` screens ASCII
        // and lets U+FFFD through, so refusing a name that names no ref is
        // what keeps a name this application cannot spell out of a refspec.
        let local_ref = request.branch.full_ref();
        let Some(local_oid) =
            self.resolve_optional_ref(&request.worktree, &local_ref, cancellation)?
        else {
            return Ok(PushOutcome::NotPushed {
                failure: MutationFailure::Rejected {
                    reason: format!("{local_ref} does not exist"),
                },
            });
        };
        let rejected = |reason: String| PushOutcome::NotPushed {
            failure: MutationFailure::Rejected { reason },
        };
        if commit.is_some_and(|commit| *commit != local_oid) {
            return Ok(rejected(format!(
                "{} has other commits than the ones shown",
                request.branch.as_str()
            )));
        }
        let refspec = push_refspec(&request.branch, commit, &destination);
        let pushed = |oid: Oid| PushOutcome::Pushed {
            remote: request.target.remote().to_owned(),
            remote_ref: destination.clone(),
            oid,
            warnings: self
                .follow_pushed(request, &destination)
                .err()
                .into_iter()
                .collect(),
        };
        // Capture the endpoints before Git attempts the push. External Git
        // clients may change remote configuration while the command runs;
        // evidence from a newly configured destination cannot confirm this push.
        // Capture errors do not prevent Git from returning a definitive result.
        let destinations =
            self.push_destinations(&request.worktree, request.target.remote(), cancellation);
        if commit.is_some() && destinations.as_ref().is_none_or(|all| all.len() != 1) {
            return Ok(rejected(format!(
                "{} doesn't push to one address",
                request.target.remote()
            )));
        }
        // Whether Git ended by itself with no sign that it sent anything. Else
        // a remote may still be taking the update.
        let mut unattempted = false;
        let failure = match self.run(&command, cancellation) {
            // The commit itself went, whatever the branch is at by now.
            Ok(output) if output.success && commit.is_some() => return Ok(pushed(local_oid)),
            Ok(output) if output.success => {
                // The refspec names the branch so Git can retain first-publish
                // --set-upstream behavior. Another Git client may advance it
                // after our preflight read: never report that earlier OID as
                // published unless the observed source remains the same.
                // This observes endpoints of the attempt; it does not prevent
                // an external change or detect an A -> B -> A transition.
                let observation = CancellationToken::new();
                let reason =
                    match self.resolve_optional_ref(&request.worktree, &local_ref, &observation) {
                        Ok(Some(after)) if after == local_oid => return Ok(pushed(local_oid)),
                        Ok(_) => "The source branch changed during the push",
                        Err(_) => "The source branch could not be verified after the push",
                    };
                return Ok(PushOutcome::OutcomeUnknown {
                    failure: MutationFailure::Reconciliation {
                        reason: reason.into(),
                    },
                });
            }
            Ok(output) => {
                if let Some(submodules) =
                    push_refused_for_submodules(&output.stdout, &output.stderr, &refspec)
                {
                    return Ok(rejected(submodules_unpushed(&submodules)));
                }
                unattempted = !push_may_have_sent(
                    &output.stdout,
                    &output.stderr,
                    &refspec,
                    destinations.as_deref(),
                );
                let unsent =
                    push_refused_everywhere(&output.stdout, &refspec, destinations.as_deref())
                        || unattempted && push_never_connected(&output.stderr);
                // Git dies with another status when it loses a connection over SSH.
                unattempted &= output.exit_code == Some(1);
                let failure = git_failure(&command, output);
                if unsent {
                    // Every destination refused this exact update or none was
                    // reached, so no remote ref moved and there is nothing to
                    // reconcile.
                    return Ok(PushOutcome::NotPushed {
                        failure: failure.into(),
                    });
                }
                MutationFailure::from(failure)
            }
            Err(failure) if !failure.started => {
                return Ok(PushOutcome::NotPushed {
                    failure: failure.into(),
                });
            }
            Err(failure) => {
                if push_refused_everywhere(&failure.stdout, &refspec, destinations.as_deref()) {
                    return Ok(PushOutcome::NotPushed {
                        failure: failure.into(),
                    });
                }
                MutationFailure::from(failure)
            }
        };
        // The push may have completed at the remote before the local process
        // died, so the remote's own ref is consulted under a fresh token —
        // reconciliation has to run even when the original token is cancelled.
        // Someone who cancelled is waiting for it, perhaps because the remote
        // doesn't answer, so then it gets only a moment. Until then they still
        // can cancel, which leaves the outcome unknown.
        let fresh = CancellationToken::new();
        let (reconciliation, limit) = if cancellation.is_cancelled() {
            (&fresh, Some(CANCELLED_PUSH_CHECK))
        } else {
            (cancellation, None)
        };
        let Some(destinations) = destinations else {
            return Ok(PushOutcome::OutcomeUnknown { failure });
        };
        let evidence = self.push_evidence(
            &request.worktree,
            request.target.remote(),
            &destinations,
            &destination,
            &local_oid,
            limit,
            reconciliation,
        );
        Ok(match evidence {
            PushEvidence::Held => pushed(local_oid),
            // Such as a `pre-push` hook's refusal, which Git reports no
            // status for.
            PushEvidence::Missing if unattempted => PushOutcome::NotPushed { failure },
            PushEvidence::Missing | PushEvidence::Unclear => {
                PushOutcome::OutcomeUnknown { failure }
            }
        })
    }

    /// Has the branch follow where its commit was pushed, where a push by name
    /// with `--set-upstream` hasn't already: Git calls that push a success
    /// also when another command, or one that crashed, had the configuration
    /// locked.
    fn follow_pushed(
        &self,
        request: &PushRequest,
        destination: &RemoteSideRef,
    ) -> Result<(), MutationFailure> {
        if !request.target.sets_upstream() {
            return Ok(());
        }
        // The push is done, so whoever cancelled it still has this done.
        let cancellation = &CancellationToken::new();
        let local = request.branch.as_str();
        let upstream = [
            ("remote", request.target.remote()),
            ("merge", destination.as_str()),
        ];
        let recorded = |(key, value): (&str, &str)| {
            self.pr_values(
                &request.worktree,
                &format!("branch.{local}.{key}"),
                cancellation,
            )
            .is_ok_and(|values| values.last().is_some_and(|last| last == value))
        };
        if upstream.into_iter().all(recorded) {
            return Ok(());
        }
        // `git branch --set-upstream-to` would need a tracking branch, which a
        // clone of a single branch keeps for no other.
        for (key, value) in upstream {
            let command = self.git_mutation(
                &request.worktree,
                [
                    "config".to_owned(),
                    "--replace-all".to_owned(),
                    format!("branch.{local}.{key}"),
                    value.to_owned(),
                ],
            );
            match self.run(&command, cancellation) {
                Ok(output) if output.success => {}
                Ok(output) => return Err(git_failure(&command, output).into()),
                Err(failure) => return Err(failure.into()),
            }
        }
        Ok(())
    }

    /// A slash-containing argument can also name a local repository path.
    /// Accept it only when this repository explicitly configures that remote.
    pub(super) fn checked_remote<'a>(
        &self,
        worktree: &Path,
        remote: &'a str,
        cancellation: &CancellationToken,
    ) -> Result<CheckedRemote<'a>, RepositoryError> {
        if !remote.contains('/') {
            return Ok(CheckedRemote::simple(remote)?);
        }
        ValidatedRefName::parse(format!("refs/remotes/{remote}"))
            .map_err(|_| ValidationError::InvalidRemote(remote.to_owned()))?;
        if remote.starts_with('-') || remote.starts_with('/') || remote.contains(':') {
            return Err(ValidationError::InvalidRemote(remote.to_owned()).into());
        }
        if !self
            .remotes(worktree, cancellation)?
            .iter()
            .any(|configured| {
                configured.name == remote
                    && configured
                        .fetch_url
                        .as_ref()
                        .is_some_and(|url| !url.is_empty())
            })
        {
            return Err(ValidationError::InvalidRemote(remote.to_owned()).into());
        }
        Ok(CheckedRemote(remote))
    }

    /// A configured remote may fetch from one URL and push to several others.
    /// Every push destination must provide the exact ref, or its absence, as
    /// evidence. Lookup errors remain unclear; their resolved URLs and stderr
    /// may contain credentials, so they are neither logged nor attached to the
    /// outcome.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn push_evidence(
        &self,
        worktree: &Path,
        remote: &str,
        captured_destinations: &[OsString],
        remote_ref: &RemoteSideRef,
        expected: &Oid,
        limit: Option<Duration>,
        cancellation: &CancellationToken,
    ) -> PushEvidence {
        let deadline = limit.map(|limit| Instant::now() + limit);
        if self
            .push_destinations(worktree, remote, cancellation)
            .as_deref()
            != Some(captured_destinations)
        {
            return PushEvidence::Unclear;
        }
        let inherited_count = std::env::var_os("GIT_CONFIG_COUNT");
        // Whether `destination` holds the commit, or `None` if it didn't say.
        let holds = |destination: &OsString| {
            let mut command = self.push_endpoint_command(
                worktree,
                destination,
                remote_ref,
                inherited_count.as_deref(),
            )?;
            if let Some(deadline) = deadline {
                command = command.timeout(deadline.saturating_duration_since(Instant::now()));
            }
            let output = self.executor.execute(&command, cancellation).ok()?;
            // `--exit-code` ends with 2 when the remote answered and has no
            // such ref.
            if output.exit_code == Some(2) {
                return Some(false);
            }
            if !output.success {
                return None;
            }
            let found = parse_remote_ref_oid(&output.stdout, remote_ref).ok()?;
            Some(found.as_ref() == Some(expected))
        };
        let mut agreed = None;
        for destination in captured_destinations {
            match holds(destination) {
                Some(held) if agreed.is_none_or(|agreed| agreed == held) => agreed = Some(held),
                _ => return PushEvidence::Unclear,
            }
        }
        match agreed {
            Some(true) => PushEvidence::Held,
            Some(false) => PushEvidence::Missing,
            None => PushEvidence::Unclear,
        }
    }

    pub(super) fn push_endpoint_command(
        &self,
        worktree: &Path,
        endpoint: &OsStr,
        remote_ref: &RemoteSideRef,
        inherited_count: Option<&OsStr>,
    ) -> Option<CommandSpec> {
        self.endpoint_command(
            worktree,
            endpoint,
            &["--refs", "--exit-code"],
            remote_ref.as_str(),
            inherited_count,
        )
    }

    /// `git ls-remote` with `options` for `pattern` at exactly `endpoint`.
    pub(super) fn endpoint_command(
        &self,
        worktree: &Path,
        endpoint: &OsStr,
        options: &[&str],
        pattern: &str,
        inherited_count: Option<&OsStr>,
    ) -> Option<CommandSpec> {
        let count = match inherited_count {
            None => 0,
            Some(value) => value.to_str()?.parse::<u32>().ok()?,
        };
        // Git's environment config count is bounded by a signed int. Leave
        // existing entries inherited and append one without overflowing it.
        if count >= i32::MAX as u32 {
            return None;
        }
        let marker = format!("cagents-reconciliation-{}:", uuid::Uuid::new_v4().simple());
        let mut key = OsString::from("url.");
        key.push(endpoint);
        key.push(".insteadOf");
        // Passing an already resolved URL to ls-remote would apply insteadOf
        // a second time. A fresh full-marker alias maps directly to this URL
        // once, while retaining all inherited auth and transport configuration.
        // Environment framing also preserves '=' and non-UTF8 endpoint bytes,
        // and keeps credential-bearing URLs out of process arguments.
        let mut arguments = vec!["ls-remote"];
        arguments.extend(options);
        arguments.extend(["--", &marker, pattern]);
        Some(
            self.git_read(worktree, arguments)
                .env("GIT_CONFIG_COUNT", (count + 1).to_string())
                .env(format!("GIT_CONFIG_KEY_{count}"), key)
                .env(format!("GIT_CONFIG_VALUE_{count}"), marker),
        )
    }

    pub(super) fn push_destinations(
        &self,
        worktree: &Path,
        remote: &str,
        cancellation: &CancellationToken,
    ) -> Option<Vec<OsString>> {
        use std::os::unix::ffi::OsStringExt;
        let values = |variable: &str| {
            self.executor
                .execute(
                    &self.git_read(
                        worktree,
                        [
                            "config",
                            "--null",
                            "--get-all",
                            &format!("remote.{remote}.{variable}"),
                        ],
                    ),
                    cancellation,
                )
                .ok()
        };
        let mut configured = values("pushurl")?;
        if !configured.success && configured.exit_code == Some(1) {
            configured = values("url")?;
        }
        if !configured.success || !configured.stdout.ends_with(&[0]) {
            return None;
        }
        let raw = &configured.stdout[..configured.stdout.len() - 1];
        let configured_count = raw.split(|byte| *byte == 0).count();
        if raw
            .split(|byte| *byte == 0)
            .any(|value| value.is_empty() || value.contains(&b'\n'))
        {
            return None;
        }
        // Git can drop unmatched fetch URLs when pushInsteadOf produces a
        // separate push list. Certify that no rewrite replacement base contains
        // a newline, so get-url's line framing stays unambiguous even when its
        // destination count is smaller than the configured fetch URL count.
        let keys = self
            .executor
            .execute(
                &self.git_read(worktree, ["config", "--name-only", "--null", "--list"]),
                cancellation,
            )
            .ok()?;
        if !keys.success || (!keys.stdout.is_empty() && !keys.stdout.ends_with(&[0])) {
            return None;
        }
        for key in keys.stdout.split(|byte| *byte == 0) {
            if !key
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"url."))
            {
                continue;
            }
            let variable = key.rsplit(|byte| *byte == b'.').next().unwrap_or_default();
            if (variable.eq_ignore_ascii_case(b"insteadOf")
                || variable.eq_ignore_ascii_case(b"pushInsteadOf"))
                && key.contains(&b'\n')
            {
                return None;
            }
        }
        // Delegate longest-prefix URL rewrites to Git; their raw keys, values,
        // resolved destinations, and lookup stderr remain private evidence.
        let output = self
            .executor
            .execute(
                &self.git_read(
                    worktree,
                    ["remote", "get-url", "--push", "--all", "--", remote],
                ),
                cancellation,
            )
            .ok()?;
        if !output.success || !output.stdout.ends_with(b"\n") {
            return None;
        }
        let resolved = &output.stdout[..output.stdout.len() - 1];
        let destinations: Vec<_> = resolved.split(|byte| *byte == b'\n').collect();
        if destinations.len() > configured_count
            || destinations
                .iter()
                .any(|value| value.is_empty() || value.contains(&0))
        {
            return None;
        }
        Some(
            destinations
                .into_iter()
                .map(|value| OsString::from_vec(value.to_vec()))
                .collect(),
        )
    }

    /// The object id a remote currently has for one ref, or `None` when the
    /// remote does not have it.
    ///
    /// The ref is named the way the remote names it. Since ls-remote arguments
    /// also match ref-name tails, only the exact advertised name is accepted;
    /// a local `refs/remotes/origin/main` is not the remote's branch name.
    pub fn remote_ref_oid(
        &self,
        worktree: &Path,
        remote: &str,
        remote_ref: &RemoteSideRef,
        cancellation: &CancellationToken,
    ) -> Result<Option<Oid>, RepositoryError> {
        let _remote = self.checked_remote(worktree, remote, cancellation)?;
        let command = self
            .git_read(
                worktree,
                [
                    OsString::from("ls-remote"),
                    OsString::from("--refs"),
                    OsString::from("--exit-code"),
                    OsString::from("--"),
                    OsString::from(remote),
                    OsString::from(remote_ref.as_str()),
                ],
            )
            .timeout(Duration::from_secs(3));
        let output = self.run(&command, cancellation)?;
        if !output.success {
            // 2 is `--exit-code`'s "no matching ref"; anything else is a
            // genuine lookup failure and must not be read as absence.
            return if output.exit_code == Some(2) {
                Ok(None)
            } else {
                Err(git_failure(&command, output).into())
            };
        }
        parse_remote_ref_oid(&output.stdout, remote_ref)
    }

    /// Runs one mutation command and classifies the outcome.
    ///
    /// A command that never started cannot have touched the repository, so it
    /// is definitively `NotApplied`. What a *non-zero exit* means depends on
    /// the command, which is what `scope` carries; a command that died after
    /// launch is `OutcomeUnknown` either way, because a killed `restore` can
    /// have written some of the files it had already validated.
    #[doc(hidden)]
    pub fn run_mutation(
        &self,
        command: &CommandSpec,
        paths: Vec<RepoPath>,
        scope: MutationScope,
        cancellation: &CancellationToken,
    ) -> MutationOutcome {
        match self.run(command, cancellation) {
            Ok(output) if output.success => MutationOutcome::Applied { paths },
            Ok(output) => {
                let exit_code = output.exit_code;
                scope.classify(exit_code, git_failure(command, output).into())
            }
            Err(failure) if !failure.started => MutationOutcome::NotApplied {
                failure: failure.into(),
            },
            Err(failure) => MutationOutcome::OutcomeUnknown {
                failure: failure.into(),
            },
        }
    }

    /// Resolve branch/ticket intent using local refs and advertised remote refs.
    /// Fetching is deferred until the durable journal owns the mutation.
    pub fn resolve_worktree_request(
        &self,
        input: &WorktreeInput,
        cancellation: &CancellationToken,
    ) -> Result<CreateWorktreeRequest, RepositoryError> {
        let discovered = self.discover(&input.repository, cancellation)?;
        let common_dir = discovered.common_dir;
        let repository = discovered
            .worktree_root
            .unwrap_or_else(|| common_dir.clone());
        let output = self.run_checked(&self.refs_command(&repository), cancellation)?;
        let refs = parse_refs(&output.stdout)?;
        let remotes = self.remotes(&repository, cancellation)?;
        let mut name = worktree_branch_input(&input.input)?;
        let explicit = remotes
            .iter()
            .filter_map(|remote| {
                name.strip_prefix(&format!("{}/", remote.name))
                    .map(|branch| (remote.name.clone(), branch.to_owned()))
            })
            .max_by_key(|(remote, _)| remote.len());
        if let Some((_, branch)) = &explicit {
            name = branch.clone();
        }
        let branch = ValidatedBranchName::parse(name)?;
        let local = refs
            .local
            .iter()
            .find(|local| local.name.as_str() == branch.full_ref());
        let mut resolution_warnings = Vec::new();
        let selected_remote = if let Some((remote, name)) = explicit {
            Some((remote, name))
        } else if local.is_some() {
            None
        } else {
            // Cached remote-tracking refs identify an existing remote branch
            // without the network. Only a name no cache knows asks each remote,
            // each lookup bounded by `remote_ref_oid`'s timeout, so a colleague's
            // unfetched branch is still tracked rather than shadowed by a new
            // unrelated one. An unreachable remote does not block creating a
            // new local branch; the user is told it could not be checked.
            let mut candidates: Vec<_> = refs
                .remote
                .iter()
                .filter_map(|reference| configured_remote_branch(reference, &remotes))
                .filter(|(_, name)| *name == branch.as_str())
                .map(|(remote, name)| (remote.to_owned(), name.to_owned()))
                .collect();
            if candidates.is_empty() {
                let remote_side = RemoteSideRef::parse(branch.full_ref())?;
                for remote in &remotes {
                    match self.remote_ref_oid(&repository, &remote.name, &remote_side, cancellation)
                    {
                        Ok(Some(_)) => {
                            candidates.push((remote.name.clone(), branch.as_str().to_owned()));
                        }
                        Ok(None) => {}
                        Err(error) if cancellation.is_cancelled() => return Err(error),
                        Err(error) => {
                            let mut warning = repository_warning(&self.git, error);
                            warning.message = format!(
                                "Could not check {} for an existing {}; created a new local branch",
                                remote.name,
                                branch.as_str()
                            );
                            resolution_warnings.push(warning);
                        }
                    }
                }
                // Another remote answered with the branch, so it is tracked
                // rather than created anew; an unreachable one changed nothing.
                if !candidates.is_empty() {
                    resolution_warnings.clear();
                }
            }
            if candidates.len() > 1 {
                return Err(ValidationError::InvalidBranch(format!(
                    "{} exists on multiple remotes; enter one of: {}",
                    branch.as_str(),
                    candidates
                        .iter()
                        .map(|(remote, branch)| format!("{remote}/{branch}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
                .into());
            }
            candidates.pop()
        };
        let existing = local.is_some() || selected_remote.is_some();
        if existing && !input.base.trim().is_empty() {
            return Err(ValidationError::InvalidBase(format!(
                "{}{BASE_OF_EXISTING_BRANCH}",
                branch.as_str()
            ))
            .into());
        }
        let listed = self.list_checkouts(&repository, cancellation)?;
        let (base, track) = if let Some((remote, name)) = selected_remote {
            (
                BaseRevision::remote_ref(format!("refs/remotes/{remote}/{name}"))?,
                true,
            )
        } else if local.is_some() {
            (BaseRevision::LocalBranch(branch.clone()), false)
        } else if !input.base.trim().is_empty() {
            (
                self.resolve_worktree_base(
                    &repository,
                    input.base.trim(),
                    &refs,
                    &remotes,
                    cancellation,
                )?,
                false,
            )
        } else {
            (
                self.default_worktree_base(&repository, &refs, &remotes, cancellation)?,
                false,
            )
        };
        let configured = input.managed_directory.trim();
        let configured = Path::new(if configured.is_empty() {
            crate::settings::DEFAULT_MANAGED_WORKTREE_DIRECTORY
        } else {
            configured
        });
        let managed = if configured.is_absolute() {
            configured.to_path_buf()
        } else {
            repository.join(configured)
        };
        let (managed_root, destination) = if input.destination.trim().is_empty() {
            let managed = canonical_managed_directory(&managed)
                .map_err(|error| ValidationError::Io(error.to_string()))?;
            let destination = managed.join(branch_destination_component(branch.as_str()));
            (managed, destination)
        } else {
            let path = Path::new(input.destination.trim());
            let path = if path.is_absolute() {
                path.to_path_buf()
            } else {
                repository.join(path)
            };
            let parent = path
                .parent()
                .ok_or(ValidationError::DestinationOutsideRoot)?;
            let root = canonical_future_path(parent)
                .map_err(|error| ValidationError::Io(error.to_string()))?;
            let leaf = path
                .file_name()
                .ok_or(ValidationError::DestinationOutsideRoot)?;
            (root.clone(), root.join(leaf))
        };
        // A worktree deleted without Git stays registered at its missing
        // folder, still holding its branch. Recreating it in that same folder
        // takes the registration over; any other checkout of the branch, or a
        // registration elsewhere, still refuses.
        let replaces_missing = listed
            .iter()
            .any(|worktree| missing_registration(worktree, &destination));
        if let Some(worktree) = listed.iter().find(|worktree| {
            worktree.branch.as_deref() == Some(branch.full_ref().as_str())
                && !missing_registration(worktree, &destination)
        }) {
            return Err(self.branch_in_use(
                &repository,
                &common_dir,
                &destination,
                &branch,
                worktree,
                cancellation,
            ));
        }
        // Said after it, as the folder in the way is often that worktree's.
        if inspect_destination(&destination) != DestinationResidualState::Absent {
            return Err(ValidationError::DestinationOccupied.into());
        }
        if replaces_missing {
            // Asked again right before Git runs; the form can say it now.
            self.replaceable_worktree(
                &repository,
                &common_dir,
                &destination,
                &branch,
                &listed,
                cancellation,
            )?;
        }
        Ok(CreateWorktreeRequest {
            replaces_missing,
            setup_intent: None,
            // Preserve the project identity used to restore operation rows.
            // Only relative destination resolution uses its worktree root.
            repository: input.repository.clone(),
            managed_ignore_root: Some(if input.destination.trim().is_empty() {
                managed_root.clone()
            } else {
                destination.clone()
            }),
            managed_root,
            destination,
            branch,
            base,
            track,
            operation_id: input.operation_id,
            resolution_warnings,
        })
    }

    pub(super) fn resolve_worktree_base(
        &self,
        repository: &Path,
        name: &str,
        refs: &RefListing,
        remotes: &[RemoteRecord],
        cancellation: &CancellationToken,
    ) -> Result<BaseRevision, RepositoryError> {
        if is_hex_oid(name) {
            return Ok(BaseRevision::object_id(name)?);
        }
        if name.starts_with("refs/tags/") {
            ValidatedRefName::parse(name.to_owned())?;
            return match self.resolve_optional_ref(repository, name, cancellation)? {
                Some(oid) => Ok(BaseRevision::object_id(oid.to_string())?),
                None => Err(ValidationError::InvalidBase(format!(
                    "Tag {name} does not exist; choose another base"
                ))
                .into()),
            };
        }
        let local_name = name.strip_prefix("refs/heads/").unwrap_or(name);
        let explicit_remote = name.strip_prefix("refs/remotes/");
        if explicit_remote.is_none()
            && refs
                .local
                .iter()
                .any(|local| local.name.as_str() == format!("refs/heads/{local_name}"))
        {
            return Ok(BaseRevision::LocalBranch(ValidatedBranchName::parse(
                local_name,
            )?));
        }
        if name.starts_with("refs/heads/") {
            if let Some(empty) =
                self.no_commits_base_error(repository, refs, remotes, cancellation)?
            {
                return Err(empty.into());
            }
            return Err(ValidationError::InvalidBase(format!(
                "Local branch {local_name} does not exist; choose another base"
            ))
            .into());
        }
        let tag = format!("refs/tags/{name}");
        if explicit_remote.is_none()
            && ValidatedRefName::parse(tag.clone()).is_ok()
            && let Some(oid) = self.resolve_optional_ref(repository, &tag, cancellation)?
        {
            return Ok(BaseRevision::object_id(oid.to_string())?);
        }
        let remote_name = explicit_remote.unwrap_or(name);
        if let Some((remote, branch)) = remotes
            .iter()
            .filter_map(|remote| {
                remote_name
                    .strip_prefix(&format!("{}/", remote.name))
                    .map(|branch| (&remote.name, branch))
            })
            .max_by_key(|(remote, _)| remote.len())
        {
            ValidatedBranchName::parse(branch)?;
            return Ok(BaseRevision::remote_ref(format!(
                "refs/remotes/{remote}/{branch}"
            ))?);
        }
        if explicit_remote.is_some() {
            return Err(ValidationError::InvalidBase(format!(
                "Remote ref {name} has no configured remote; choose another base"
            ))
            .into());
        }
        let branch = ValidatedBranchName::parse(name)?;
        let mut candidates: Vec<_> = refs
            .remote
            .iter()
            .filter(|reference| {
                configured_remote_branch(reference, remotes)
                    .is_some_and(|(_, name)| name == branch.as_str())
            })
            .map(|reference| reference.name.as_str().to_owned())
            .collect();
        if candidates.len() == 1 {
            return Ok(BaseRevision::remote_ref(candidates.remove(0))?);
        }
        if let Some(empty) = self.no_commits_base_error(repository, refs, remotes, cancellation)? {
            return Err(empty.into());
        }
        Err(ValidationError::InvalidBase(format!(
            "Cannot uniquely resolve {name}; use a local branch, remote/branch, or full commit ID"
        ))
        .into())
    }

    fn no_commits_base_error(
        &self,
        repository: &Path,
        refs: &RefListing,
        remotes: &[RemoteRecord],
        cancellation: &CancellationToken,
    ) -> Result<Option<ValidationError>, RepositoryError> {
        if !refs.local.is_empty() || !refs.remote.is_empty() {
            return Ok(None);
        }
        if self.resolve_head(repository, cancellation)?.is_some() {
            return Ok(None);
        }
        Ok(Some(empty_repository_base_error(remotes)))
    }

    pub(super) fn default_worktree_base(
        &self,
        repository: &Path,
        refs: &RefListing,
        remotes: &[RemoteRecord],
        cancellation: &CancellationToken,
    ) -> Result<BaseRevision, RepositoryError> {
        let remote = remotes
            .iter()
            .find(|remote| remote.name == "origin")
            .or_else(|| (remotes.len() == 1).then(|| &remotes[0]));
        if let Some(remote) = remote {
            if let Some(head) = refs
                .remote_heads
                .iter()
                .find(|head| head.remote == remote.name)
                && refs
                    .remote
                    .iter()
                    .any(|reference| reference.name == head.target)
            {
                return Ok(BaseRevision::remote_ref(head.target.as_str())?);
            }
            for branch in ["main", "master"] {
                if let Some(reference) = refs.remote.iter().find(|reference| {
                    reference.name.as_str() == format!("refs/remotes/{}/{branch}", remote.name)
                }) {
                    return Ok(BaseRevision::remote_ref(reference.name.as_str())?);
                }
            }
        }
        // The checked-out branch is a proven ref. A repository whose default
        // is not `main` must not be silently based on a local branch of that
        // name, and a missing symbolic remote HEAD is not a reason to guess.
        if let Some(current) = refs.local.iter().find(|record| record.head) {
            return Ok(BaseRevision::LocalBranch(ValidatedBranchName::parse(
                current.name.short_name(),
            )?));
        }
        if let Some(head) = self.resolve_head(repository, cancellation)? {
            return Ok(BaseRevision::object_id(head.to_string())?);
        }
        if refs.local.is_empty() && refs.remote.is_empty() {
            return Err(empty_repository_base_error(remotes).into());
        }
        Err(ValidationError::InvalidBase(
            "No default branch was found; choose the branch to start from".into(),
        )
        .into())
    }

    pub fn plan_worktree_creation(
        &self,
        request: &CreateWorktreeRequest,
    ) -> Result<WorktreeCreationPlan, ValidationError> {
        ValidatedBranchName::parse(request.branch.as_str())?;
        request.base.validate()?;
        if request.track && matches!(&request.base, BaseRevision::ObjectId(_)) {
            return Err(ValidationError::TrackingRequiresBranch);
        }
        validate_destination(&request.managed_root, &request.destination)?;
        let branch = request.branch.as_str();
        let base = format!("{}^{{commit}}", request.base.revision_argument());
        Ok(WorktreeCreationPlan {
            // A read: `check-ref-format` inspects a name and touches no
            // repository state at all.
            validate_branch: self.git_read(
                &request.repository,
                [
                    OsString::from("check-ref-format"),
                    OsString::from("--branch"),
                    branch.into(),
                ],
            ),
            resolve_base: self.git_read(
                &request.repository,
                [
                    OsString::from("rev-parse"),
                    OsString::from("--verify"),
                    OsString::from("--end-of-options"),
                    base.into(),
                ],
            ),
            check_branch_absent: self
                .git_read(
                    &request.repository,
                    [
                        OsString::from("show-ref"),
                        OsString::from("--verify"),
                        OsString::from("--quiet"),
                        request.branch.full_ref().into(),
                    ],
                )
                .env("GIT_NO_LAZY_FETCH", "1"),
        })
    }

    /// The missing worktree whose record the creation of `journal` replaces, if
    /// Git still lists it, once nothing in it would be lost.
    pub(super) fn replaced_worktree(
        &self,
        journal: &WorktreeJournal,
        cancellation: &CancellationToken,
    ) -> Result<Option<MissingWorktree>, RepositoryError> {
        let request = &journal.request;
        self.replaceable_worktree(
            &request.repository,
            &journal.common_dir,
            &request.destination,
            &request.branch,
            &self.list_worktrees(&request.repository, cancellation)?,
            cancellation,
        )
    }

    /// The missing worktree whose record a new one on `branch` at
    /// `destination` replaces, if it is `listed`. Refuses while that record
    /// holds what no snapshot keeps: `git worktree add --force` drops it
    /// without a look.
    fn replaceable_worktree(
        &self,
        repository: &Path,
        common_dir: &Path,
        destination: &Path,
        branch: &ValidatedBranchName,
        listed: &[WorktreeRecord],
        cancellation: &CancellationToken,
    ) -> Result<Option<MissingWorktree>, RepositoryError> {
        let Some(record) = listed.iter().find(|record| record.path == destination) else {
            return Ok(None);
        };
        MissingWorktree::check(
            self,
            repository,
            common_dir,
            record,
            &MissingWorktree::elsewhere(record, destination, branch),
            cancellation,
        )
        .map(Some)
        .map_err(|refusal| self.missing_refusal(refusal, cancellation))
    }

    /// Why `branch`, which `worktree` has checked out, can't be at
    /// `destination` too. A `worktree` whose folder is gone lets go of it only
    /// with Git's record, so the command for that is given once nothing would
    /// go along.
    pub(super) fn branch_in_use(
        &self,
        repository: &Path,
        common_dir: &Path,
        destination: &Path,
        branch: &ValidatedBranchName,
        worktree: &WorktreeRecord,
        cancellation: &CancellationToken,
    ) -> RepositoryError {
        let missing = !worktree.path.exists();
        if missing
            && let Err(refusal) = MissingWorktree::check_unsaved(
                self,
                repository,
                common_dir,
                worktree,
                &MissingWorktree::elsewhere(worktree, destination, branch),
                cancellation,
            )
        {
            return self.missing_refusal(refusal, cancellation);
        }
        ValidationError::BranchCheckedOut {
            branch: branch.as_str().to_owned(),
            path: worktree.path.clone(),
            missing,
        }
        .into()
    }

    /// A `refusal` of [`MissingWorktree`], which a cancelled check gives too.
    fn missing_refusal(
        &self,
        refusal: String,
        cancellation: &CancellationToken,
    ) -> RepositoryError {
        if cancellation.is_cancelled() {
            process_failure(
                &CommandSpec::new(&self.git),
                ProcessFailureKind::Cancelled,
                "termination requested before Git",
                false,
            )
            .into()
        } else {
            RepositoryError::ReplacesWork(refusal)
        }
    }

    pub fn create_worktree_command(
        &self,
        request: &CreateWorktreeRequest,
        base_oid: &str,
    ) -> Result<CommandSpec, ValidationError> {
        ValidatedBranchName::parse(request.branch.as_str())?;
        request.base.validate()?;
        validate_destination(&request.managed_root, &request.destination)?;
        if !is_hex_oid(base_oid) {
            return Err(ValidationError::InvalidBase(base_oid.into()));
        }
        Ok(self.git_mutation(
            &request.repository,
            [
                OsString::from("worktree"),
                OsString::from("add"),
                OsString::from("--lock"),
                OsString::from("--reason"),
                format!("cagents:{}", request.operation_id).into(),
            ]
            .into_iter()
            // As for an existing branch: only a missing folder's registration.
            .chain(request.replaces_missing.then(|| OsString::from("--force")))
            .chain([
                OsString::from("--no-track"),
                OsString::from("-b"),
                request.branch.as_str().into(),
                request.destination.as_os_str().to_owned(),
                base_oid.into(),
            ]),
        ))
    }

    pub fn set_upstream_command(
        &self,
        request: &CreateWorktreeRequest,
    ) -> Result<CommandSpec, ValidationError> {
        request.base.validate()?;
        let upstream = match &request.base {
            BaseRevision::LocalBranch(branch) => branch.full_ref(),
            BaseRevision::RemoteRef(reference) => reference.clone(),
            BaseRevision::ObjectId(_) => return Err(ValidationError::TrackingRequiresBranch),
        };
        Ok(self.git_mutation(
            &request.repository,
            [
                OsString::from("branch"),
                format!("--set-upstream-to={upstream}").into(),
                request.branch.as_str().into(),
            ],
        ))
    }

    pub(super) fn reconcile_worktree(
        &self,
        request: &CreateWorktreeRequest,
        cancellation: &CancellationToken,
    ) -> Result<WorktreeResidualState, RepositoryError> {
        let worktrees = self.list_worktrees(&request.repository, cancellation)?;
        let command = self
            .git_read(
                &request.repository,
                [
                    OsString::from("show-ref"),
                    OsString::from("--verify"),
                    OsString::from("--quiet"),
                    request.branch.full_ref().into(),
                ],
            )
            .env("GIT_NO_LAZY_FETCH", "1");
        let branch_output = self.run(&command, cancellation)?;
        let branch_exists = match branch_output.exit_code {
            _ if branch_output.success => true,
            Some(1) => false,
            _ => return Err(git_failure(&command, branch_output).into()),
        };
        Ok(WorktreeResidualState {
            branch_exists,
            registered_worktree: worktrees
                .into_iter()
                .find(|worktree| worktree.path == request.destination),
            destination: inspect_destination(&request.destination),
        })
    }

    /// The executor configured for this repository's Git commands.
    #[doc(hidden)]
    pub fn executor(&self) -> &E {
        &self.executor
    }

    /// A GitHub CLI service whose commands run under this service's
    /// executor, and so under its limits.
    pub fn github(&self, gh: impl Into<PathBuf>) -> crate::github::GitHubService<E> {
        crate::github::GitHubService::new(gh, Arc::clone(&self.executor))
    }

    /// Runs one Git command, recording a failure to *launch* it. The exit code
    /// is left to the caller, because several Git commands answer a question
    /// with a non-zero exit rather than by failing.
    #[doc(hidden)]
    pub fn run(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        self.executor
            .execute(command, cancellation)
            .inspect_err(|failure| log_git_failure(command, failure))
    }

    #[doc(hidden)]
    pub fn run_checked(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        let output = self.run(command, cancellation)?;
        if output.success {
            Ok(output)
        } else {
            Err(git_failure(command, output))
        }
    }

    #[doc(hidden)]
    pub fn git_read<I, S>(&self, repository: &Path, arguments: I) -> CommandSpec
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.reading(repository, false).args(arguments)
    }

    /// A read that receives a [`RepoPath`].
    #[doc(hidden)]
    pub fn git_literal_read<I, S>(&self, repository: &Path, arguments: I) -> CommandSpec
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.reading(repository, true).args(arguments)
    }

    /// The options of a read in `repository`, a checkout or the repository's
    /// Git directory.
    fn reading(&self, repository: &Path, literal_pathspecs: bool) -> CommandSpec {
        let mut command = read_options(self.git_with(
            Some(repository),
            literal_pathspecs,
            git_read::monitor(repository),
        ));
        // From a `.git` that is no repository, Git would go on to read the one
        // around the folder holding it.
        if let Some(checkout) = crate::project_location::main_checkout_of(repository) {
            command = command.env("GIT_CEILING_DIRECTORIES", checkout);
        }
        let bare = git_read::bare_repositories(repository);
        if self.accepts_git_directories && bare != git_read::NO_FOUND_BARE_REPOSITORY {
            // Git keeps the last value.
            command.args(["-c", bare])
        } else {
            command
        }
    }

    /// A read in `folder`, which may be anywhere, such as a conversation's
    /// working directory. It never relies on a monitor.
    pub(super) fn git_read_anywhere<I, S>(&self, folder: &Path, arguments: I) -> CommandSpec
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        read_options(self.git_base(folder, false)).args(arguments)
    }

    #[doc(hidden)]
    pub fn git_mutation<I, S>(&self, repository: &Path, arguments: I) -> CommandSpec
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.with_tools(self.git_base(repository, false))
            .args(arguments)
    }

    /// A mutation that receives a [`RepoPath`].
    #[doc(hidden)]
    pub fn git_literal_mutation<I, S>(&self, repository: &Path, arguments: I) -> CommandSpec
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.with_tools(self.git_base(repository, true))
            .args(arguments)
    }

    /// `command`, a mutation that runs the repository's hooks. They may print
    /// any amount without failing it, and take as long as
    /// [`Self::waits_for_hooks`] allows.
    #[doc(hidden)]
    pub fn running_hooks(&self, command: CommandSpec) -> CommandSpec {
        let command = command.keep_output_ends();
        if self.waits_for_hooks {
            command.without_timeout()
        } else {
            command
        }
    }

    /// `--literal-pathspecs` is placed before `-C` because Git only accepts
    /// its global options ahead of the subcommand's. It is required, not
    /// belt-and-braces: `--` stops option parsing but not pathspec magic, so
    /// without it a file literally named `:(top)x` or `:x` would be read as a
    /// magic pathspec and could select a different set of files than the one
    /// the user picked.
    ///
    /// `core.fsmonitor=false` is set here, for *every* invocation but a read
    /// that uses the person's own [`git_read::monitor`], because it is a trust
    /// boundary rather than a latency measure. Configured to anything other
    /// than a boolean, `core.fsmonitor` names a program Git executes whenever
    /// it refreshes the index — and `add`, `restore`, `rm --cached` and
    /// `commit` all refresh the index. A repository that arrived as an archive
    /// carries its own `.git/config`, so without this a single click on Stage
    /// would run code the repository chose.
    pub fn git_base(&self, repository: &Path, literal_pathspecs: bool) -> CommandSpec {
        self.git_options(Some(repository), literal_pathspecs)
    }

    pub(super) fn git_options(
        &self,
        repository: Option<&Path>,
        literal_pathspecs: bool,
    ) -> CommandSpec {
        self.git_with(repository, literal_pathspecs, git_read::NO_MONITOR)
    }

    fn git_with(
        &self,
        repository: Option<&Path>,
        literal_pathspecs: bool,
        monitor: &str,
    ) -> CommandSpec {
        let mut command = CommandSpec::new(&self.git);
        if literal_pathspecs {
            command = command.arg("--literal-pathspecs");
        }
        if let Some(repository) = repository {
            command = command.args([OsStr::new("-C"), repository.as_os_str()]);
        }
        command = command
            .args(["-c", monitor])
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_PAGER", "cat");
        for variable in crate::project_location::GIT_REPOSITORY_ENVIRONMENT {
            command = command.env_remove(variable);
        }
        command
    }
}

/// `command` for a detail a snapshot can do without: it waits for neither a
/// slow comparison nor, in a partial clone, for the network.
fn here_and_brief(command: CommandSpec) -> CommandSpec {
    command
        .env("GIT_NO_LAZY_FETCH", "1")
        .timeout(Duration::from_secs(2))
}

/// Reads the tracked entry count directly from a standard v2/v3/v4 Git index
/// header when the worktree has no split index or sparse checkout. Returns
/// `None` for any non-standard index so the caller falls back to `git ls-files`.
fn read_index_tracked_count(worktree: &Path) -> Option<usize> {
    use std::io::Read;

    let dirs = crate::project_location::git_directories(worktree)?;
    if dirs.private.join("info/sparse-checkout").exists()
        || dirs.common.join("info/sparse-checkout").exists()
    {
        return None;
    }
    let entries = fs::read_dir(&dirs.private).ok()?;
    for entry in entries {
        let entry = entry.ok()?;
        if entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(b"sharedindex.")
        {
            return None;
        }
    }
    let mut file = fs::File::open(dirs.private.join("index")).ok()?;
    let mut header = [0u8; 12];
    file.read_exact(&mut header).ok()?;
    if &header[0..4] != b"DIRC" {
        return None;
    }
    let version = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
    if !matches!(version, 2..=4) {
        return None;
    }
    let count = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
    usize::try_from(count).ok()
}

fn empty_repository_base_error(remotes: &[RemoteRecord]) -> ValidationError {
    match preferred_remote(remotes) {
        None => ValidationError::NoCommits,
        Some(remote) => ValidationError::NothingFetched(remote.to_owned()),
    }
}

//! Checked index and working-tree mutations shared by each source-control surface.

use crate::discard_recovery::{self, Batch, Listed, Store, TrackedEntry, TrackedStamp};

use cagents::{
    fs_safety::{self, Root},
    git_marker,
    repository::{
        CancellationToken, CommandSpec, DiscardCheckout, DiscardRequest, Discarded, GITLINK_MODE,
        GitParseError, IndexPatchRequest, IndexTag, KeptDiscards, MutationFailure, MutationOutcome,
        MutationScope, Oid, PathSelection, ProcessExecutor, ProcessFailureKind, ProcessOutput,
        RepoPath, RepositoryError, RepositoryService, SavedDiscard, StageRequest, StrandedDiscard,
        TreeEntry, UnstageRequest, ValidationError, bounded_pathspec_batches, git_failure,
        invalid_output, log_git_failure, parse_index_entries, parse_tagged_index_paths,
        parse_tree_entries, pathspec_input, physical_worktree, read_options, selection_pathspecs,
    },
    worktree_cleanup,
};
use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

mod conflict;
#[cfg(test)]
mod tests;

/// How long a removal waits for another discard or undo.
const STORE_PATIENCE: Duration = Duration::from_secs(5);

/// A file somebody discarded, of which a copy is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscardedFile {
    pub path: RepoPath,
    /// Where its copy is.
    pub copy: PathBuf,
}

/// The index operations for one repository service. The service supplies the
/// same Git configuration, executor and diagnostics as source-control reads.
pub struct Index<'a, E> {
    repository: &'a RepositoryService<E>,
}

impl<'repository, E: ProcessExecutor> Index<'repository, E> {
    pub fn new(repository: &'repository RepositoryService<E>) -> Self {
        Self { repository }
    }

    fn git_pathspec_mutation<'a>(
        &self,
        worktree: &Path,
        leading: impl IntoIterator<Item = &'a str>,
        paths: &[RepoPath],
    ) -> CommandSpec {
        self.repository
            .git_literal_mutation(worktree, leading)
            .args(["--pathspec-from-file=-", "--pathspec-file-nul"])
            .stdin(pathspec_input(paths))
    }

    /// Stages the selected paths, including the deletion half of a rename the
    /// index still has.
    ///
    /// A conflicted path whose file still holds conflict markers is refused
    /// with [`MutationFailure::ConflictMarkers`], and nothing is staged:
    /// staging it is how Git is told the conflict is resolved, and the
    /// markers would then be committed. See
    /// [`Self::stage_with_conflict_markers`].
    pub fn stage(
        &self,
        request: &StageRequest,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        self.stage_checked(request, true, cancellation)
    }

    /// [`Self::stage`] for a selection the user confirmed should be marked
    /// resolved although its files still hold conflict markers.
    pub fn stage_with_conflict_markers(
        &self,
        request: &StageRequest,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        self.stage_checked(request, false, cancellation)
    }

    fn stage_checked(
        &self,
        request: &StageRequest,
        refuse_markers: bool,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        let worktree = physical_worktree(&request.worktree);
        let worktree = worktree.as_ref();
        // Keep the actual mutation protected even if its UI task is dropped.
        let _protection = worktree_cleanup::protect(worktree)
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        if refuse_markers {
            let paths = self.repository.scan_worktree_conflict_markers(
                worktree,
                &request.selection,
                cancellation,
            )?;
            if !paths.is_empty() {
                return Ok(MutationOutcome::NotApplied {
                    failure: MutationFailure::ConflictMarkers { paths },
                });
            }
        }
        let paths = self.matchable_pathspecs(
            &self
                .repository
                .git_literal_read(worktree, ["ls-files", "-t", "-z"]),
            &request.selection,
            cancellation,
        )?;
        if paths.is_empty() {
            return Err(ValidationError::EmptySelection.into());
        }
        // `git add` matches every path against every index entry, so the
        // checks below avoid it except where only Git itself can decide.
        let add_all = |paths: Vec<RepoPath>| -> Result<MutationOutcome, RepositoryError> {
            let command = self.git_pathspec_mutation(worktree, ["add", "-A"], &paths);
            Ok(self.repository.run_mutation(
                &command,
                paths,
                MutationScope::Incremental,
                cancellation,
            ))
        };
        if self.sparse_checkout(worktree, cancellation)? {
            // `git add` refuses paths outside the sparse checkout, which
            // update-index would stage, along with present files whose
            // skip-worktree Git clears on reading the index.
            return add_all(paths);
        }
        let indexed: HashSet<_> = self
            .indexed_paths(worktree, &paths, cancellation)?
            .into_iter()
            .collect();
        let untracked: Vec<_> = paths
            .iter()
            .filter(|path| !indexed.contains(*path))
            .cloned()
            .collect();
        if !untracked.is_empty() {
            let gitlinks = if untracked.iter().any(|path| path.as_bytes().contains(&b'/')) {
                match self.index_gitlinks(worktree, cancellation)? {
                    Some(gitlinks) => gitlinks,
                    // The index is too large to list within the output bound.
                    None => return add_all(paths),
                }
            } else {
                HashSet::new()
            };
            if let Some(reason) =
                self.untracked_refusal(worktree, &untracked, &gitlinks, cancellation)?
            {
                return Ok(MutationOutcome::NotApplied {
                    failure: MutationFailure::Rejected { reason },
                });
            }
        }
        // update-index only removes a tracked file that has become a nested
        // repository; naming it again adds the repository's gitlink.
        let mut input = paths.clone();
        input.extend(
            paths
                .iter()
                .filter(|path| {
                    indexed.contains(*path)
                        && git_marker::present(&worktree.join(path.as_os_str()).join(".git"))
                            .unwrap_or(false)
                })
                .cloned(),
        );
        let command = self.repository.stage_command(worktree, &input)?;
        Ok(self
            .repository
            .run_mutation(&command, paths, MutationScope::AllOrNothing, cancellation))
    }

    /// Why `git add` would refuse one of these untracked paths, which
    /// `update-index` would add or report staged regardless: it no longer
    /// exists, it is ignored, perhaps only since status listed it, or it lies
    /// inside a submodule, one of `gitlinks`, which `--replace` would
    /// overwrite.
    fn untracked_refusal(
        &self,
        worktree: &Path,
        untracked: &[RepoPath],
        gitlinks: &HashSet<Vec<u8>>,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError> {
        // `git add` refuses the whole request for a path that matches
        // nothing; update-index would report it staged.
        if let Some(ghost) = untracked.iter().find(|path| {
            fs::symlink_metadata(worktree.join(path.as_os_str()))
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        }) {
            return Ok(Some(format!(
                "{ghost}: path does not match anything known to git"
            )));
        }
        // check-ignore rejects --literal-pathspecs. Git reads magic only at
        // the start of a pathspec, so a "./" prefix keeps ":(top)x" literal.
        // --no-index skips matching each path against the whole index, which
        // these paths are not in; a path beyond a symlink still fails here.
        let mut input = Vec::new();
        for path in untracked {
            input.extend_from_slice(b"./");
            input.extend_from_slice(path.as_bytes());
            input.push(0);
        }
        let command = self
            .repository
            .git_read(worktree, ["check-ignore", "--no-index", "-z", "--stdin"])
            .stdin(input);
        let output = self.repository.run(&command, cancellation)?;
        match output.exit_code {
            // No path is ignored.
            Some(1) => {}
            Some(0) => {
                let first = output.stdout.split(|byte| *byte == 0).next();
                let ignored = first
                    .and_then(|name| name.strip_prefix(b"./"))
                    .and_then(|name| RepoPath::from_bytes(name).ok());
                return match ignored {
                    Some(path) => Ok(Some(format!("{path}: path is ignored"))),
                    None => Err(RepositoryError::InvalidOutput {
                        field: "check_ignore",
                        reason: "an ignored path was not one this sent".into(),
                    }),
                };
            }
            _ => return Err(git_failure(&command, output).into()),
        }

        // A file at an enclosing directory is a legitimate replacement; a
        // gitlink there, whether or not its commit is present, is a submodule.
        for path in untracked {
            let bytes = path.as_bytes();
            let submodule = bytes
                .iter()
                .enumerate()
                .filter(|(_, byte)| **byte == b'/')
                .map(|(end, _)| &bytes[..end])
                .find(|directory| gitlinks.contains(*directory));
            if let Some(directory) = submodule {
                let directory = String::from_utf8_lossy(directory);
                return Ok(Some(format!("{path}: path is in submodule '{directory}'")));
            }
        }
        Ok(None)
    }

    /// The index's gitlinks, from one listing of the whole index, or `None`
    /// when that listing exceeds the normal output bound. Git before 2.51
    /// cannot report a single entry's mode through `cat-file`, and a
    /// path-limited `ls-files` would list every entry under each directory.
    fn index_gitlinks(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<HashSet<Vec<u8>>>, RepositoryError> {
        let command = self
            .repository
            .git_literal_read(worktree, ["ls-files", "-s", "-z"]);
        Ok(self
            .membership_census(
                &command,
                |output| parse_index_entries(&output.stdout),
                cancellation,
            )?
            .map(|entries| {
                entries
                    .into_iter()
                    .filter(|entry| entry.mode == GITLINK_MODE)
                    .map(|entry| entry.path.as_bytes().to_vec())
                    .collect()
            }))
    }

    /// The pathspecs a worktree-side mutation can actually match.
    ///
    /// `git restore --worktree` resolves a pathspec against the index and the
    /// working tree, never against HEAD. The source half of a *staged* rename
    /// is in neither — only HEAD still has that name — so listing it makes
    /// `restore` exit 1 having restored nothing, for the whole selection, and
    /// staging it would do nothing while reporting it staged. Whether the source
    /// is matchable is a property of the index at this moment rather than of
    /// the selection, which is why it is asked here and not at the point the
    /// selection was built: the same [`PathSelection`] names an unmatchable
    /// source while the rename is staged and a matchable one once it is not,
    /// and the unstaged rename genuinely has to be staged as a pair.
    fn matchable_pathspecs(
        &self,
        index_listing: &CommandSpec,
        selection: &[PathSelection],
        cancellation: &CancellationToken,
    ) -> Result<Vec<RepoPath>, RepositoryError> {
        let sources: Vec<RepoPath> = selection
            .iter()
            .filter_map(|entry| entry.old_path.clone())
            .collect();
        let indexed = if sources.is_empty() {
            HashSet::new()
        } else {
            self.index_membership(index_listing, &sources, false, cancellation)?
                .into_iter()
                .map(|(path, _)| path)
                .collect()
        };
        let mut paths = Vec::with_capacity(selection.len() + indexed.len());
        let mut seen = HashSet::new();
        for entry in selection {
            let source = entry
                .old_path
                .as_ref()
                .filter(|source| indexed.contains(*source));
            for path in [source, Some(&entry.path)].into_iter().flatten() {
                if seen.insert(path.clone()) {
                    paths.push(path.clone());
                }
            }
        }
        Ok(paths)
    }

    pub fn unstage(
        &self,
        request: &UnstageRequest,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        // Keep the actual mutation protected even if its UI task is dropped.
        let _protection = worktree_cleanup::protect(&request.worktree)
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        let paths = selection_pathspecs(&request.selection);
        if paths.is_empty() {
            return Err(ValidationError::EmptySelection.into());
        }
        if let Some(head) = self
            .repository
            .resolve_head(&request.worktree, cancellation)?
        {
            // Refuse the whole request up front when any selected path
            // matches nothing git knows — the index, or the HEAD tree for
            // renamed-away sources — rather than reporting a ghost as applied.
            let membership = self.index_membership(
                &self
                    .repository
                    .git_literal_read(&request.worktree, ["ls-files", "-t", "-z"]),
                &paths,
                false,
                cancellation,
            )?;
            // One entry in place of a conflict's would mark it resolved, and
            // the other side's version would be gone from the index.
            if let Some((path, _)) = membership
                .iter()
                .find(|(_, tag)| *tag == IndexTag::Unmerged)
            {
                return Ok(MutationOutcome::NotApplied {
                    failure: MutationFailure::Rejected {
                        reason: format!("{path} is in conflict now. Resolve it first."),
                    },
                });
            }
            let skip_worktree = membership
                .iter()
                .any(|(_, tag)| *tag == IndexTag::SkipWorktree);
            let indexed: HashSet<_> = membership.into_iter().map(|(path, _)| path).collect();
            let in_head: HashMap<_, _> = self
                .head_tree_entries(&request.worktree, &head, &paths, cancellation)?
                .into_iter()
                .map(|entry| (entry.path.clone(), entry))
                .collect();
            if let Some(ghost) = paths
                .iter()
                .find(|path| !indexed.contains(*path) && !in_head.contains_key(*path))
            {
                return Ok(MutationOutcome::NotApplied {
                    failure: MutationFailure::Rejected {
                        reason: format!("{ghost}: path does not match anything known to git"),
                    },
                });
            }
            let command = if skip_worktree
                || self.sparse_checkout(&request.worktree, cancellation)?
            {
                // `reset` keeps skip-worktree on an entry and sets it on one
                // it restores outside the sparse checkout. Without it the
                // next stage would record that absent file as deleted. This
                // path costs selected paths times index entries.
                self.git_pathspec_mutation(
                    &request.worktree,
                    ["reset", "--no-refresh", "--quiet", head.as_str()],
                    &paths,
                )
            } else {
                // Put back each path's HEAD entry, or drop one HEAD lacks, in
                // one index write, looking each path up directly. Like
                // `reset --no-refresh`, this leaves stat data for the next
                // status to refresh.
                let absent = "0".repeat(head.as_str().len());
                let mut input = Vec::new();
                for path in &paths {
                    let entry = match in_head.get(path) {
                        Some(entry) => format!("{:o} {}\t", entry.mode, entry.oid.as_str()),
                        None => format!("0 {absent}\t"),
                    };
                    input.extend_from_slice(entry.as_bytes());
                    input.extend_from_slice(path.as_bytes());
                    input.push(0);
                }
                self.repository
                    .git_literal_mutation(&request.worktree, ["update-index", "-z", "--index-info"])
                    .stdin(input)
            };
            return Ok(self.repository.run_mutation(
                &command,
                paths,
                MutationScope::AllOrNothing,
                cancellation,
            ));
        }
        // An unborn branch has no HEAD to restore from. Remove only selected
        // indexed paths without inspecting working files (`rm --cached` would
        // refresh their stat data and refuse a file edited since staging).
        let indexed = self.indexed_paths(&request.worktree, &paths, cancellation)?;
        if indexed.is_empty() {
            return Ok(MutationOutcome::Applied { paths: Vec::new() });
        }
        let command = self
            .repository
            .git_literal_mutation(
                &request.worktree,
                ["update-index", "--force-remove", "-z", "--stdin"],
            )
            .stdin(pathspec_input(&indexed));
        Ok(self.repository.run_mutation(
            &command,
            indexed,
            MutationScope::AllOrNothing,
            cancellation,
        ))
    }

    /// Applies hunks of one file's diff to its index entry, leaving the
    /// working tree alone: staging or unstaging part of a file.
    ///
    /// The request carries only the `@@` sections; the header naming the
    /// file is written here, from the validated path, so a patch can never
    /// reach another one. `git apply` checks every context line against the
    /// index and writes it once or not at all, so a hunk built from a
    /// comparison the index has since moved past is refused, not misapplied.
    pub fn apply_index_patch(
        &self,
        request: &IndexPatchRequest,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        // Keep the actual mutation protected even if its UI task is dropped.
        let _protection = worktree_cleanup::protect(&request.worktree)
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        let worktree = request.worktree.as_path();
        let path = &request.path;
        let rejected = |reason: String| {
            Ok(MutationOutcome::NotApplied {
                failure: MutationFailure::Rejected { reason },
            })
        };
        if let Err(problem) = validate_hunks(&request.hunks) {
            return rejected(format!("{path}: {problem}"));
        }
        if let Some(text) = &request.worktree_text {
            // The new lines are the working file's bytes, as shown. Where
            // Git's clean filters would change those bytes on staging, as
            // autocrlf, an eol attribute or LFS do, they are not what
            // staging the file would record.
            let hash = |filter: OsString| {
                let arguments = [OsString::from("hash-object"), filter, "--stdin".into()];
                self.repository
                    .run_checked(
                        &self
                            .repository
                            .git_literal_read(worktree, arguments)
                            .stdin(text.as_bytes()),
                        cancellation,
                    )
                    .map(|output| output.stdout)
            };
            let mut filtered = OsString::from("--path=");
            filtered.push(path.as_os_str());
            if hash(filtered)? != hash("--no-filters".into())? {
                return rejected(format!(
                    "{path}: Git converts this file when staging it, so stage the whole file"
                ));
            }
        }
        let mut entry = OsString::from(":0:");
        entry.push(path.as_os_str());
        let index = self.repository.run(
            &self
                .repository
                .git_literal_read(worktree, [OsString::from("cat-file"), "blob".into(), entry]),
            cancellation,
        )?;
        if !index.success || index.stdout != request.index.as_bytes() {
            return rejected(format!(
                "{path} changed in the index since this diff was read; try again once it refreshes"
            ));
        }
        let name = |side: &[u8]| {
            let mut name = side.to_vec();
            name.extend_from_slice(path.as_bytes());
            quote_patch_name(&name)
        };
        let (old, new) = (name(b"a/"), name(b"b/"));
        let mut patch = b"diff --git ".to_vec();
        for (part, separator) in [(&old, &b" "[..]), (&new, b"\n--- "), (&old, b"\n+++ ")] {
            patch.extend_from_slice(part);
            patch.extend_from_slice(separator);
        }
        patch.extend_from_slice(&new);
        patch.push(b'\n');
        patch.extend_from_slice(request.hunks.as_bytes());
        let command = self
            .repository
            .git_mutation(worktree, ["apply", "--cached", "--whitespace=nowarn", "-"])
            .stdin(patch);
        Ok(self.repository.run_mutation(
            &command,
            vec![path.clone()],
            MutationScope::AllOrNothing,
            cancellation,
        ))
    }

    /// Whether `core.sparseCheckout` is on for this worktree.
    fn sparse_checkout(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<bool, RepositoryError> {
        let command = self.repository.git_read(
            worktree,
            ["config", "--type=bool", "--get", "core.sparseCheckout"],
        );
        let output = self.repository.run(&command, cancellation)?;
        match output.exit_code {
            // Unset.
            Some(1) => Ok(false),
            Some(0) => Ok(output.stdout.trim_ascii() == b"true"),
            _ => Err(git_failure(&command, output).into()),
        }
    }

    /// Filters a selection down to the paths the index actually contains,
    /// preserving the caller's order.
    fn indexed_paths(
        &self,
        worktree: &Path,
        paths: &[RepoPath],
        cancellation: &CancellationToken,
    ) -> Result<Vec<RepoPath>, RepositoryError> {
        Ok(self
            .index_membership(
                &self
                    .repository
                    .git_literal_read(worktree, ["ls-files", "-t", "-z"]),
                paths,
                false,
                cancellation,
            )?
            .into_iter()
            .map(|(path, _)| path)
            .collect())
    }

    /// The selected paths the index contains, in the caller's order, each
    /// with its entry's tag.
    fn index_membership(
        &self,
        index_listing: &CommandSpec,
        paths: &[RepoPath],
        require_complete: bool,
        cancellation: &CancellationToken,
    ) -> Result<Vec<(RepoPath, IndexTag)>, RepositoryError> {
        let parse = |output: &ProcessOutput| {
            if require_complete && !output.stderr.is_empty() {
                return Err(GitParseError::IndexListingDiagnostics);
            }
            parse_tagged_index_paths(&output.stdout)
        };
        let mut listed = HashMap::new();
        let mut census = None;
        if bounded_pathspec_batches(paths).nth(1).is_some() {
            // Matching many literal pathspecs makes Git compare every index
            // entry against the selection, once again for each argv batch.
            // A single bounded census avoids that quadratic matching cost.
            census = self.membership_census(index_listing, parse, cancellation)?;
        }
        if let Some(entries) = census {
            listed.extend(entries);
        } else {
            // ls-files has no stdin pathspec support. Bound both argv and
            // stdout by querying selected literal paths in small batches; a
            // one-file operation must not enumerate a large repository index.
            for batch in bounded_pathspec_batches(paths) {
                let command = index_listing
                    .clone()
                    .arg("--")
                    .args(batch.iter().map(|path| path.as_os_str()));
                let output = self.repository.run_checked(&command, cancellation)?;
                let parsed = parse(&output);
                listed.extend(invalid_output(parsed, output)?);
            }
        }
        Ok(paths
            .iter()
            .filter_map(|path| Some((path.clone(), *listed.get(path)?)))
            .collect())
    }

    /// The selected paths' entries in a commit's tree, in the caller's order.
    /// Renamed-away sources live here even after leaving the index, so this
    /// is the second half of "matches something git knows".
    fn head_tree_entries(
        &self,
        worktree: &Path,
        revision: &Oid,
        paths: &[RepoPath],
        cancellation: &CancellationToken,
    ) -> Result<Vec<TreeEntry>, RepositoryError> {
        let mut listed = HashMap::new();
        let mut census = None;
        if bounded_pathspec_batches(paths).nth(1).is_some() {
            let command = self
                .repository
                .git_literal_read(worktree, ["ls-tree", "-r", "-z", revision.as_str()]);
            census = self.membership_census(
                &command,
                |output| parse_tree_entries(&output.stdout),
                cancellation,
            )?;
        }
        if let Some(entries) = census {
            listed.extend(entries.into_iter().map(|entry| (entry.path.clone(), entry)));
        } else {
            for batch in bounded_pathspec_batches(paths) {
                let mut arguments = vec![
                    OsString::from("ls-tree"),
                    OsString::from("-r"),
                    OsString::from("-z"),
                    OsString::from(revision.as_str()),
                    OsString::from("--"),
                ];
                arguments.extend(batch.iter().map(|path| path.as_os_str().to_owned()));
                let command = self.repository.git_literal_read(worktree, arguments);
                let output = self.repository.run_checked(&command, cancellation)?;
                let parsed = parse_tree_entries(&output.stdout);
                let entries = invalid_output(parsed, output)?;
                listed.extend(entries.into_iter().map(|entry| (entry.path.clone(), entry)));
            }
        }
        Ok(paths
            .iter()
            .filter_map(|path| listed.get(path).cloned())
            .collect())
    }

    /// A large selection can use one name census while it fits the normal
    /// process-output bound. Never use a truncated census to decide absence:
    /// an oversized repository falls back to selected-path queries instead.
    /// Membership of a small selection skips the census, so selecting one
    /// file does not enumerate hundreds of thousands of unrelated names.
    fn membership_census<T>(
        &self,
        command: &CommandSpec,
        parse: impl FnOnce(&ProcessOutput) -> Result<Vec<T>, GitParseError>,
        cancellation: &CancellationToken,
    ) -> Result<Option<Vec<T>>, RepositoryError> {
        let output = match self.repository.executor().execute(command, cancellation) {
            Ok(output) if output.success => output,
            Ok(output) => return Err(git_failure(command, output).into()),
            Err(failure)
                if failure.kind == ProcessFailureKind::OutputLimit
                    && !cancellation.is_cancelled() =>
            {
                return Ok(None);
            }
            Err(failure) => {
                log_git_failure(command, &failure);
                return Err(failure.into());
            }
        };
        let parsed = parse(&output);
        Ok(Some(invalid_output(parsed, output)?))
    }

    /// Restores tracked paths from the index and moves untracked files away,
    /// keeping what was there in recovery storage. Requires confirmation and
    /// never moves a directory.
    pub fn discard(
        &self,
        request: &DiscardRequest,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        Ok(self.discard_in(request, None, cancellation)?.outcome)
    }

    /// [`Self::discard`], naming the saved copies that
    /// [`Self::restore_discarded`] puts back.
    pub fn discard_undoably(
        &self,
        request: &DiscardRequest,
        cancellation: &CancellationToken,
    ) -> Result<Discarded, RepositoryError> {
        self.discard_in(request, None, cancellation)
    }

    /// [`Self::discard_undoably`] in the checkout already selected.
    pub(crate) fn discard_in(
        &self,
        request: &DiscardRequest,
        selected: Option<&fs_safety::Root>,
        cancellation: &CancellationToken,
    ) -> Result<Discarded, RepositoryError> {
        if !request.confirmed {
            return Err(ValidationError::ConfirmationRequired.into());
        }
        if !request.worktree.is_absolute() {
            return Err(
                ValidationError::InvalidWorktree(request.worktree.display().to_string()).into(),
            );
        }
        if request.tracked.is_empty() && request.untracked.is_empty() {
            return Err(ValidationError::EmptySelection.into());
        }
        let checkout = DiscardCheckout::open(&request.worktree, selected)?;
        checkout.validate_repository(self.repository, cancellation)?;
        let _protection = checkout.protect()?;
        let mut seen = HashSet::new();
        let untracked: Vec<_> = request
            .untracked
            .iter()
            .filter(|path| seen.insert(*path))
            .cloned()
            .collect();
        let mut applied = Vec::new();
        let mut failures = Vec::new();

        let mut index_lock = match checkout.lock_index() {
            Ok(lock) => lock,
            Err(error) if request.tracked.is_empty() => {
                return Ok(Discarded::nothing_saved(report_discard(
                    applied,
                    discard_failures(&untracked, format!("cannot protect the index: {error}")),
                )));
            }
            Err(error) => {
                return Ok(Discarded::nothing_saved(MutationOutcome::NotApplied {
                    failure: MutationFailure::Rejected { reason: error },
                }));
            }
        };
        let scratch =
            tempfile::tempdir().map_err(|error| ValidationError::Io(error.to_string()))?;
        let index = scratch.path().join("index");
        checkout.copy_index(&index)?;
        let git = checkout.git(self.repository, &index, &request.tracked, cancellation)?;
        let index_listing = read_options(git.clone()).args([
            "-c",
            "advice.sparseIndexExpanded=false",
            "ls-files",
            "-t",
            "-z",
        ]);
        let tracked = self.matchable_pathspecs(&index_listing, &request.tracked, cancellation)?;
        let saveable: Vec<_> = tracked.iter().chain(&untracked).cloned().collect();
        let mut recovery: Option<(Store, Batch)> = None;
        if !tracked.is_empty() {
            let (restorable, saved) = match self.save_tracked(
                &checkout,
                &git,
                &index,
                &tracked,
                &saveable,
                &mut recovery,
                &mut failures,
                cancellation,
            ) {
                Ok(saved) => saved,
                Err(reason) => {
                    if let Some((_, batch)) = &mut recovery {
                        batch.abandon();
                    }
                    finish_recovery(recovery, &mut failures);
                    return Ok(Discarded::nothing_saved(MutationOutcome::NotApplied {
                        failure: MutationFailure::Rejected { reason },
                    }));
                }
            };
            let refused = if restorable.is_empty() {
                None
            } else {
                match index_lock.check().and_then(|()| {
                    checkout
                        .check_locations()
                        .and_then(|()| checkout.restore(git.clone(), scratch.path(), &restorable))
                        .map_err(|error| error.to_string())
                }) {
                    // A failed restore can leave an unknown subset applied.
                    // Never move the untracked half when Git did not confirm
                    // success.
                    Ok(command) => match self.repository.run_mutation(
                        &command,
                        restorable,
                        MutationScope::AtomicRefusal,
                        cancellation,
                    ) {
                        MutationOutcome::Applied { mut paths } => {
                            applied.append(&mut paths);
                            None
                        }
                        outcome => Some(outcome),
                    },
                    Err(reason) => Some(MutationOutcome::NotApplied {
                        failure: MutationFailure::Rejected { reason },
                    }),
                }
            };
            if let Some((_, batch)) = &mut recovery
                && let Err(error) =
                    batch.settle(checkout.root(), saved.iter().map(|&at| (at, &tracked[at])))
            {
                failures.push(MutationFailure::Rejected {
                    reason: format!("could not finish saving the discarded files: {error}"),
                });
            }
            if let Some(mut outcome) = refused {
                let recovery = finish_recovery(recovery, &mut failures);
                if let MutationOutcome::PartiallyApplied { failures: all, .. } = &mut outcome {
                    all.append(&mut failures);
                }
                return Ok(Discarded {
                    outcome,
                    recovery,
                    conflict: false,
                });
            }
        }

        failures.extend((|| {
            if untracked.is_empty() {
                return Vec::new();
            }
            // The confirmation may have outlived the snapshot. Re-establish
            // tracking under the lock, before moving any untracked file.
            if let Err(error) = checkout.check_locations() {
                return discard_failures(&untracked, error.to_string());
            }
            // Older Git can exit successfully after an index expansion
            // error and leave tracked names out of the listing.
            let tracked_now =
                match self.index_membership(&index_listing, &untracked, true, cancellation) {
                    Ok(paths) => paths
                        .into_iter()
                        .map(|(path, _)| path)
                        .collect::<HashSet<_>>(),
                    Err(error) => {
                        return discard_failures(
                            &untracked,
                            format!("could not verify that the path is still untracked: {error}"),
                        );
                    }
                };
            if let Err(error) = checkout.check_locations() {
                return discard_failures(&untracked, error.to_string());
            }
            // A refused directory does not prevent independent selected files
            // being attempted. Cancellation or loss of the index lock ends the
            // remaining batch, whose paths are still known untouched.
            let mut failures = Vec::new();
            for (position, path) in untracked.iter().enumerate() {
                let protected = if cancellation.is_cancelled() {
                    Err("discard cancelled before moving the file".to_owned())
                } else {
                    checkout
                        .check_locators()
                        .map_err(|error| error.to_string())
                        .and_then(|()| index_lock.check())
                };
                if let Err(reason) = protected {
                    failures.extend(discard_failures(&untracked[position..], reason));
                    break;
                }
                if tracked_now.contains(path) {
                    failures.push(MutationFailure::Path {
                        path: path.clone(),
                        reason: "the path is tracked now but was untracked when it was selected"
                            .into(),
                    });
                    continue;
                }
                let (parent, name, metadata) = match untracked_entry(checkout.root(), path) {
                    Ok(Some(entry)) => entry,
                    Ok(None) => {
                        applied.push(path.clone());
                        continue;
                    }
                    Err(failure) => {
                        failures.push(failure);
                        continue;
                    }
                };
                let batch = match prepare_recovery(&mut recovery, &checkout, &saveable) {
                    Ok(batch) => batch,
                    Err(reason) => {
                        failures.extend(discard_failures(&untracked[position..], reason));
                        break;
                    }
                };
                let moved = checkout
                    .check_locators()
                    .map_err(|error| error.to_string())
                    .and_then(|()| index_lock.check())
                    .and_then(|()| {
                        if cancellation.is_cancelled() {
                            return Err("discard cancelled before moving the file".to_owned());
                        }
                        batch
                            .preserve(&parent, &name, tracked.len() + position, &metadata)
                            .map_err(|error| {
                                format!("could not preserve the untracked file: {error}")
                            })
                    });
                match moved {
                    Ok(warning) => {
                        applied.push(path.clone());
                        if warning.is_none() {
                            batch.prune_empty_parents(checkout.root(), path);
                        }
                        if let Some(reason) = warning {
                            failures.push(MutationFailure::Path {
                                path: path.clone(),
                                reason,
                            });
                        }
                    }
                    Err(reason) => failures.push(MutationFailure::Path {
                        path: path.clone(),
                        reason,
                    }),
                }
            }
            failures
        })());
        let recovery = finish_recovery(recovery, &mut failures);
        if let Err(reason) = index_lock.release() {
            let cleanup = format!("could not release the discard index lock: {reason}");
            if applied.is_empty()
                && let Some(MutationFailure::Path { reason, .. }) = failures.first_mut()
            {
                // A wholly refused discard presents its first path failure.
                // Keep lock cleanup diagnostics visible there as well.
                reason.push_str("; ");
                reason.push_str(&cleanup);
            } else {
                failures.push(MutationFailure::Rejected { reason: cleanup });
            }
        }
        Ok(Discarded {
            outcome: report_discard(applied, failures),
            recovery,
            conflict: false,
        })
    }

    /// Copies what stands at each tracked path before Git replaces it.
    /// Returns the paths Git may restore and the positions of the saved
    /// ones; a path that cannot be saved is refused rather than lost.
    #[allow(clippy::too_many_arguments)]
    fn save_tracked(
        &self,
        checkout: &DiscardCheckout,
        git: &CommandSpec,
        index: &Path,
        tracked: &[RepoPath],
        saveable: &[RepoPath],
        recovery: &mut Option<(Store, Batch)>,
        failures: &mut Vec<MutationFailure>,
        cancellation: &CancellationToken,
    ) -> Result<(Vec<RepoPath>, Vec<usize>), String> {
        let mut restorable = Vec::with_capacity(tracked.len());
        let mut stamps = Vec::new();
        // Nothing can be saved without a place to save it, so that is looked
        // for once, however long the selection.
        let mut unprepared = None;
        for (position, path) in tracked.iter().enumerate() {
            if cancellation.is_cancelled() {
                return Err("discard cancelled before restoring any file".into());
            }
            let kept = TrackedEntry::read(checkout.root(), path)
                .map_err(|error| error.to_string())
                .and_then(|entry| {
                    if matches!(entry, TrackedEntry::Directory) {
                        // Git leaves a submodule alone, and would delete any
                        // other folder with everything in it.
                        return if self.is_submodule(git, path, cancellation)? {
                            Ok(None)
                        } else {
                            Err("a folder has taken the file's place; move it away first".into())
                        };
                    }
                    if let Some(reason) = &unprepared {
                        return Err(String::clone(reason));
                    }
                    prepare_recovery(recovery, checkout, saveable)
                        .inspect_err(|reason| unprepared = Some(reason.clone()))?
                        .save(position, &entry)
                        .map_err(|error| format!("could not save the file for undo: {error}"))?;
                    Ok(Some(entry.stamp()))
                });
            match kept {
                Ok(stamp) => {
                    restorable.push(path.clone());
                    stamps.extend(stamp.map(|stamp| (position, stamp)));
                }
                Err(reason) => failures.push(MutationFailure::Path {
                    path: path.clone(),
                    reason,
                }),
            }
        }
        if let Some((store, batch)) = recovery {
            let expected =
                self.expected(checkout, git, index, store, tracked, &stamps, cancellation)?;
            let mut written = Vec::with_capacity(expected.len());
            for ((position, stamp), expected) in
                std::mem::take(&mut stamps).into_iter().zip(expected)
            {
                if expected != cagents::repository::conflict::NOT_A_FILE {
                    written.push((position, expected));
                    stamps.push((position, stamp));
                    continue;
                }
                // A submodule. Git makes an empty folder for a missing one,
                // which leaves nothing to undo.
                batch
                    .forget(position)
                    .map_err(|error| format!("could not drop an unneeded copy: {error}"))?;
                if stamp != TrackedStamp::Absent {
                    let path = &tracked[position];
                    restorable.retain(|other| other != path);
                    failures.push(MutationFailure::Path {
                        path: path.clone(),
                        reason: "a file has taken the submodule's place; move it away first".into(),
                    });
                }
            }
            batch
                .expect(&written)
                .map_err(|error| format!("could not save the files for undo: {error}"))?;
        }
        // Saving a long selection takes a while. Refuse a file written since
        // its copy was made, which Git would otherwise replace unsaved.
        let mut saved = Vec::with_capacity(stamps.len());
        let mut stale = HashSet::new();
        for (position, stamp) in stamps {
            let path = &tracked[position];
            if TrackedEntry::read(checkout.root(), path).is_ok_and(|now| now.stamp() == stamp) {
                saved.push(position);
                continue;
            }
            if path.as_path().file_name() == Some(OsStr::new(ATTRIBUTES)) {
                // Git may write every other file differently than expected.
                return Err(format!(
                    "{path} changed while the files were being discarded; try again"
                ));
            }
            if let Some((_, batch)) = recovery {
                batch
                    .forget(position)
                    .map_err(|error| format!("could not drop a stale copy: {error}"))?;
            }
            stale.insert(path);
            failures.push(MutationFailure::Path {
                path: path.clone(),
                reason: "the file changed while it was being discarded".into(),
            });
        }
        restorable.retain(|path| !stale.contains(path));
        Ok((restorable, saved))
    }

    /// The [`fingerprint`](cagents::repository::conflict::fingerprint) of what
    /// Git will write at each
    /// saved path, from checking them out elsewhere. Comparing the worktree
    /// with the index afterwards would not do: a filter that doesn't round-trip
    /// makes Git's own file look changed.
    #[allow(clippy::too_many_arguments)]
    fn expected(
        &self,
        checkout: &DiscardCheckout,
        git: &CommandSpec,
        index: &Path,
        store: &Store,
        tracked: &[RepoPath],
        saved: &[(usize, TrackedStamp)],
        cancellation: &CancellationToken,
    ) -> Result<Vec<String>, String> {
        let paths = saved
            .iter()
            .map(|(position, _)| tracked[*position].clone())
            .collect::<Vec<_>>();
        let (_export, root) = self.export(checkout, git, index, store, &paths, cancellation)?;
        paths
            .iter()
            .map(|path| {
                cagents::repository::conflict::fingerprint(&root, path.as_path())
                    .map_err(|error| cannot_export(&error))
            })
            .collect()
    }

    /// Has Git write `paths` elsewhere on the checkout's filesystem, exactly
    /// as it would in the checkout. They go when the directory is dropped.
    fn export(
        &self,
        checkout: &DiscardCheckout,
        git: &CommandSpec,
        index: &Path,
        store: &Store,
        paths: &[RepoPath],
        cancellation: &CancellationToken,
    ) -> Result<(tempfile::TempDir, Root), String> {
        let export = store
            .export_directory()
            .map_err(|error| cannot_export(&error))?;
        let restores_attributes = paths
            .iter()
            .any(|path| path.as_path().file_name() == Some(OsStr::new(ATTRIBUTES)));
        let command = if restores_attributes {
            rehearsed_restore(checkout, git, index, export.path(), paths)
                .map_err(|error| cannot_export(&error))?
        } else {
            let mut prefix = OsString::from("--prefix=");
            prefix.push(export.path());
            prefix.push("/");
            read_options(git.clone())
                .args([
                    "checkout-index",
                    "--ignore-skip-worktree-bits",
                    "-z",
                    "--stdin",
                ])
                .arg(prefix)
                .stdin(pathspec_input(paths))
        };
        self.repository
            .run_checked(&command, cancellation)
            .map_err(|error| cannot_export(&error))?;
        let root = Root::open_local(export.path()).map_err(|error| cannot_export(&error))?;
        Ok((export, root))
    }

    fn is_submodule(
        &self,
        git: &CommandSpec,
        path: &RepoPath,
        cancellation: &CancellationToken,
    ) -> Result<bool, String> {
        let command = read_options(git.clone())
            .args(["ls-files", "-s", "-z", "--"])
            .arg(path.as_os_str());
        let output = self
            .repository
            .run_checked(&command, cancellation)
            .map_err(|error| error.to_string())?;
        let entries = parse_index_entries(&output.stdout).map_err(|error| error.to_string())?;
        Ok(entries
            .iter()
            .any(|entry| entry.path == *path && entry.mode == GITLINK_MODE))
    }

    /// Lists the discards saved for this checkout, latest first.
    pub fn saved_discards(&self, worktree: &Path) -> io::Result<Vec<SavedDiscard>> {
        let checkout = DiscardCheckout::open(worktree, None).map_err(io::Error::other)?;
        Ok(listed_discards(&checkout)?
            .into_iter()
            .filter(|listed| listed.here)
            .map(|listed| listed.saved)
            .collect())
    }

    /// Lists the discards nobody has undone or dismissed and that aren't due
    /// to be cleared, latest first, with those that seem to be this checkout's
    /// but can't be put back into it.
    pub fn kept_discards(&self, worktree: &Path) -> io::Result<KeptDiscards> {
        let checkout = DiscardCheckout::open(worktree, None).map_err(io::Error::other)?;
        let mut kept = KeptDiscards::default();
        for listed in listed_discards(&checkout)? {
            if !listed.offered {
                continue;
            }
            if listed.here {
                kept.undoable.push(listed.saved);
            } else {
                kept.stranded.push(StrandedDiscard {
                    saved: listed.saved,
                    folder: listed.folder,
                    copies: listed.slots,
                });
            }
        }
        Ok(kept)
    }

    /// Leaves a discard out of [`Self::kept_discards`] from now on.
    pub fn dismiss_discard(
        &self,
        worktree: &Path,
        selected: Option<&fs_safety::Root>,
        id: &str,
    ) -> io::Result<()> {
        let checkout = DiscardCheckout::open(worktree, selected).map_err(io::Error::other)?;
        for store in Store::existing(checkout.root(), checkout.admin(), None)? {
            if store.dismiss(id)? {
                break;
            }
        }
        Ok(())
    }

    /// The files discarded in this checkout whose copies aren't due to go, by
    /// path. Undo puts them back only while the checkout is there. Those in its
    /// own Git directory go with a linked worktree; others are in a folder above
    /// it, which checkouts there share.
    pub fn discarded_files(&self, worktree: &Path) -> io::Result<Vec<DiscardedFile>> {
        let checkout = DiscardCheckout::open(worktree, None).map_err(io::Error::other)?;
        let until = Instant::now() + STORE_PATIENCE;
        let mut files = Vec::new();
        for store in Store::existing(checkout.root(), checkout.admin(), Some(until))? {
            files.extend(store.files(checkout.root())?);
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(files)
    }

    /// Puts back the paths of one discard. A path that changed since is left
    /// as it is, and its saved copy stays available: the answer names the
    /// discard again while there is still something to put back.
    pub fn restore_discarded(
        &self,
        worktree: &Path,
        selected: Option<&fs_safety::Root>,
        id: &str,
        cancellation: &CancellationToken,
    ) -> Result<Discarded, RepositoryError> {
        let checkout = DiscardCheckout::open(worktree, selected)?;
        checkout.validate_repository(self.repository, cancellation)?;
        let _protection = checkout.protect()?;
        let mut index_lock = checkout.lock_index().map_err(ValidationError::Io)?;
        let io_error = |error: io::Error| ValidationError::Io(error.to_string());
        let mut selected = None;
        for store in Store::existing(checkout.root(), checkout.admin(), None).map_err(io_error)? {
            if let Some((batch, paths)) =
                store.for_restore(checkout.root(), id).map_err(io_error)?
            {
                selected = Some((store, batch, paths));
                break;
            }
        }
        let Some((store, batch, paths)) = selected else {
            // This only words the refusal, so a failure must not replace it.
            let stranded = listed_discards(&checkout)
                .unwrap_or_default()
                .into_iter()
                .find(|listed| !listed.here && listed.saved.recovery == id);
            let reason = match stranded {
                Some(listed) => format!(
                    "this folder may have been moved or replaced since the discard; what it \
                     saved is kept in {}",
                    listed.folder.display()
                ),
                None => "nothing is left to put back: the files were already restored, or their \
                         saved copies have been cleared"
                    .into(),
            };
            return Ok(Discarded::nothing_saved(MutationOutcome::NotApplied {
                failure: MutationFailure::Rejected { reason },
            }));
        };
        let left = discard_recovery::left_by_git(&batch).map_err(io_error)?;
        let conflict = discard_recovery::conflict_record(&batch).map_err(io_error)?;
        let mut restored = Vec::new();
        let mut failures = Vec::new();
        for (slot, path) in paths {
            let outcome = if cancellation.is_cancelled() {
                Err("restore cancelled before moving the file".to_owned())
            } else {
                checkout
                    .check_locations()
                    .map_err(|error| error.to_string())
                    .and_then(|()| index_lock.check())
                    .and_then(|()| match &conflict {
                        Some(record) => self
                            .reopen_conflict(
                                &checkout,
                                record,
                                left.get(&slot).map(String::as_str),
                                &path,
                                &index_lock,
                                cancellation,
                            )
                            .map_err(|reason| match record.file {
                                true => discard_recovery::still_kept(&batch, &slot, &reason),
                                false => reason,
                            }),
                        None => Ok(()),
                    })
                    .and_then(|()| {
                        let put_back = match &conflict {
                            Some(record) if !record.file => {
                                discard_recovery::forget_nothing(&batch, &slot)
                            }
                            _ => discard_recovery::restore_path(
                                &batch,
                                &slot,
                                left.get(&slot).map(String::as_str),
                                checkout.root(),
                                &path,
                            ),
                        };
                        put_back.map_err(|error| error.to_string())
                    })
            };
            match outcome {
                Ok(()) => restored.push(path),
                Err(reason) => failures.push(MutationFailure::Path { path, reason }),
            }
        }
        if let Err(error) = discard_recovery::sync_restored(&batch, checkout.root(), &restored) {
            failures.push(MutationFailure::Rejected {
                reason: format!("the files were put back but could not be synced: {error}"),
            });
        }
        let done = store
            .for_restore(checkout.root(), id)
            .is_ok_and(|kept| kept.is_none_or(|(_, paths)| paths.is_empty()));
        if done && let Err(error) = store.remove_batch(&batch) {
            failures.push(MutationFailure::Rejected {
                reason: format!("the saved copies could not be cleared: {error}"),
            });
        }
        if let Err(error) = index_lock.release() {
            failures.push(MutationFailure::Rejected {
                reason: format!("could not release the restore index lock: {error}"),
            });
        }
        Ok(Discarded {
            outcome: report_discard(restored, failures),
            recovery: (!done).then(|| id.to_owned()),
            conflict: conflict.is_some(),
        })
    }
}

/// Checks that `body` contains only `@@` sections with the declared line counts.
/// This keeps a second file's patch from reaching `git apply`.
fn validate_hunks(body: &str) -> Result<(), &'static str> {
    fn counts(header: &str) -> Option<(u64, u64)> {
        let (ranges, _) = header.strip_prefix("@@ -")?.split_once(" @@")?;
        let (old, new) = ranges.split_once(" +")?;
        let number = |digits: &str| {
            digits
                .bytes()
                .all(|byte| byte.is_ascii_digit())
                .then(|| digits.parse::<u64>().ok())
                .flatten()
        };
        let count = |range: &str| {
            let (start, count) = range.split_once(',').unwrap_or((range, "1"));
            number(start).and(number(count))
        };
        Some((count(old)?, count(new)?))
    }
    let mut lines = body.split_inclusive('\n').peekable();
    if lines.peek().is_none() {
        return Err("the patch has no hunks");
    }
    while let Some(header) = lines.next() {
        let (mut old, mut new) = counts(header).ok_or("the patch has a malformed hunk header")?;
        if old == 0 && new == 0 {
            return Err("the patch has an empty hunk");
        }
        while old > 0 || new > 0 {
            let line = lines
                .next()
                .filter(|line| line.ends_with('\n'))
                .ok_or("a hunk is shorter than its header says")?;
            match line.as_bytes()[0] {
                b' ' if old > 0 && new > 0 => (old, new) = (old - 1, new - 1),
                b'-' if old > 0 => old -= 1,
                b'+' if new > 0 => new -= 1,
                _ => return Err("a hunk line does not match its header"),
            }
            // The line before it has no final newline.
            lines.next_if(|line| line.starts_with("\\ ") && line.ends_with('\n'));
        }
    }
    Ok(())
}

/// A patch file name as Git writes one: bare when it is plain printable
/// ASCII, otherwise C-quoted, which `git apply` reads back exactly.
fn quote_patch_name(name: &[u8]) -> Vec<u8> {
    if name
        .iter()
        .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'"' | b'\\'))
    {
        return name.to_vec();
    }
    let mut quoted = vec![b'"'];
    for &byte in name {
        match byte {
            b'"' | b'\\' => quoted.extend_from_slice(&[b'\\', byte]),
            b'\t' => quoted.extend_from_slice(b"\\t"),
            b'\n' => quoted.extend_from_slice(b"\\n"),
            b' ' => quoted.push(b' '),
            byte if byte.is_ascii_graphic() => quoted.push(byte),
            byte => quoted.extend_from_slice(format!("\\{byte:03o}").as_bytes()),
        }
    }
    quoted.push(b'"');
    quoted
}

const ATTRIBUTES: &str = ".gitattributes";

/// The restore of `paths`, run in the empty folder `export` instead of the
/// checkout. A restored `.gitattributes` changes how Git writes the files it
/// restores after it, but not those before it in the same folder's cache, so
/// only the same command over the same attributes files writes the same thing.
fn rehearsed_restore(
    checkout: &DiscardCheckout,
    git: &CommandSpec,
    index: &Path,
    export: &Path,
    paths: &[RepoPath],
) -> io::Result<CommandSpec> {
    let folders = paths
        .iter()
        .flat_map(|path| path.as_path().ancestors().skip(1))
        .collect::<HashSet<_>>();
    for folder in folders {
        let attributes = folder.join(ATTRIBUTES);
        // Git ignores one that is a link.
        let mut current = match fs_safety::metadata_beneath(checkout.root(), &attributes) {
            Ok(metadata) if metadata.is_file() => {
                fs_safety::open_beneath(checkout.root(), &attributes).map_err(io::Error::other)?
            }
            _ => continue,
        };
        std::fs::create_dir_all(export.join(folder))?;
        io::copy(
            &mut current,
            &mut std::fs::File::create(export.join(attributes))?,
        )?;
    }
    // Restoring refreshes the index, whose copy the real restore still needs.
    // No tracked path can be named `.git`, so nothing is written over this.
    let git_directory = export.join(".git");
    std::fs::create_dir(&git_directory)?;
    let copy = git_directory.join("index");
    fs::copy(index, &copy)?;
    // As `copy_index` keeps it, and for the same reason.
    fs::File::options()
        .write(true)
        .open(&copy)?
        .set_modified(fs::metadata(index)?.modified()?)?;
    Ok(read_options(git.clone())
        .args(["-c", "core.hooksPath=/dev/null"])
        .args([
            "restore",
            "--worktree",
            "--no-recurse-submodules",
            "--pathspec-from-file=-",
            "--pathspec-file-nul",
        ])
        .env("GIT_WORK_TREE", export)
        .env("GIT_INDEX_FILE", copy)
        .stdin(pathspec_input(paths)))
}

/// Every saved discard that seems to be this checkout's, latest first.
fn listed_discards(checkout: &DiscardCheckout) -> io::Result<Vec<Listed>> {
    let mut listed = Vec::new();
    for store in Store::existing(checkout.root(), checkout.admin(), None)? {
        listed.extend(store.list(checkout.root())?);
    }
    listed.sort_by_key(|listed| Reverse(listed.changed));
    Ok(listed)
}

fn cannot_export(error: &dyn std::fmt::Display) -> String {
    format!("could not tell what Git will restore: {error}")
}
/// The batch this discard saves into, begun when the first file needs it.
fn prepare_recovery<'a>(
    recovery: &'a mut Option<(Store, Batch)>,
    checkout: &DiscardCheckout,
    saveable: &[RepoPath],
) -> Result<&'a mut Batch, String> {
    if recovery.is_none() {
        let store = Store::open(checkout.root(), checkout.admin());
        let prepared = store.and_then(|store| {
            let batch = store.begin(checkout.root(), saveable)?;
            Ok((store, batch))
        });
        *recovery =
            Some(prepared.map_err(|error| format!("could not prepare discard recovery: {error}"))?);
    }
    let (_, batch) = recovery.as_mut().expect("prepared above");
    Ok(batch)
}

/// Closes the batch and names it, if it holds anything to put back.
fn finish_recovery(
    recovery: Option<(Store, Batch)>,
    failures: &mut Vec<MutationFailure>,
) -> Option<String> {
    let (store, batch) = recovery?;
    let id = batch.id();
    match store.finish(batch) {
        Ok(kept) => kept.then_some(id),
        Err(error) => {
            failures.push(MutationFailure::Rejected {
                reason: format!("could not finish discard recovery: {error}"),
            });
            Some(id)
        }
    }
}

fn discard_failures(paths: &[RepoPath], reason: String) -> Vec<MutationFailure> {
    paths
        .iter()
        .map(|path| MutationFailure::Path {
            path: path.clone(),
            reason: reason.clone(),
        })
        .collect()
}

/// Names exactly what a discard deleted and what it refused.
fn report_discard(paths: Vec<RepoPath>, mut failures: Vec<MutationFailure>) -> MutationOutcome {
    if failures.is_empty() {
        return MutationOutcome::Applied { paths };
    }
    if paths.is_empty() {
        // Nothing was deleted, so the request is retried whole and the first
        // reason is the one the caller acts on.
        return MutationOutcome::NotApplied {
            failure: failures.swap_remove(0),
        };
    }
    MutationOutcome::PartiallyApplied { paths, failures }
}

fn untracked_entry(
    root: &Root,
    path: &RepoPath,
) -> Result<Option<(Root, OsString, fs::Metadata)>, MutationFailure> {
    let reject = |reason: String| MutationFailure::Path {
        path: path.clone(),
        reason,
    };
    if path.as_path().iter().any(|component| component == ".git") {
        return Err(reject(
            "Git administrative paths cannot be discarded".into(),
        ));
    }
    let (parent, name) = match fs_safety::open_parent_beneath(root, path.as_path()) {
        Ok(found) => found,
        // Its folder is gone too, perhaps with the last file discarded.
        Err(error) if error.is_not_found() => return Ok(None),
        Err(error) => return Err(reject(error.to_string())),
    };
    match fs_safety::metadata_beneath(&parent, Path::new(&name)) {
        Ok(metadata) if metadata.is_symlink() || metadata.is_file() => {
            Ok(Some((parent, name, metadata)))
        }
        Ok(_) => Err(reject(
            "only regular files and symlinks can be discarded".into(),
        )),
        // Already gone: the requested end state is the current state.
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(reject(error.to_string())),
    }
}

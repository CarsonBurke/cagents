//! One conflicted path as a person sees it, and the side of it they keep.

use super::*;

/// One side of a conflicted path, as the index records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexVersion {
    pub mode: u32,
    pub oid: Oid,
}

/// Everything that makes a conflict the one a person looked at. Choosing a
/// side of any other is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShownConflict {
    /// Index stages 1, 2 and 3. A side that is `None` deleted the path or
    /// never had it.
    pub base: Option<IndexVersion>,
    pub ours: Option<IndexVersion>,
    pub theirs: Option<IndexVersion>,
    /// The `fingerprint` of the file, with whatever has been edited in it.
    pub file: String,
    pub head: Option<Oid>,
    pub operation: Option<OperationKind>,
    /// The rebase step, which can move on while `HEAD` stays.
    pub progress: Option<(u32, u32)>,
    /// The commit being applied, or a hash of the patch `git am` stopped at:
    /// skipping one moves on to the next while `HEAD` stays. `None` for what
    /// leaves no name behind, such as a stash.
    pub applying: Option<String>,
}

/// A conflict and what its sides are called. During a rebase Git's "ours" is
/// the branch being rebased onto, so neither side is ever called that here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    pub shown: ShownConflict,
    pub ours: String,
    pub theirs: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConflictSide {
    /// Index stage 2.
    Ours,
    /// Index stage 3.
    Theirs,
}

impl ShownConflict {
    pub fn side(&self, side: ConflictSide) -> Option<&IndexVersion> {
        match side {
            ConflictSide::Ours => self.ours.as_ref(),
            ConflictSide::Theirs => self.theirs.as_ref(),
        }
    }
}

/// Makes one side the file and its resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveConflictRequest {
    pub worktree: PathBuf,
    pub path: RepoPath,
    pub shown: ShownConflict,
    pub keep: ConflictSide,
}

/// The `fingerprint` of a path with nothing there.
#[doc(hidden)]
pub const ABSENT: &str = "absent";

/// The `fingerprint` of a directory, which says nothing of what is in it.
#[doc(hidden)]
pub const NOT_A_FILE: &str = "other";

/// What stands at `path`, exactly enough to notice any later change Git would
/// see. Of a file's mode that is only whether its owner may run it. Saved
/// discards keep this, so its form can't change.
#[cfg(any(feature = "ui", feature = "host"))]
#[doc(hidden)]
pub fn fingerprint(root: &fs_safety::Root, path: &Path) -> io::Result<String> {
    use std::os::unix::{ffi::OsStrExt as _, fs::MetadataExt as _};
    let metadata = match fs_safety::metadata_beneath(root, path) {
        Ok(metadata) => metadata,
        Err(error) if error.is_not_found() => return Ok(ABSENT.into()),
        Err(error) => return Err(io::Error::other(error)),
    };
    if metadata.is_symlink() {
        let target = fs_safety::read_link_beneath(root, path).map_err(io::Error::other)?;
        return Ok(format!(
            "link:{}",
            blake3::hash(target.as_os_str().as_bytes())
        ));
    }
    if !metadata.is_file() {
        return Ok(NOT_A_FILE.into());
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(fs_safety::open_beneath(root, path).map_err(io::Error::other)?)?;
    Ok(format!(
        "file:{:o}:{}",
        metadata.mode() & 0o100,
        hasher.finalize()
    ))
}

#[cfg(any(feature = "ui", feature = "host"))]
impl<E: ProcessExecutor> RepositoryService<E> {
    /// The conflict `path` is in now, or `None` when it is in none.
    pub fn shown_conflict(
        &self,
        root: &fs_safety::Root,
        path: &RepoPath,
        cancellation: &CancellationToken,
    ) -> Result<Option<ShownConflict>, RepositoryError> {
        let stages = self.index_entries(root.path(), path, cancellation)?;
        if !stages.iter().any(|entry| entry.stage != 0) {
            return Ok(None);
        }
        self.conflict_state(root, path, &stages, false, cancellation)
            .map(|(shown, _)| Some(shown))
    }

    /// What `path` is staged as, and [`Self::shown_conflict`] as it would be
    /// now, with no sides when the path is in no conflict.
    pub fn resolved_conflict(
        &self,
        root: &fs_safety::Root,
        path: &RepoPath,
        cancellation: &CancellationToken,
    ) -> Result<(Option<IndexVersion>, ShownConflict), RepositoryError> {
        let stages = self.index_entries(root.path(), path, cancellation)?;
        let (shown, _) = self.conflict_state(root, path, &stages, false, cancellation)?;
        Ok((version(&stages, 0), shown))
    }

    /// [`Self::shown_conflict`] of the `stages` just read, with its names.
    /// The file's fingerprint is taken here, so a caller that shows the file
    /// reads it afterwards: a write in between is then refused, not missed.
    pub(super) fn named_conflict(
        &self,
        root: &fs_safety::Root,
        path: &RepoPath,
        stages: &[IndexEntry],
        cancellation: &CancellationToken,
    ) -> Result<Conflict, RepositoryError> {
        let (shown, operation) = self.conflict_state(root, path, stages, true, cancellation)?;
        let worktree = root.path();
        let (ours, theirs) = match operation.as_ref().map(|operation| operation.kind) {
            Some(OperationKind::Rebase) => (
                format!("{} (new base)", self.rebased_onto(worktree, cancellation)?),
                self.commit_name(worktree, "REBASE_HEAD", cancellation)?
                    .map_or_else(
                        || "Your commit".to_owned(),
                        |name| format!("{name} (your commit)"),
                    ),
            ),
            kind => {
                let theirs = match kind {
                    Some(OperationKind::Merge) => operation
                        .and_then(|operation| merged_name(operation.message.as_deref()?))
                        .map_or_else(
                            || self.commit_name(worktree, "MERGE_HEAD", cancellation),
                            |name| Ok(Some(name)),
                        )?
                        .map(|name| format!("{name} (being merged)")),
                    Some(OperationKind::CherryPick) => self
                        .commit_name(worktree, "CHERRY_PICK_HEAD", cancellation)?
                        .map(|name| format!("{name} (being picked)")),
                    Some(OperationKind::Revert) => self
                        .commit_name(worktree, "REVERT_HEAD", cancellation)?
                        .map(|name| format!("Without {name}")),
                    Some(OperationKind::Rebase) | None => None,
                };
                let ours = match self.symbolic_head(worktree, cancellation)? {
                    Some(branch) => format!("{} (this branch)", branch.short_name()),
                    None => "The current commit".to_owned(),
                };
                (
                    ours,
                    theirs.unwrap_or_else(|| "The incoming version".to_owned()),
                )
            }
        };
        Ok(Conflict {
            shown,
            ours,
            theirs,
        })
    }

    fn conflict_state(
        &self,
        root: &fs_safety::Root,
        path: &RepoPath,
        stages: &[IndexEntry],
        read_message: bool,
        cancellation: &CancellationToken,
    ) -> Result<(ShownConflict, Option<InProgressOperation>), RepositoryError> {
        let worktree = root.path();
        let head = self.resolve_head(worktree, cancellation)?;
        let operation = self.operation_state(worktree, read_message, cancellation)?;
        let applying = self.applying(
            worktree,
            operation.as_ref().map(|operation| operation.kind),
            cancellation,
        )?;
        let file = fingerprint(root, path.as_path())
            .map_err(|error| ValidationError::Io(format!("{path}: {error}")))?;
        let shown = ShownConflict {
            base: version(stages, 1),
            ours: version(stages, 2),
            theirs: version(stages, 3),
            file,
            head,
            operation: operation.as_ref().map(|operation| operation.kind),
            progress: operation.as_ref().and_then(|operation| operation.progress),
            applying,
        };
        Ok((shown, operation))
    }

    /// What tells this step from another of the same operation.
    fn applying(
        &self,
        worktree: &Path,
        operation: Option<OperationKind>,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError> {
        let revision = match operation {
            Some(OperationKind::Merge) => "MERGE_HEAD",
            Some(OperationKind::Rebase) => "REBASE_HEAD",
            Some(OperationKind::CherryPick) => "CHERRY_PICK_HEAD",
            Some(OperationKind::Revert) => "REVERT_HEAD",
            None => {
                let command =
                    self.git_read(worktree, ["rev-parse", "--git-path", "rebase-apply/patch"]);
                let output = self.run_checked(&command, cancellation)?;
                let patch = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
                return Ok(fs::File::open(worktree.join(bytes_to_path(patch)))
                    .and_then(|patch| {
                        let mut hasher = blake3::Hasher::new();
                        hasher.update_reader(patch)?;
                        Ok(format!("patch:{}", hasher.finalize()))
                    })
                    .ok());
            }
        };
        Ok(self
            .resolve_optional_revision(worktree, revision, cancellation)?
            .map(|commit| commit.as_str().to_owned()))
    }

    /// The branch a rebase puts its commits on, or its commit when no branch,
    /// or more than one, is there.
    fn rebased_onto(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<String, RepositoryError> {
        let command = self.git_read(
            worktree,
            [
                "rev-parse",
                "--git-path",
                "rebase-merge/onto",
                "--git-path",
                "rebase-apply/onto",
            ],
        );
        let output = self.run_checked(&command, cancellation)?;
        let onto = output
            .stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .find_map(|line| fs::read_to_string(worktree.join(bytes_to_path(line))).ok())
            .and_then(|onto| Oid::parse_object(onto.trim()).ok());
        let Some(onto) = onto else {
            return Ok("The new base".to_owned());
        };
        for namespace in ["refs/heads", "refs/remotes"] {
            let points_at = format!("--points-at={}", onto.as_str());
            let command = self.git_read(
                worktree,
                [
                    "for-each-ref",
                    "--format=%(refname:lstrip=2)",
                    points_at.as_str(),
                    namespace,
                ],
            );
            let output = self.run_checked(&command, cancellation)?;
            let names = String::from_utf8_lossy(&output.stdout);
            let mut names = names.lines().filter(|name| !name.ends_with("/HEAD"));
            if let (Some(name), None) = (names.next(), names.next()) {
                return Ok(name.to_owned());
            }
        }
        Ok(self
            .commit_name(worktree, onto.as_str(), cancellation)?
            .unwrap_or_else(|| onto.short().to_owned()))
    }

    /// A commit's short ID and subject.
    fn commit_name(
        &self,
        worktree: &Path,
        revision: &str,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError> {
        let Some(oid) = self.resolve_optional_revision(worktree, revision, cancellation)? else {
            return Ok(None);
        };
        let command = self.git_read(
            worktree,
            [
                "log",
                "-1",
                "--no-show-signature",
                "--no-color",
                "--format=%s",
                oid.as_str(),
            ],
        );
        let output = self.run_checked(&command, cancellation)?;
        let subject = String::from_utf8_lossy(&output.stdout);
        Ok(Some(
            format!("{} {}", oid.short(), subject.trim())
                .trim_end()
                .to_owned(),
        ))
    }
}

#[cfg(any(feature = "ui", feature = "host"))]
fn version(stages: &[IndexEntry], stage: u8) -> Option<IndexVersion> {
    stages
        .iter()
        .find(|entry| entry.stage == stage)
        .map(|entry| IndexVersion {
            mode: entry.mode,
            oid: entry.oid.clone(),
        })
}

/// The branch or tag in the message Git prepares for a merge. A message
/// somebody wrote says nothing Git vouches for.
#[cfg(any(feature = "ui", feature = "host"))]
fn merged_name(message: &str) -> Option<String> {
    let named = [
        "Merge branch '",
        "Merge remote-tracking branch '",
        "Merge tag '",
    ]
    .iter()
    .find_map(|prefix| message.strip_prefix(prefix))?;
    let (name, _) = named.lines().next()?.split_once('\'')?;
    (!name.is_empty()).then(|| name.to_owned())
}

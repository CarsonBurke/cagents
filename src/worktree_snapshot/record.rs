//! Git's record of a worktree whose folder is gone. Git drops it without a
//! word for a new worktree in the same place, with whatever it alone holds.
use super::{ContentError, KeptCommits, abandoned, answer, checked, git_command, object};
use crate::{
    process::{CancellationToken, ProcessExecutor},
    repository::{RepositoryService, WorktreeRecord, git_read},
    worktree_content::Operation,
};
use cagents_repository::git::shell_word;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

const OPERATIONS: [(&str, Operation); 7] = [
    ("MERGE_HEAD", Operation::Merge),
    ("rebase-merge", Operation::Rebase),
    ("rebase-apply", Operation::Rebase),
    ("CHERRY_PICK_HEAD", Operation::CherryPick),
    ("REVERT_HEAD", Operation::Revert),
    ("BISECT_LOG", Operation::Bisect),
    ("sequencer", Operation::Sequencer),
];

/// What the worktree whose Git directory is `admin` is in the middle of.
pub fn unfinished_operation(admin: &Path) -> Option<Operation> {
    OPERATIONS
        .into_iter()
        .find(|(name, _)| admin.join(name).symlink_metadata().is_ok())
        .map(|(_, operation)| operation)
}

/// What retiring the record of a worktree whose folder is gone would lose:
/// Git keeps a worktree's index, unfinished operation, private refs and
/// submodule repositories in `admin`, not in the folder.
pub fn record_loss(
    admin: &Path,
    cancellation: &CancellationToken,
) -> Result<Option<String>, ContentError> {
    if let Some(operation) = unfinished_operation(admin) {
        return Ok(Some(format!("an unfinished {operation}")));
    }
    let mut directory = OsString::from("--git-dir=");
    directory.push(admin);
    let git = |arguments: &[&str]| git_command(admin).arg(&directory).args(arguments);
    // As for a worktree that is still there, whose inspection blocks it.
    let storage = git(&["config", "--get", "extensions.refStorage"]);
    if answer(&storage, cancellation)?.is_some_and(|storage| storage.as_slice() != b"files\n") {
        return Ok(Some("reflogs that cagents can't read".into()));
    }
    let own_ref = object(
        &git(&[
            "for-each-ref",
            "--count=1",
            "--format=%(refname)",
            "refs/worktree/",
            "refs/bisect/",
            "refs/rewritten/",
        ]),
        cancellation,
    )?;
    if !own_ref.is_empty() {
        return Ok(Some(format!("the ref {own_ref}")));
    }
    match std::fs::read_dir(admin.join("modules")) {
        Ok(mut modules) => {
            if modules.next().is_some() {
                return Ok(Some("the repositories of its submodules".into()));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    // `git worktree add --no-checkout` leaves no index, so nothing staged.
    if !admin.join("index").try_exists()? {
        return Ok(None);
    }
    let head = git(&["rev-parse", "--verify", "--quiet", "HEAD"]);
    let staged = if answer(&head, cancellation)?.is_some() {
        let differs = git(&["diff-index"])
            .args(git_read::PLAIN_DIFF)
            .args(["--cached", "--quiet", "HEAD"]);
        answer(&differs, cancellation)?.is_none()
    } else {
        // Without a commit to compare with, everything in the index is staged.
        !checked(&git(&["ls-files", "--cached"]), cancellation)?.is_empty()
    };
    Ok(staged.then(|| "staged changes".into()))
}

/// Whether `folder` is there, or was deleted rather than being on a disk that
/// isn't connected: what is left of its path ends inside the folder that holds
/// the repository `common`, which is there.
///
/// A disk mounted inside that folder leaves its mount point behind, so its
/// worktrees pass for deleted. Only a mount table names a disk that isn't
/// mounted, and not every one. What Git's record alone holds is still checked.
fn is_there_or_deleted(folder: &Path, common: &Path) -> bool {
    if folder.is_dir() {
        return true;
    }
    // A link to nowhere is still there, and leads elsewhere.
    let nearest = folder.ancestors().find(|ancestor| {
        !matches!(
            ancestor.symlink_metadata(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        )
    });
    let Some(nearest) = nearest.and_then(|nearest| nearest.canonicalize().ok()) else {
        return false;
    };
    common.canonicalize().is_ok_and(|common| {
        common.ends_with(".git")
            && common
                .parent()
                .is_some_and(|checkout| nearest.is_dir() && nearest.starts_with(checkout))
    })
}

/// A worktree whose folder is gone, and what would go with Git's record of it
/// but for a snapshot.
#[derive(Debug)]
pub struct MissingWorktree {
    repository: PathBuf,
    admin: PathBuf,
    record: WorktreeRecord,
    abandoned: Vec<String>,
}

impl MissingWorktree {
    /// Refuses while the `record` that a new worktree would replace holds what
    /// no snapshot keeps. The refusal starts its advice with `elsewhere`, how
    /// to make the new worktree without replacing anything.
    ///
    /// The worktree's branch stays, as neither Git nor cagents deletes it for
    /// that. `common` is the Git directory of `repository`.
    ///
    /// Without the folder that held it, the worktree may be on a disk that
    /// isn't connected, and not be gone at all.
    pub fn check(
        service: &RepositoryService<impl ProcessExecutor>,
        repository: &Path,
        common: &Path,
        record: &WorktreeRecord,
        elsewhere: &str,
        cancellation: &CancellationToken,
    ) -> Result<Self, String> {
        let path = record.path.display();
        if let Some(parent) = record.path.parent()
            && !is_there_or_deleted(parent, common)
        {
            return Err(format!(
                "The folder {parent}, which held the worktree at {path}, can't be found. If it is \
                 on a disk that isn't connected, the worktree is still there: connect the disk \
                 first. {elsewhere} If you deleted {parent}, make it again as an empty folder, \
                 then try again.",
                parent = parent.display()
            ));
        }
        let gone = format!("The folder of the worktree at {path} is gone");
        let discard = format!(
            "`git worktree remove {}`",
            shell_word(&record.path.to_string_lossy())
        );
        let unreadable = |reason: String| {
            format!("{gone}, and Git's record of it can't be read{reason}. {elsewhere}")
        };
        service
            .refuse_losing_detached_commits(repository, record, cancellation)
            .map_err(|refusal| format!("{gone}. {elsewhere} {refusal}"))?;
        let admin = crate::workspace_model::registered_linked_worktree(common, &record.path)
            .ok_or_else(|| unreadable(String::new()))?;
        if let Some(work) =
            record_loss(&admin, cancellation).map_err(|error| unreadable(format!(": {error}")))?
        {
            return Err(format!(
                "{gone}, but Git still keeps {work} for it. {elsewhere} If the folder moved, run \
                 `git worktree repair` in it. To discard {work}, run {discard}."
            ));
        }
        let abandoned =
            abandoned(repository, common, &admin, true, cancellation).map_err(|error| {
                format!("{gone}, and {error}. {elsewhere} To discard them, run {discard}.")
            })?;
        Ok(Self {
            repository: repository.to_owned(),
            admin,
            record: record.clone(),
            abandoned,
        })
    }

    /// Saves the commits that only its log still reaches, before the record
    /// goes.
    pub fn save(&self) -> Result<KeptCommits, String> {
        KeptCommits::save(&self.repository, &self.admin, &self.record, &self.abandoned)
    }
}

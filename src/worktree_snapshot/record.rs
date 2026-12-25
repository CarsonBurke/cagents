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
    if let Some(setting) = own_setting(admin, cancellation)? {
        return Ok(Some(format!("the setting {setting}")));
    }
    // `git worktree add --no-checkout` leaves no index, so nothing staged.
    if !admin.join("index").try_exists()? {
        return Ok(None);
    }
    // Without a commit it compares with nothing. A file that is only meant to
    // be added has no content to lose, and Git leaves it out. A submodule can
    // ask to be left out, but its staged commit would go all the same.
    let staged = git(&["diff"]).args(git_read::PLAIN_DIFF).args([
        "--cached",
        "--quiet",
        "--ignore-submodules=none",
    ]);
    let nothing = answer(&staged, cancellation)?.is_some();
    Ok((!nothing).then(|| "staged changes".into()))
}

/// A setting that somebody gave the worktree at `admin` alone. Git writes some
/// itself for a sparse checkout, whose patterns are chosen again as easily,
/// and gives a new worktree a copy of the main one's.
fn own_setting(
    admin: &Path,
    cancellation: &CancellationToken,
) -> Result<Option<String>, ContentError> {
    const SPARSE: [&[u8]; 3] = [
        b"core.sparsecheckout",
        b"core.sparsecheckoutcone",
        b"index.sparse",
    ];
    // Each a name, a newline and the value, and NUL after it.
    let settings = |file: PathBuf| {
        if !file.try_exists()? {
            return Ok(Vec::new());
        }
        let list = git_command(admin)
            .args(["config", "--null", "--list", "--file"])
            .arg(file);
        checked(&list, cancellation)
    };
    let own = settings(admin.join("config.worktree"))?;
    if own.is_empty() {
        return Ok(None);
    }
    let main = settings(admin.join("../../config.worktree"))?;
    Ok(own
        .split(|byte| *byte == 0)
        .filter(|setting| !setting.is_empty())
        .filter(|setting| {
            !main
                .split(|byte| *byte == 0)
                .any(|copied| copied == *setting)
        })
        .filter_map(|setting| setting.split(|byte| *byte == b'\n').next())
        .find(|name| !SPARSE.contains(name))
        .map(|name| String::from_utf8_lossy(name).into_owned()))
}

/// `folder`, or what is left of its path if it was deleted rather than being
/// on a disk that isn't connected: that ends inside the folder that holds the
/// repository `common`, which is there.
///
/// A disk leaves its mount point behind, which [`changed_since`] tells from the
/// folder that held a worktree.
fn left_of(folder: &Path, common: &Path) -> Option<PathBuf> {
    if folder.is_dir() {
        return Some(folder.to_owned());
    }
    // A link to nowhere is still there, and leads elsewhere.
    let nearest = folder
        .ancestors()
        .find(|ancestor| {
            !matches!(
                ancestor.symlink_metadata(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound
            )
        })?
        .canonicalize()
        .ok()?;
    let common = common.canonicalize().ok()?;
    let checkout = common.parent().filter(|_| common.ends_with(".git"))?;
    (nearest.is_dir() && nearest.starts_with(checkout)).then_some(nearest)
}

/// Whether anything was made in or deleted from `folder` itself since Git made
/// the record `admin`. If not, the worktree wasn't deleted from there, and the
/// folder is the mount point of a disk that isn't connected.
///
/// Such a mount point passes for the folder of a deleted worktree if something
/// else changed in it since. Only a mount table names a disk that isn't
/// mounted, and not every one. What Git's record alone holds is still checked.
fn changed_since(folder: &Path, admin: &Path) -> bool {
    let changed = |path: &Path| path.metadata().and_then(|found| found.modified());
    // Git writes this file once, when it makes the worktree.
    matches!(
        (changed(folder), changed(&admin.join("commondir"))),
        (Ok(folder), Ok(made)) if folder >= made
    )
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
        let parent = record.path.parent().unwrap_or(&record.path);
        let left = left_of(parent, common).ok_or_else(|| {
            format!(
                "The folder {parent}, which held the worktree at {path}, can't be found. If it is \
                 on a disk that isn't connected, the worktree is still there: connect the disk \
                 first. {elsewhere} If you deleted {parent}, make it again as an empty folder, \
                 then try again.",
                parent = parent.display()
            )
        })?;
        let gone = format!("The folder of the worktree at {path} is gone");
        let quoted = shell_word(&record.path.to_string_lossy());
        // Git would refuse too, but only once the new worktree has begun.
        if record.lock.locked {
            return Err(format!(
                "{gone}, but it is locked, as one is whose disk isn't always connected. \
                 {elsewhere} If you deleted the folder, run `git worktree unlock {quoted}`, then \
                 try again."
            ));
        }
        let discard = format!("`git worktree remove {quoted}`");
        let unreadable = |reason: String| {
            format!(
                "{gone}, and Git's record of it can't be read{reason}. {elsewhere} To discard \
                 the record, run {discard}."
            )
        };
        service
            .refuse_losing_detached_commits(repository, record, cancellation)
            .map_err(|refusal| format!("{gone}. {elsewhere} {refusal}"))?;
        let admin = crate::workspace_model::registered_linked_worktree(common, &record.path)
            .ok_or_else(|| unreadable(String::new()))?;
        if !changed_since(&left, &admin) {
            return Err(format!(
                "{gone}, but {left} hasn't changed since the worktree was made, so it wasn't \
                 deleted from there. If it is on a disk that isn't connected, connect the disk \
                 first. {elsewhere} To discard Git's record of it, run {discard}.",
                left = left.display()
            ));
        }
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

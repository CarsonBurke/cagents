//! What Git's record of a worktree still holds once its folder is gone. Git
//! drops it without a word for a new worktree in the same place, with whatever
//! it alone holds.

use super::*;
use crate::{
    process::shell_quote,
    worktree_cleanup::{Progress, cut_short_advice, underway},
    worktree_content::{Operation, merge_autostash, unfinished_operation},
    worktree_snapshot::{KeptCommits, abandoned},
};
use cagents_repository::git::locked_for_removal;

/// Work that Git keeps in a worktree's administrative directory rather than
/// in its folder or on a branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedWork {
    Unfinished(Operation),
    /// Uncommitted changes, in this commit.
    SetAside(String),
    /// The logs of a reftable repository, which may be all that knows some
    /// commits.
    Reflogs,
    /// A ref only that worktree has.
    Ref(String),
    Submodules,
    /// A setting that worktree alone has.
    Setting(String),
    Staged,
    /// Files discarded there, in this folder.
    Discarded(PathBuf),
}

impl fmt::Display for RecordedWork {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unfinished(operation) => write!(formatter, "an unfinished {operation}"),
            Self::SetAside(_) => formatter.write_str("changes that a merge set aside"),
            Self::Reflogs => formatter.write_str("reflogs that cagents can't read"),
            Self::Ref(name) => write!(formatter, "the ref {name}"),
            Self::Submodules => formatter.write_str("the repositories of its submodules"),
            Self::Setting(name) => write!(formatter, "the setting {name}"),
            Self::Staged => formatter.write_str("staged changes"),
            Self::Discarded(_) => formatter.write_str("discarded files kept for Undo"),
        }
    }
}

impl RecordedWork {
    /// The command that keeps it without the worktree's folder, if one does. It
    /// takes it out of the record `admin`, so that what else is there shows.
    pub fn keeping_command(&self, admin: &Path) -> Option<String> {
        match self {
            Self::SetAside(commit) => Some(format!(
                "git stash store {commit} && git --git-dir={} update-ref -d MERGE_AUTOSTASH",
                quoted(admin)
            )),
            _ => None,
        }
    }

    /// Where to copy it from by hand, if it is files. Undo knows a worktree by
    /// its folder, so it finds nothing for one that is made again.
    pub fn copying_advice(&self) -> Option<String> {
        let Self::Discarded(store) = self else {
            return None;
        };
        Some(format!(
            "Undo no longer finds them, so copy what you need from {}. The files in each folder \
             there are numbered from 0, in the order in which its {} names them after the \
             worktree.",
            store.display(),
            kept_discards::MANIFEST
        ))
    }
}

impl<E: ProcessExecutor> RepositoryService<E> {
    /// The work that retiring the record `admin` of a worktree whose folder
    /// is gone would lose. Its detached HEAD's commits are
    /// [`Self::refuse_losing_detached_commits`]'s to judge, and those that only
    /// its log reaches are [`abandoned`]'s to find.
    pub fn recorded_work(
        &self,
        admin: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<RecordedWork>, RepositoryError> {
        if let Some(operation) = unfinished_operation(admin) {
            return Ok(Some(RecordedWork::Unfinished(operation)));
        }
        let unreadable = |error: io::Error| ValidationError::Io(error.to_string());
        if let Some(commit) = merge_autostash(admin).map_err(unreadable)? {
            return Ok(Some(RecordedWork::SetAside(commit)));
        }
        // The answer of a command that says no with exit status 1.
        let answer = |arguments: &[&str]| -> Result<Option<Vec<u8>>, RepositoryError> {
            let command = self.record_read(admin, arguments);
            let output = self.run(&command, cancellation)?;
            match output.exit_code {
                Some(0) => Ok(Some(output.stdout)),
                Some(1) => Ok(None),
                _ => Err(git_failure(&command, output).into()),
            }
        };
        if answer(&["config", "--get", "extensions.refStorage"])?
            .is_some_and(|storage| storage.as_slice() != b"files\n")
        {
            return Ok(Some(RecordedWork::Reflogs));
        }
        let own_ref = self.run_checked(
            &self.record_read(
                admin,
                &[
                    "for-each-ref",
                    "--count=1",
                    "--format=%(refname)",
                    "refs/worktree/",
                    "refs/bisect/",
                    "refs/rewritten/",
                ],
            ),
            cancellation,
        )?;
        if !own_ref.stdout.is_empty() {
            let name = String::from_utf8_lossy(own_ref.stdout.trim_ascii_end()).into_owned();
            return Ok(Some(RecordedWork::Ref(name)));
        }
        if holds_submodules(admin).map_err(unreadable)? {
            return Ok(Some(RecordedWork::Submodules));
        }
        if let Some(name) = self.own_setting(admin, cancellation)? {
            return Ok(Some(RecordedWork::Setting(name)));
        }
        let discarded = || -> Result<Option<RecordedWork>, RepositoryError> {
            let store = kept_discards::find(admin).map_err(unreadable)?;
            Ok(store.map(RecordedWork::Discarded))
        };
        // `git worktree add --no-checkout` leaves no index, so nothing staged.
        if !admin.join("index").try_exists().map_err(unreadable)? {
            return discarded();
        }
        let [no_ext_diff, no_textconv] = git_read::PLAIN_DIFF;
        // Without a commit it compares with nothing.
        let staged_nothing = answer(&[
            "diff",
            no_ext_diff,
            no_textconv,
            "--cached",
            // `git add --intent-to-add` stages a name without its content,
            // which went with the folder.
            "--ita-invisible-in-index",
            // A submodule can ask to be left out, but its staged commit would
            // go all the same.
            "--ignore-submodules=none",
            "--quiet",
        ])?
        .is_some();
        if !staged_nothing {
            return Ok(Some(RecordedWork::Staged));
        }
        discarded()
    }

    /// How to get the missing worktree recorded at `admin` back at `path` with
    /// all that Git still keeps of it, each command on a line of its own.
    pub fn bring_back_advice(
        &self,
        admin: &Path,
        path: &Path,
        cancellation: &CancellationToken,
    ) -> Result<String, RepositoryError> {
        // `git merge --squash` and `git stash pop` leave conflicts without an
        // unfinished operation.
        let unmerged = self.run_checked(
            &self.record_read(admin, &["ls-files", "--unmerged", "-z"]),
            cancellation,
        )?;
        let conflicts = if unmerged.stdout.is_empty() {
            ""
        } else {
            // A hook that stages what it finds would settle every conflict.
            "\n\nFiles in conflict stay missing until you run this there for each. If one side \
             deleted it, use --ours or --theirs instead of --merge, whichever brings it back:\n\
             git -c core.hooksPath=/dev/null restore --merge FILE"
        };
        let submodules = if holds_submodules(admin)
            .map_err(|error| ValidationError::Io(error.to_string()))?
        {
            "\n\nSubmodule folders come back empty. Git keeps their commits and staged changes, \
             but git submodule update would check out the recorded commits and drop what is staged."
        } else {
            ""
        };
        Ok(format!(
            "To bring that worktree back, run:\n\
             {bring_back}{conflicts}{submodules}\n\n\
             If its folder was moved, run this in the folder instead:\n\
             git worktree repair",
            bring_back = bring_back_command(admin, path),
        ))
    }

    /// A setting that somebody gave the worktree at `admin` alone. Git writes
    /// some itself for a sparse checkout, whose patterns are chosen again as
    /// easily, and gives a new worktree a copy of the main one's.
    pub fn own_setting(
        &self,
        admin: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError> {
        const SPARSE: [&[u8]; 3] = [
            b"core.sparsecheckout",
            b"core.sparsecheckoutcone",
            b"index.sparse",
        ];
        // Each a name, a newline and the value, and NUL after it.
        let settings = |file: PathBuf| -> Result<Vec<u8>, RepositoryError> {
            let exists = file
                .try_exists()
                .map_err(|error| ValidationError::Io(error.to_string()))?;
            if !exists {
                return Ok(Vec::new());
            }
            let list = self
                .record_read(admin, &["config", "--null", "--list", "--file"])
                .arg(file);
            Ok(self.run_checked(&list, cancellation)?.stdout)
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
            // A name can hold an address.
            .map(|name| {
                cagents_os::credentials::without_credentials(&String::from_utf8_lossy(name))
            }))
    }

    /// A read of the record `admin` alone, whose folder is gone.
    fn record_read(&self, admin: &Path, arguments: &[&str]) -> CommandSpec {
        let mut directory = OsString::from("--git-dir=");
        directory.push(admin);
        let mut command = self.git_read(admin, [directory]);
        for name in git_read::INHERITED_OVERRIDES {
            command = command.env_remove(name);
        }
        command
            .args(arguments.iter().copied())
            // Replace refs could fake HEAD's tree.
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_NO_LAZY_FETCH", "1")
            .timeout(Duration::from_secs(120))
            .output_limits(MAX_FILE_INVENTORY_OUTPUT_BYTES, DEFAULT_STDERR_LIMIT)
    }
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
    /// Refuses while the `record`, which has to go for a new worktree, holds
    /// what no snapshot keeps, and says how to keep it. What can't be read
    /// refuses too. The advice starts with `elsewhere`, how to make the new
    /// worktree while the record stays.
    ///
    /// The worktree's branch stays, as neither Git nor cagents deletes it for
    /// that. `common` is the Git directory of `repository`.
    ///
    /// The worktree may also be on a disk that isn't connected, and not be
    /// gone at all.
    pub fn check(
        service: &RepositoryService<impl ProcessExecutor>,
        repository: &Path,
        common: &Path,
        record: &WorktreeRecord,
        elsewhere: &str,
        cancellation: &CancellationToken,
    ) -> Result<Self, String> {
        let path = &record.path;
        let place = path.display();
        let quoted = quoted(path);
        let parent = path.parent().unwrap_or(path);
        let left = left_of(parent, common).ok_or_else(|| {
            format!(
                "The folder {parent}, which held the worktree at {place}, can't be found. If it \
                 is on a disk that isn't connected, the worktree is still there: connect the disk \
                 first. {elsewhere} If you deleted {parent}, make it again as an empty folder, \
                 then try again.",
                parent = parent.display()
            )
        })?;
        // Until its deletion or restore ends, its files are only set aside, and
        // the lock is what leads them back.
        if let Some(reason) = record.lock.reason.as_deref()
            && locked_for_removal(reason)
        {
            if let Some(Progress::Abandoned(files)) = underway(repository, path, reason) {
                let advice = cut_short_advice(repository, path, files.as_deref());
                return Err(format!("{advice} {elsewhere}"));
            }
            return Err(format!(
                "cagents is still deleting or restoring the worktree at {place}. Try again in a \
                 moment. If it still says so after a few minutes and the app still lists that \
                 worktree, choose Delete worktree… for it: that finishes the job or says what to \
                 do. {elsewhere}"
            ));
        }
        // The window may show a project of another computer.
        let elsewhere = format!("{elsewhere} {ON_ANOTHER_DEVICE}");
        let gone = format!("The folder of the worktree at {place} is gone");
        // Git would refuse too, but only once the new worktree has begun.
        if record.lock.locked {
            return Err(format!(
                "{gone}, but it is locked, as one is whose disk isn't always connected. \
                 {elsewhere}\n\n\
                 If you deleted the folder, or its disk is gone for good, run this in the \
                 project, then try again:\n\
                 git worktree unlock {quoted}"
            ));
        }
        // Without `--force`, Git keeps a folder with changes that is back by
        // then.
        let discard =
            format!("run this in the project, then try again:\ngit worktree remove {quoted}");
        let unreadable = |reason: &dyn fmt::Display| {
            format!(
                "{gone}, and what Git still keeps of it can't be read: {reason}\n\n\
                 {elsewhere}\n\nTo discard it and any commits only it holds, {discard}"
            )
        };
        if let Some((short, count)) = service.unkept_commits(repository, record, cancellation)? {
            let (plural, them) = if count == 1 {
                ("", "it")
            } else {
                ("s", "them")
            };
            return Err(format!(
                "The worktree that was at {place} has {count} commit{plural} on no branch or tag \
                 here, pushed or not, which could go with Git's record of it. {elsewhere}\n\n\
                 To keep {them}, run this in the project, then try again:\n\
                 git branch NAME {short}"
            ));
        }
        let admin = crate::workspace_model::registered_linked_worktree(common, path)
            .ok_or_else(|| unreadable(&"its record is damaged"))?;
        if !changed_since(&left, &admin) {
            return Err(format!(
                "{gone}, but {left} hasn't changed since the worktree was made, so it may \
                 not have been deleted. If it is on a disk that isn't connected, connect the \
                 disk first. {elsewhere}\n\nIf you deleted the folder, or its disk is gone for \
                 good, run this, then try again:\n\
                 touch {touched}",
                left = left.display(),
                touched = self::quoted(&left),
            ));
        }
        if let Some(work) = service
            .recorded_work(&admin, cancellation)
            .map_err(|error| unreadable(&error))?
        {
            let bring_back = service
                .bring_back_advice(&admin, path, cancellation)
                .map_err(|error| unreadable(&error))?;
            let beside = will_go_too(repository, common, &admin, &work, cancellation);
            let keep = work
                .keeping_command(&admin)
                .map(|command| {
                    format!(
                        "To move them to the stash, run this in the project, then try again:\n\
                         {command}\n\n"
                    )
                })
                .or_else(|| work.copying_advice().map(|advice| format!("{advice}\n\n")))
                .unwrap_or_default();
            return Err(format!(
                "Git still keeps {work} of the worktree that was at {place}, which would go with \
                 Git's record of it. {elsewhere}\n\n{bring_back}{beside}\n\n\
                 {keep}To do without {work} and anything else only that record holds, {discard}"
            ));
        }
        let abandoned =
            abandoned(repository, common, &admin, true, cancellation).map_err(|error| {
                format!("{gone}, and {error}\n\n{elsewhere}\n\nTo discard them, {discard}")
            })?;
        Ok(Self {
            repository: repository.to_owned(),
            admin,
            record: record.clone(),
            abandoned,
        })
    }

    /// As [`Self::check`], for a record that is to go with `git worktree
    /// remove`, which saves nothing. So it also refuses while commits would go
    /// that [`Self::save`] keeps.
    pub fn check_unsaved(
        service: &RepositoryService<impl ProcessExecutor>,
        repository: &Path,
        common: &Path,
        record: &WorktreeRecord,
        elsewhere: &str,
        cancellation: &CancellationToken,
    ) -> Result<(), String> {
        let missing = Self::check(service, repository, common, record, elsewhere, cancellation)?;
        let commits = missing.abandoned.as_slice();
        if commits.is_empty() {
            return Ok(());
        }
        Err(format!(
            "Commits that the worktree that was at {place} moved away from would go with Git's \
             record of it. {elsewhere} {ON_ANOTHER_DEVICE}\n\n\
             {keep}\n\n\
             To do without {them}, run this in the project, then try again:\n\
             git worktree remove {quoted}",
            place = record.path.display(),
            keep = keep_commits(commits),
            them = if commits.len() == 1 { "it" } else { "them" },
            quoted = quoted(&record.path),
        ))
    }

    /// How to make a worktree on `branch` at `destination` some other way, which
    /// leaves the missing one of `record` as it is, for [`Self::check`].
    pub(super) fn elsewhere(
        record: &WorktreeRecord,
        destination: &Path,
        branch: &ValidatedBranchName,
    ) -> String {
        let holds = record.branch.as_deref() == Some(branch.full_ref().as_str());
        let other = match (holds, record.path == destination) {
            (true, true) => "another branch name and another destination",
            (true, false) => "another branch name",
            (false, _) => "another destination",
        };
        // Git keeps a branch to the worktree that has it.
        let held = if holds {
            format!("{} is checked out there. ", branch.as_str())
        } else {
            String::new()
        };
        format!("{held}To leave it as it is, choose {other}.")
    }

    /// The directory of Git's record that was looked at.
    pub fn admin(&self) -> &Path {
        &self.admin
    }

    /// Saves the commits that only its log still reaches, before the record
    /// goes.
    pub fn save(&self) -> Result<KeptCommits, String> {
        KeptCommits::save(&self.repository, &self.admin, &self.record, &self.abandoned)
    }
}

/// Whether the worktree recorded at `admin`, which isn't at `path`, may be on a
/// disk that isn't connected rather than deleted.
pub fn may_be_disconnected(path: &Path, common: &Path, admin: &Path) -> bool {
    left_of(path.parent().unwrap_or(path), common).is_none_or(|left| !changed_since(&left, admin))
}

/// `folder`, or what is left of its path if it was deleted rather than being
/// on a disk that isn't connected: that ends inside the folder that holds the
/// repository `common`, which is there.
///
/// A disk leaves its mount point behind, which [`may_be_disconnected`] tells
/// from the folder that held a worktree.
pub fn left_of(folder: &Path, common: &Path) -> Option<PathBuf> {
    if folder.is_dir() {
        return Some(folder.to_owned());
    }
    // A link to nowhere is still there, and leads elsewhere.
    let nearest = folder
        .ancestors()
        .find(|ancestor| {
            !matches!(
                ancestor.symlink_metadata(),
                Err(error) if error.kind() == io::ErrorKind::NotFound
            )
        })?
        .canonicalize()
        .ok()?;
    let common = common.canonicalize().ok()?;
    let checkout = common.parent().filter(|_| common.ends_with(".git"))?;
    (nearest.is_dir() && nearest.starts_with(checkout)).then_some(nearest)
}

/// Whether anything was made in or deleted from `folder` itself since Git made
/// the record `admin`. If not, the worktree may not have been deleted, and the
/// folder be the mount point of a disk that isn't connected.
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

/// Whether the worktree recorded at `admin` has repositories of submodules.
fn holds_submodules(admin: &Path) -> io::Result<bool> {
    match fs::read_dir(admin.join("modules")) {
        Ok(mut modules) => Ok(modules.next().is_some()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// A paragraph each on the commits that only the log of the missing worktree
/// recorded at `admin` still reaches and on the files discarded there, which go
/// along with the `work` its record holds. Empty without any.
pub fn will_go_too(
    repository: &Path,
    common: &Path,
    admin: &Path,
    work: &RecordedWork,
    cancellation: &CancellationToken,
) -> String {
    let commits = match abandoned(repository, common, admin, true, cancellation) {
        Ok(commits) if commits.is_empty() => String::new(),
        Ok(commits) => format!(
            "\n\nCommits it moved away from would go too. {}",
            keep_commits(&commits)
        ),
        Err(error) => format!("\n\nAlso, {error}."),
    };
    if matches!(work, RecordedWork::Discarded(_)) {
        return commits;
    }
    let files = match kept_discards::find(admin) {
        Ok(None) => String::new(),
        Ok(Some(store)) => format!(
            "\n\nDiscarded files kept for Undo would go too. They are in {}.",
            store.display()
        ),
        Err(error) => {
            format!(
                "\n\nWhether discarded files kept for Undo would go too can't be read: {error}."
            )
        }
    };
    commits + &files
}

/// How to keep `commits`, which nothing but a worktree's own log leads to.
fn keep_commits(commits: &[String]) -> String {
    match commits {
        [] => String::new(),
        [commit] => format!(
            "To keep it, run this in the project, then try again:\ngit branch NAME {commit}"
        ),
        // There can be dozens. One commit on top of them all keeps them, with
        // whichever tree.
        [first, ..] => format!(
            "To keep them, all on one new branch, run this in the project, then try again:\n\
             git branch NAME \"$(git commit-tree -m 'Kept commits' -p {parents} '{first}^{{tree}}')\"",
            parents = commits.join(" -p "),
        ),
    }
}

fn quoted(path: &Path) -> String {
    shell_quote(&path.to_string_lossy())
}

/// One line for a shell that makes the folder of the worktree recorded at
/// `admin` again at `path`, with its files as they were staged. It works from
/// anywhere and leaves what is staged, conflicts and submodules as they are.
/// It commits nothing: a commit made with only the record would run the
/// project's hooks on the files of the folder it is run in, and could store
/// those instead. A folder that has appeared there since is left alone.
fn bring_back_command(admin: &Path, path: &Path) -> String {
    let place = quoted(path);
    let parent = quoted(path.parent().unwrap_or(path));
    let marker = quoted(&path.join(".git"));
    let admin = quoted(admin);
    // Not `--merge`, which would also bring back conflicts already resolved.
    // A post-checkout hook that stages would record a file in conflict, which
    // isn't written, as deleted. `submodule.recurse` would reset submodules.
    format!(
        "mkdir -p {parent} && mkdir {place} && printf 'gitdir: %s\\n' {admin} > {marker} && \
         git -C {place} -c core.hooksPath=/dev/null restore --no-recurse-submodules \
         --ignore-unmerged ."
    )
}

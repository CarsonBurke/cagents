//! What Git's record of a worktree still holds once its folder is gone.

use super::*;
use crate::pull_request_signals::shell_quote;
use crate::worktree_content::{OPERATIONS, Operation};

/// Work that Git keeps in a worktree's administrative directory rather than
/// in its folder or on a branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedWork {
    Unfinished(Operation),
    /// A ref only that worktree has.
    Ref(String),
    Submodules,
    Staged,
}

impl fmt::Display for RecordedWork {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unfinished(operation) => write!(formatter, "an unfinished {operation}"),
            Self::Ref(name) => write!(formatter, "the ref {name}"),
            Self::Submodules => formatter.write_str("the repositories of its submodules"),
            Self::Staged => formatter.write_str("staged changes"),
        }
    }
}

impl<E: ProcessExecutor> RepositoryService<E> {
    /// The work that retiring the record `admin` of a worktree whose folder
    /// is gone would lose. Its detached HEAD's commits are
    /// [`Self::refuse_losing_detached_commits`]'s to judge.
    pub fn recorded_work(
        &self,
        admin: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<RecordedWork>, RepositoryError> {
        for (name, operation) in OPERATIONS {
            if admin.join(name).symlink_metadata().is_ok() {
                return Ok(Some(RecordedWork::Unfinished(operation)));
            }
        }
        let mut directory = OsString::from("--git-dir=");
        directory.push(admin);
        let read = |arguments: &[&str]| {
            let mut command = self.git_read(admin, [directory.clone()]);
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
        };
        // Whether a command that says no with exit status 1 says yes.
        let holds = |arguments: &[&str]| -> Result<bool, RepositoryError> {
            let command = read(arguments);
            let output = self.run(&command, cancellation)?;
            match output.exit_code {
                Some(0) => Ok(true),
                Some(1) => Ok(false),
                _ => Err(git_failure(&command, output).into()),
            }
        };
        let own_ref = self.run_checked(
            &read(&[
                "for-each-ref",
                "--count=1",
                "--format=%(refname)",
                "refs/worktree/",
                "refs/bisect/",
                "refs/rewritten/",
            ]),
            cancellation,
        )?;
        if !own_ref.stdout.is_empty() {
            let name = String::from_utf8_lossy(own_ref.stdout.trim_ascii_end()).into_owned();
            return Ok(Some(RecordedWork::Ref(name)));
        }
        let unreadable = |error: io::Error| ValidationError::Io(error.to_string());
        match fs::read_dir(admin.join("modules")) {
            Ok(mut modules) => {
                if modules.next().is_some() {
                    return Ok(Some(RecordedWork::Submodules));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(unreadable(error).into()),
        }
        // `git worktree add --no-checkout` leaves no index, so nothing staged.
        if !admin.join("index").try_exists().map_err(unreadable)? {
            return Ok(None);
        }
        // `git add --intent-to-add` stages a name without its content, which
        // went with the folder.
        let [no_ext_diff, no_textconv] = git_read::PLAIN_DIFF;
        let staged_nothing = if holds(&["rev-parse", "--verify", "--quiet", "HEAD"])? {
            holds(&[
                "diff-index",
                no_ext_diff,
                no_textconv,
                "--cached",
                "--ita-invisible-in-index",
                "--quiet",
                "HEAD",
            ])?
        } else {
            // Only `git diff` compares with nothing when there is no commit.
            holds(&[
                "diff",
                no_ext_diff,
                no_textconv,
                "--cached",
                "--ita-invisible-in-index",
                "--ignore-submodules=none",
                "--quiet",
            ])?
        };
        Ok((!staged_nothing).then_some(RecordedWork::Staged))
    }

    /// Refuses making a worktree at `path` over the record of one whose folder
    /// is gone while that record is all that holds some work, and says how to
    /// keep it. What can't be read refuses too.
    pub fn refuse_replacing_recorded_work(
        &self,
        repository: &Path,
        path: &Path,
        cancellation: &CancellationToken,
    ) -> Result<(), String> {
        let records = self
            .list_worktrees(repository, cancellation)
            .map_err(|error| error.to_string())?;
        let Some(record) = records.iter().find(|record| record.path == path) else {
            return Ok(());
        };
        let place = path.display();
        if let Some((short, count)) = self.unkept_commits(repository, record, cancellation)? {
            let (plural, them) = if count == 1 {
                ("", "it")
            } else {
                ("s", "them")
            };
            return Err(format!(
                "The worktree that was at {place} has {count} commit{plural} on no branch, tag \
                 or remote, which making a worktree there again would lose. Keep {them} with \
                 `git branch NAME {short}` in the project, then try again. {ELSEWHERE}"
            ));
        }
        let common = self
            .common_dir(repository, cancellation)
            .map_err(|error| error.to_string())?;
        let admin = crate::workspace_model::registered_linked_worktree(&common, path).ok_or_else(
            || format!("Git's record of the worktree that was at {place} could not be read, so it was kept."),
        )?;
        let Some(work) = self.recorded_work(&admin, cancellation).map_err(|error| {
            format!(
                "Could not check what Git still keeps of the worktree that was at {place}, \
                     so it was kept: {error}"
            )
        })?
        else {
            return Ok(());
        };
        let conflicts = match work {
            RecordedWork::Unfinished(_) => {
                " A file still in conflict comes back with `git restore --merge FILE` there."
            }
            _ => "",
        };
        Err(format!(
            "Git still keeps {work} of the worktree that was at {place}, which making a worktree \
             there again would lose. To bring that worktree back with it, run `{bring_back}`.\
             {conflicts} If its folder was moved, run `git worktree repair` in the folder instead. \
             To do without {work}, run `git worktree remove --force {quoted}` in the project, then \
             try again. {ELSEWHERE}",
            bring_back = bring_back_command(&admin, path),
            quoted = quoted(path),
        ))
    }
}

/// The window may show a project of another computer.
const ELSEWHERE: &str = "If the project is on another device, do this there.";

fn quoted(path: &Path) -> String {
    shell_quote(&path.to_string_lossy())
}

/// One line for a shell that makes the folder of the worktree recorded at
/// `admin` again at `path`, with its files as they were staged. It works from
/// anywhere, changes nothing in the record and commits nothing: a commit made
/// with only the record would run the project's hooks on the files of the
/// folder it is run in, and could store those instead. A folder that has
/// appeared there since is left alone.
fn bring_back_command(admin: &Path, path: &Path) -> String {
    let place = quoted(path);
    let parent = quoted(path.parent().unwrap_or(path));
    let marker = quoted(&path.join(".git"));
    let admin = quoted(admin);
    // Not `--merge`, which would also bring back conflicts already resolved.
    format!(
        "mkdir -p {parent} && mkdir {place} && printf 'gitdir: %s\\n' {admin} > {marker} && \
         git -C {place} restore --ignore-unmerged ."
    )
}

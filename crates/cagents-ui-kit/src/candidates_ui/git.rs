//! What the Candidates view reads from Git. Every function here blocks on Git
//! and belongs on a worker thread, never on the update thread.
//!
//! A candidate names its branch and the base ref it compares against; its
//! worktree may be gone, so reads run in the project's shared Git directory,
//! which holds every branch and object whichever checkouts remain.

use std::{
    collections::HashMap,
    ffi::OsString,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    candidates::Candidate,
    diff_view::{RenderedDiff, load_repository_diff},
    process::CancellationToken,
    repository::{DiffBasis, DiffEntry, Oid, RepositoryService, ValidatedRefName},
    settings::SyntaxTheme,
};

/// The most commits the Commits tab lists.
pub const MAX_COMMITS: usize = 250;
/// The most files a candidate's diff lists.
pub const MAX_FILES: usize = 400;
/// How many file diffs one read renders, so the first files show while the
/// rest are still being read.
pub const DIFF_BATCH: usize = 24;

fn service() -> RepositoryService {
    RepositoryService::system("git")
}

/// A branch identity's full ref. An identity that is not UTF-8 is encoded,
/// as the Work board encodes it.
fn branch_ref(branch: &str) -> OsString {
    let mut reference = OsString::from("refs/heads/");
    reference.push(crate::work::branch_name(branch));
    reference
}

fn run(
    git: &RepositoryService,
    directory: &Path,
    arguments: Vec<OsString>,
    cancellation: &CancellationToken,
) -> Result<Vec<u8>, String> {
    let command = git
        .git_read(directory, arguments)
        .env("GIT_NO_LAZY_FETCH", "1");
    git.run_checked(&command, cancellation)
        .map(|output| output.stdout)
        .map_err(|error| error.to_string())
}

/// A commit as the Commits tab and the timeline name it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    pub oid: String,
    pub subject: String,
    pub author: String,
    pub at_ms: u64,
}

/// Four fields a commit. `log -z` ends each record with a NUL of its own, so
/// the format must not end with one: every field, the last included, is then
/// NUL-ended exactly once.
const COMMIT_FORMAT: &str = "--format=%H%x00%an%x00%at%x00%s";

fn parse_commits(output: &[u8]) -> Vec<Commit> {
    let fields: Vec<&[u8]> = output.split(|byte| *byte == 0).collect();
    fields
        .chunks(4)
        .filter_map(|chunk| {
            let [oid, author, at, subject] = chunk else {
                return None;
            };
            let oid = String::from_utf8_lossy(oid).trim().to_owned();
            if oid.is_empty() {
                return None;
            }
            Some(Commit {
                oid,
                author: String::from_utf8_lossy(author).into_owned(),
                at_ms: String::from_utf8_lossy(at)
                    .trim()
                    .parse::<u64>()
                    .unwrap_or_default()
                    .saturating_mul(1000),
                subject: String::from_utf8_lossy(subject).into_owned(),
            })
        })
        .collect()
}

/// The candidate's commits that its base does not have, newest first.
pub fn commits(candidate: &Candidate) -> Result<Vec<Commit>, String> {
    let git = service();
    let cancellation = CancellationToken::new();
    let mut range = OsString::from(&candidate.base_branch);
    range.push("..");
    range.push(branch_ref(&candidate.branch));
    let output = run(
        &git,
        &candidate.project,
        vec![
            "log".into(),
            crate::repository::git_read::NO_SIGNATURES.into(),
            "--no-color".into(),
            "-z".into(),
            COMMIT_FORMAT.into(),
            format!("--max-count={MAX_COMMITS}").into(),
            range,
            "--".into(),
        ],
        &cancellation,
    )?;
    Ok(parse_commits(&output))
}

/// The subjects of the commits the timeline names, which it records only by
/// object ID.
pub fn describe(project: &Path, oids: &[String]) -> HashMap<String, Commit> {
    if oids.is_empty() {
        return HashMap::new();
    }
    let git = service();
    let mut arguments: Vec<OsString> = vec![
        "log".into(),
        crate::repository::git_read::NO_SIGNATURES.into(),
        "--no-color".into(),
        "--no-walk=unsorted".into(),
        "-z".into(),
        COMMIT_FORMAT.into(),
        "--ignore-missing".into(),
    ];
    // Only full object IDs, which cannot be read as options.
    arguments.extend(
        oids.iter()
            .filter(|oid| oid.len() >= 40 && oid.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .map(OsString::from),
    );
    arguments.push("--".into());
    run(&git, project, arguments, &CancellationToken::new())
        .map(|output| {
            parse_commits(&output)
                .into_iter()
                .map(|commit| (commit.oid.clone(), commit))
                .collect()
        })
        .unwrap_or_default()
}

/// A candidate's comparison: what it changes and the commits it is between.
#[derive(Debug, Clone)]
pub struct Comparison {
    pub head: String,
    pub merge_base: String,
    pub base_ref: String,
    pub directory: PathBuf,
    pub files: Vec<DiffEntry>,
    /// Files past [`MAX_FILES`] that are not listed.
    pub omitted: usize,
}

impl Comparison {
    fn basis(&self) -> Result<DiffBasis, String> {
        Ok(DiffBasis::MergeBaseToHead {
            base_ref: ValidatedRefName::parse(self.base_ref.clone())
                .map_err(|error| error.to_string())?,
            head: Oid::parse_object(self.head.clone()).map_err(|error| error.to_string())?,
            merge_base: Oid::parse_object(self.merge_base.clone())
                .map_err(|error| error.to_string())?,
        })
    }
}

/// Where a candidate's objects are read: its worktree while it exists, for
/// the paths a person knows, else the project's shared Git directory.
fn directory(candidate: &Candidate) -> &Path {
    if candidate.worktree_gone {
        &candidate.project
    } else {
        &candidate.worktree
    }
}

/// The candidate's changed files and the comparison they belong to, with no
/// file's diff read yet.
pub fn compare(candidate: &Candidate) -> Result<Comparison, String> {
    let git = service();
    let cancellation = CancellationToken::new();
    let directory = directory(candidate).to_path_buf();
    let mut head_ref = branch_ref(&candidate.branch);
    head_ref.push("^{commit}");
    let mut base_ref = OsString::from(&candidate.base_branch);
    base_ref.push("^{commit}");
    let output = run(
        &git,
        &directory,
        vec![
            "rev-parse".into(),
            "--verify".into(),
            "--end-of-options".into(),
            head_ref,
        ],
        &cancellation,
    )
    .map_err(|_| format!("The branch {} no longer exists", candidate.branch))?;
    let head = String::from_utf8_lossy(&output).trim().to_owned();
    let output = run(
        &git,
        &directory,
        vec![
            "rev-parse".into(),
            "--verify".into(),
            "--end-of-options".into(),
            base_ref,
        ],
        &cancellation,
    )
    .map_err(|_| {
        format!(
            "The base {} no longer exists",
            short_ref(&candidate.base_branch)
        )
    })?;
    let base = String::from_utf8_lossy(&output).trim().to_owned();
    let output = run(
        &git,
        &directory,
        vec![
            "merge-base".into(),
            base.clone().into(),
            head.clone().into(),
        ],
        &cancellation,
    )
    .map_err(|_| "The branch shares no history with its base".to_owned())?;
    let merge_base = String::from_utf8_lossy(&output).trim().to_owned();
    let old = Oid::parse_object(merge_base.clone()).map_err(|error| error.to_string())?;
    let new = Oid::parse_object(head.clone()).map_err(|error| error.to_string())?;
    let mut entries = git
        .range_diff_entries(&directory, &old, &new, &cancellation)
        .map_err(|error| error.to_string())?;
    let omitted = entries.len().saturating_sub(MAX_FILES);
    entries.truncate(MAX_FILES);
    Ok(Comparison {
        head,
        merge_base,
        base_ref: candidate.base_branch.clone(),
        directory,
        files: entries,
        omitted,
    })
}

/// Renders the diffs of `files`, by index into the comparison's files.
pub fn render(
    comparison: &Comparison,
    files: &[usize],
    theme: SyntaxTheme,
) -> Vec<(usize, Arc<RenderedDiff>)> {
    let cancellation = CancellationToken::new();
    let basis = match comparison.basis() {
        Ok(basis) => basis,
        Err(error) => {
            let failed = Arc::new(RenderedDiff::Error(error));
            return files.iter().map(|index| (*index, failed.clone())).collect();
        }
    };
    files
        .iter()
        .filter_map(|index| {
            let file = comparison.files.get(*index)?;
            let diff = load_repository_diff(
                &comparison.directory,
                file.path.as_path(),
                &basis,
                file.old_path.as_ref().map(|path| path.as_path()),
                theme,
                cosmic::iced::Font::MONOSPACE,
                &cancellation,
            );
            Some((*index, Arc::new(diff)))
        })
        .collect()
}

/// A ref as a person names it: `main` for `refs/heads/main`, and
/// `origin/main` for `refs/remotes/origin/main`.
pub fn short_ref(reference: &str) -> &str {
    reference
        .strip_prefix("refs/heads/")
        .or_else(|| reference.strip_prefix("refs/remotes/"))
        .unwrap_or(reference)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commits_are_read_from_nul_separated_records() {
        // As `git log -z --format=%H%x00%an%x00%at%x00%s` writes them.
        let output = b"aaaa\0Ada\x001700000000\0First line\0bbbb\0Grace\x001700000060\0Second\0";
        let commits = parse_commits(output);
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].oid, "aaaa");
        assert_eq!(commits[0].subject, "First line");
        assert_eq!(commits[0].at_ms, 1_700_000_000_000);
        assert_eq!(commits[1].author, "Grace");
    }

    #[test]
    fn commits_read_from_git_keep_their_fields_apart() {
        let root = tempfile::tempdir().unwrap();
        let git = |arguments: &[&str]| {
            let output = std::process::Command::new("git")
                .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(arguments)
                .current_dir(root.path())
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "--quiet"]);
        let mut oids = Vec::new();
        for subject in ["First", "Second", "Third"] {
            git(&["commit", "--quiet", "--allow-empty", "-m", subject]);
            oids.push(git(&["rev-parse", "HEAD"]));
        }
        let commits = describe(root.path(), &oids);
        assert_eq!(commits.len(), 3);
        for (oid, subject) in oids.iter().zip(["First", "Second", "Third"]) {
            let commit = &commits[oid];
            assert_eq!(commit.subject, subject);
            assert_eq!(commit.author, "Ada");
            assert!(commit.at_ms > 0);
        }
    }

    #[test]
    fn refs_read_as_people_name_them() {
        assert_eq!(short_ref("refs/heads/main"), "main");
        assert_eq!(short_ref("refs/remotes/origin/main"), "origin/main");
        assert_eq!(short_ref("main"), "main");
    }
}

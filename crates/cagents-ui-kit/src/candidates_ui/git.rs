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
    time::SystemTime,
};

use crate::{
    candidates::Candidate,
    diff_view::{RenderedDiff, load_repository_diff},
    process::CancellationToken,
    repository::{
        ChangeArea, ChangedPath, DiffBasis, DiffEntry, Oid, ProcessFailureKind, RepositoryError,
        RepositoryService, ValidatedRefName,
    },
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

/// What a candidate's commits and changes are read between. While neither
/// moves, both read the same: a base that went on without taking any of the
/// branch's commits changes neither.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tips {
    pub head: String,
    /// `None` for a branch that shares no history with its base.
    pub merge_base: Option<String>,
}

/// Where the candidate's branch and base are now.
pub fn tips(candidate: &Candidate) -> Result<Tips, String> {
    resolve(
        &service(),
        &candidate.project,
        candidate,
        &CancellationToken::new(),
    )
    .map(|between| between.tips)
}

/// The commit a reference names.
fn commit(
    git: &RepositoryService,
    directory: &Path,
    mut reference: OsString,
    cancellation: &CancellationToken,
) -> Result<String, String> {
    reference.push("^{commit}");
    let output = run(
        git,
        directory,
        vec![
            "rev-parse".into(),
            "--verify".into(),
            "--end-of-options".into(),
            reference,
        ],
        cancellation,
    )?;
    Ok(String::from_utf8_lossy(&output).trim().to_owned())
}

/// A base's full name. What was filed has it in full; the Work board has it
/// as a person says it, such as `origin/main`.
fn full_base(
    git: &RepositoryService,
    directory: &Path,
    base: &str,
    cancellation: &CancellationToken,
) -> String {
    if base.starts_with("refs/") {
        return base.to_owned();
    }
    ["refs/remotes/", "refs/heads/"]
        .into_iter()
        .map(|kind| format!("{kind}{base}"))
        .find(|full| commit(git, directory, OsString::from(full), cancellation).is_ok())
        .unwrap_or_else(|| base.to_owned())
}

/// What a candidate is read between.
struct Between {
    tips: Tips,
    /// The base's own commit, and its full name.
    base: String,
    base_ref: String,
}

fn resolve(
    git: &RepositoryService,
    directory: &Path,
    candidate: &Candidate,
    cancellation: &CancellationToken,
) -> Result<Between, String> {
    let head = commit(git, directory, branch_ref(&candidate.branch), cancellation)
        .map_err(|_| format!("The branch {} no longer exists", candidate.branch))?;
    let base_ref = full_base(git, directory, &candidate.base_branch, cancellation);
    let base = commit(git, directory, OsString::from(&base_ref), cancellation).map_err(|_| {
        format!(
            "The base {} no longer exists",
            short_ref(&candidate.base_branch)
        )
    })?;
    let command = git
        .git_read(directory, ["merge-base", base.as_str(), head.as_str()])
        .env("GIT_NO_LAZY_FETCH", "1");
    let output = git
        .run(&command, cancellation)
        .map_err(|error| error.to_string())?;
    let merge_base = match output.exit_code {
        Some(0) => Some(String::from_utf8_lossy(&output.stdout).trim().to_owned()),
        // How Git says there is none.
        Some(1) => None,
        _ => {
            return Err(format!(
                "The branch couldn’t be compared with its base: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
    };
    Ok(Between {
        tips: Tips { head, merge_base },
        base,
        base_ref,
    })
}

/// A candidate's commits, and the tips they were read between.
#[derive(Debug, Clone)]
pub struct Log {
    pub tips: Tips,
    pub commits: Vec<Commit>,
}

/// The candidate's commits that its base does not have, newest first.
pub fn commits(candidate: &Candidate) -> Result<Log, String> {
    let git = service();
    let cancellation = CancellationToken::new();
    let Between { tips, base, .. } = resolve(&git, &candidate.project, candidate, &cancellation)?;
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
            format!("{base}..{}", tips.head).into(),
            "--".into(),
        ],
        &cancellation,
    )?;
    Ok(Log {
        tips,
        commits: parse_commits(&output),
    })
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
    /// `None` for a branch that shares no history with its base, of which
    /// only what isn't committed is listed.
    pub merge_base: Option<String>,
    pub base_ref: String,
    /// Where its commits are read, which outlasts its worktree.
    pub directory: PathBuf,
    /// Where what isn't committed is read.
    pub worktree: PathBuf,
    /// What its commits change, then what isn't committed.
    pub files: Vec<DiffEntry>,
    /// What there is to know of each uncommitted file, which come last among
    /// `files`: only a branch nothing was filed from has any.
    pub uncommitted: Vec<Uncommitted>,
    /// Files past [`MAX_FILES`] that are not listed.
    pub omitted: usize,
    /// What `files` leaves out for another reason.
    pub gaps: Vec<Gap>,
}

/// Something a branch changes, or may, that its comparison doesn't have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gap {
    /// Nothing says what its commits change.
    NoSharedHistory,
    /// Git couldn't say what isn't committed.
    Uncommitted,
    /// There are more untracked files than Git's answer may hold.
    Untracked,
}

impl Gap {
    pub fn words(self) -> &'static str {
        match self {
            Self::NoSharedHistory => "The branch shares no history with its base",
            Self::Uncommitted => "Uncommitted changes couldn’t be read",
            Self::Untracked => "Too many untracked files to list, so none of them are shown",
        }
    }
}

/// A change in the worktree that no commit has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Uncommitted {
    pub area: ChangeArea,
    /// What the index holds, and when the file was written and how long it
    /// is: another of either is another change under the same path.
    index_oid: Option<String>,
    written: Option<(SystemTime, u64)>,
}

impl Uncommitted {
    #[cfg(test)]
    pub fn for_test(area: ChangeArea) -> Self {
        Self {
            area,
            index_oid: None,
            written: None,
        }
    }

    fn of(worktree: &Path, change: &ChangedPath) -> Self {
        let file = std::fs::symlink_metadata(worktree.join(change.path.as_path())).ok();
        Self {
            area: change.area,
            index_oid: change.index_oid.clone(),
            written: file.and_then(|file| Some((file.modified().ok()?, file.len()))),
        }
    }
}

impl Comparison {
    /// Whether this is what the candidate changes at these tips.
    pub fn is_at(&self, tips: &Tips) -> bool {
        self.head == tips.head && self.merge_base == tips.merge_base
    }

    /// Whether the two are between the same commits.
    fn shares_tips(&self, other: &Self) -> bool {
        self.head == other.head && self.merge_base == other.merge_base
    }

    /// Whether this is what `other` is, down to what isn't committed.
    pub fn is_same(&self, other: &Self) -> bool {
        self.shares_tips(other)
            && self.files == other.files
            && self.uncommitted == other.uncommitted
            && self.omitted == other.omitted
            && self.gaps == other.gaps
    }

    /// What there is to know of a file that isn't committed, or `None` for
    /// what a commit changes.
    pub fn uncommitted(&self, file: usize) -> Option<&Uncommitted> {
        let committed = self.files.len() - self.uncommitted.len();
        self.uncommitted.get(file.checked_sub(committed)?)
    }

    /// Each file's place, by its path and where it isn't committed.
    fn places(&self) -> HashMap<(&Path, Option<ChangeArea>), usize> {
        (self.files.iter().enumerate())
            .map(|(place, file)| {
                let area = self.uncommitted(place).map(|uncommitted| uncommitted.area);
                ((file.path.as_path(), area), place)
            })
            .collect()
    }

    /// Where each of these files is in `next`, and whether its change is the
    /// same there.
    pub fn carried(&self, next: &Self) -> HashMap<usize, (usize, bool)> {
        let same_tips = self.shares_tips(next);
        let places = next.places();
        self.places()
            .into_iter()
            .filter_map(|(file, place)| {
                let moved = *places.get(&file)?;
                let same = same_tips
                    && self.files[place] == next.files[moved]
                    && self.uncommitted(place) == next.uncommitted(moved);
                Some((place, (moved, same)))
            })
            .collect()
    }

    /// What a file is compared between.
    fn basis(&self, file: usize) -> Result<DiffBasis, String> {
        match self.uncommitted(file).map(|uncommitted| uncommitted.area) {
            Some(ChangeArea::Staged) => return Ok(DiffBasis::HeadToIndex),
            Some(_) => return Ok(DiffBasis::IndexToWorktree),
            None => {}
        }
        let merge_base = (self.merge_base.clone()).ok_or(Gap::NoSharedHistory.words())?;
        Ok(DiffBasis::MergeBaseToHead {
            base_ref: ValidatedRefName::parse(self.base_ref.clone())
                .map_err(|error| error.to_string())?,
            head: Oid::parse_object(self.head.clone()).map_err(|error| error.to_string())?,
            merge_base: Oid::parse_object(merge_base).map_err(|error| error.to_string())?,
        })
    }
}

/// The candidate's changed files and the comparison they belong to, with no
/// file's diff read yet.
pub fn compare(candidate: &Candidate) -> Result<Comparison, String> {
    let comparison = compare_commits(candidate)?;
    if comparison.merge_base.is_none() {
        return Err(Gap::NoSharedHistory.words().to_owned());
    }
    Ok(comparison)
}

/// What the candidate's commits change, which is nothing where they share no
/// history with its base.
fn compare_commits(candidate: &Candidate) -> Result<Comparison, String> {
    let git = service();
    let cancellation = CancellationToken::new();
    // Not in its worktree, whose folder may be gone while the branch is not.
    let directory = candidate.project.clone();
    let Between {
        tips: Tips { head, merge_base },
        base_ref,
        ..
    } = resolve(&git, &directory, candidate, &cancellation)?;
    let mut files = match &merge_base {
        Some(merge_base) => {
            let old = Oid::parse_object(merge_base.clone()).map_err(|error| error.to_string())?;
            let new = Oid::parse_object(head.clone()).map_err(|error| error.to_string())?;
            git.range_diff_entries(&directory, &old, &new, &cancellation)
                .map_err(|error| error.to_string())?
        }
        None => Vec::new(),
    };
    let omitted = files.len().saturating_sub(MAX_FILES);
    files.truncate(MAX_FILES);
    Ok(Comparison {
        head,
        merge_base,
        base_ref,
        directory,
        worktree: candidate.worktree.clone(),
        files,
        uncommitted: Vec::new(),
        omitted,
        gaps: Vec::new(),
    })
}

/// What a branch nothing was filed from changes: as [`compare`], and then
/// what its worktree holds that isn't committed, which is all there is to
/// list of one that shares no history with its base.
pub fn compare_branch(candidate: &Candidate) -> Result<Comparison, String> {
    let mut comparison = compare_commits(candidate)?;
    if comparison.merge_base.is_none() {
        comparison.gaps.push(Gap::NoSharedHistory);
    }
    if candidate.worktree_gone {
        return Ok(comparison);
    }
    let git = service();
    let cancellation = CancellationToken::new();
    let worktree = &candidate.worktree;
    let (status, too_many_untracked) = match git.status(worktree, &cancellation) {
        Err(RepositoryError::Process(failure))
            if failure.kind == ProcessFailureKind::OutputLimit =>
        {
            // The files Git tracks still are listed.
            let status = git.status_with_untracked(worktree, false, &cancellation);
            (status, true)
        }
        status => (status, false),
    };
    let Ok(status) = status else {
        comparison.gaps.push(Gap::Uncommitted);
        return Ok(comparison);
    };
    // Its worktree can have gone on to another branch since it was listed.
    let named = crate::work::branch_name(&candidate.branch);
    let elsewhere = named.to_str().is_some_and(|branch| {
        status
            .branch()
            .is_some_and(|checked_out| checked_out != branch)
    });
    if elsewhere {
        return Ok(comparison);
    }
    if too_many_untracked {
        comparison.gaps.push(Gap::Untracked);
    }
    comparison.omitted += status.entries.len().saturating_sub(MAX_FILES);
    for change in status.entries.iter().take(MAX_FILES) {
        comparison
            .uncommitted
            .push(Uncommitted::of(worktree, change));
        comparison.files.push(DiffEntry {
            path: change.path.clone(),
            old_path: change.old_path.clone(),
            kind: change.kind,
            added_lines: change.added_lines,
            removed_lines: change.removed_lines,
        });
    }
    Ok(comparison)
}

/// Renders the diffs of `files`, by index into the comparison's files.
pub fn render(
    comparison: &Comparison,
    files: &[usize],
    theme: SyntaxTheme,
) -> Vec<(usize, Arc<RenderedDiff>)> {
    let cancellation = CancellationToken::new();
    files
        .iter()
        .filter_map(|index| {
            let file = comparison.files.get(*index)?;
            let directory = if comparison.uncommitted(*index).is_some() {
                &comparison.worktree
            } else {
                &comparison.directory
            };
            let diff = match comparison.basis(*index) {
                Ok(basis) => load_repository_diff(
                    directory,
                    file.path.as_path(),
                    &basis,
                    file.old_path.as_ref().map(|path| path.as_path()),
                    theme,
                    cosmic::iced::Font::MONOSPACE,
                    &cancellation,
                ),
                Err(error) => RenderedDiff::Error(error),
            };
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

    /// Runs Git as somebody, and returns what it printed.
    fn run_git(directory: &Path, arguments: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(arguments)
            .current_dir(directory)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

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
        let git = |arguments: &[&str]| run_git(root.path(), arguments);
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

    /// What a page shows is read again when these move, and only then.
    #[test]
    fn tips_move_with_the_branch_and_not_with_a_base_that_took_nothing_of_it() {
        let root = tempfile::tempdir().unwrap();
        let git = |arguments: &[&str]| run_git(root.path(), arguments);
        let commit = |subject: &str| {
            git(&["commit", "--quiet", "--allow-empty", "-m", subject]);
            git(&["rev-parse", "HEAD"])
        };
        git(&["init", "--quiet", "--initial-branch=main"]);
        let root_commit = commit("Root");
        git(&["checkout", "--quiet", "-b", "topic-1"]);
        let first = commit("First");
        let second = commit("Second");
        let mut candidate = crate::candidates_ui::tests::candidate(1, "Fix", 100);
        candidate.project = root.path().join(".git");
        candidate.worktree = root.path().to_owned();

        let forward = tips(&candidate).unwrap();
        assert_eq!(forward.head, second);
        assert_eq!(forward.merge_base.as_ref(), Some(&root_commit));
        let log = commits(&candidate).unwrap();
        assert_eq!(log.tips, forward);
        assert_eq!(log.commits.len(), 2);
        assert!(compare(&candidate).unwrap().is_at(&forward));

        git(&["reset", "--quiet", "--hard", &first]);
        let back = tips(&candidate).unwrap();
        assert_eq!(back.head, first);
        assert_ne!(back, forward);

        git(&["checkout", "--quiet", "main"]);
        commit("Elsewhere");
        assert_eq!(tips(&candidate).unwrap(), back);

        git(&["merge", "--quiet", "--no-edit", "topic-1"]);
        assert_eq!(tips(&candidate).unwrap().merge_base, Some(first));
        assert!(commits(&candidate).unwrap().commits.is_empty());

        git(&["checkout", "--quiet", "--orphan", "unrelated"]);
        commit("Alone");
        candidate.branch = "unrelated".into();
        assert_eq!(tips(&candidate).unwrap().merge_base, None);
        assert!(compare(&candidate).is_err());
        // Nothing was filed from this one, which has a file of its own.
        std::fs::write(root.path().join("new.txt"), "one\n").unwrap();
        let alone = compare_branch(&candidate).unwrap();
        assert_eq!(alone.gaps, [Gap::NoSharedHistory]);
        assert_eq!((alone.files.len(), alone.uncommitted.len()), (1, 1));
        let rendered = render(&alone, &[0], SyntaxTheme::default());
        assert!(
            matches!(rendered[0].1.as_ref(), RenderedDiff::Text { .. }),
            "{rendered:?}"
        );
    }

    /// A branch nothing was filed from has what its worktree holds after what
    /// it committed, each file told apart and compared with what it changes.
    #[test]
    fn a_branch_changes_what_it_committed_and_then_what_it_has_not() {
        let root = tempfile::tempdir().unwrap();
        let git = |arguments: &[&str]| run_git(root.path(), arguments);
        let write = |file: &str, text: &str| std::fs::write(root.path().join(file), text).unwrap();
        // As the Work board names the base, which is not in full.
        let mut candidate = crate::candidates_ui::tests::candidate(1, "Fix", 100);
        candidate.base_branch = "main".into();
        candidate.project = root.path().join(".git");
        candidate.worktree = root.path().to_owned();
        let changes = |comparison: &Comparison| {
            let mut changes: Vec<_> = (comparison.files.iter().enumerate())
                .map(|(place, file)| {
                    let uncommitted = comparison.uncommitted(place);
                    let path = file.path.as_path().to_str().unwrap().to_owned();
                    (path, uncommitted.map(|uncommitted| uncommitted.area))
                })
                .collect();
            changes.sort_by(|(one, _), (other, _)| one.cmp(other));
            changes
        };

        git(&["init", "--quiet", "--initial-branch=main"]);
        write("a.txt", "one\n");
        write("b.txt", "one\n");
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", "Root"]);
        git(&["checkout", "--quiet", "-b", "topic-1"]);
        let nothing = compare_branch(&candidate).unwrap();
        assert!(nothing.files.is_empty());
        assert_eq!(nothing.base_ref, "refs/heads/main");

        write("a.txt", "one\ntwo\n");
        write("c.txt", "new\n");
        let only = compare_branch(&candidate).unwrap();
        assert_eq!(
            changes(&only),
            [
                ("a.txt".to_owned(), Some(ChangeArea::Unstaged)),
                ("c.txt".to_owned(), Some(ChangeArea::Untracked)),
            ]
        );

        git(&["commit", "--quiet", "-m", "Two", "a.txt"]);
        write("b.txt", "one\ntwo\n");
        git(&["add", "b.txt"]);
        let all = compare_branch(&candidate).unwrap();
        assert_eq!(
            changes(&all),
            [
                ("a.txt".to_owned(), None),
                ("b.txt".to_owned(), Some(ChangeArea::Staged)),
                ("c.txt".to_owned(), Some(ChangeArea::Untracked)),
            ]
        );
        let rendered = render(&all, &[0, 1, 2], SyntaxTheme::default());
        assert_eq!(rendered.len(), 3);
        for (_, diff) in &rendered {
            let RenderedDiff::Text { model, .. } = diff.as_ref() else {
                panic!("{diff:?}");
            };
            assert_eq!((model.additions, model.deletions), (1, 0));
        }

        // Read again, only the file written since is another change.
        assert!(all.is_same(&compare_branch(&candidate).unwrap()));
        write("c.txt", "newer\n");
        let later = compare_branch(&candidate).unwrap();
        assert!(!all.is_same(&later));
        let carried = all.carried(&later);
        let same = |path: &str| {
            let place = (all.files.iter())
                .position(|file| file.path.as_path() == Path::new(path))
                .unwrap();
            carried[&place].1
        };
        assert_eq!(["a.txt", "b.txt", "c.txt"].map(same), [true, true, false]);

        // What isn't committed in a checkout that went on to another branch
        // is not this one's, nor is there any without a checkout.
        git(&["checkout", "--quiet", "-b", "elsewhere"]);
        let committed = [("a.txt".to_owned(), None)];
        assert_eq!(changes(&compare_branch(&candidate).unwrap()), committed);
        candidate.worktree_gone = true;
        assert_eq!(changes(&compare_branch(&candidate).unwrap()), committed);
    }

    /// Its folder deleted, a branch still has its commits.
    #[test]
    fn a_branch_whose_folder_is_gone_is_read_from_its_project() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let worktree = root.path().join("topic");
        std::fs::create_dir(&project).unwrap();
        let git = |arguments: &[&str]| run_git(&project, arguments);
        git(&["init", "--quiet", "--initial-branch=main"]);
        git(&["commit", "--quiet", "--allow-empty", "-m", "Root"]);
        let folder = worktree.to_str().unwrap();
        git(&["worktree", "add", "--quiet", "-b", "topic-1", folder]);
        std::fs::write(worktree.join("a.txt"), "one\n").unwrap();
        run_git(&worktree, &["add", "a.txt"]);
        run_git(&worktree, &["commit", "--quiet", "-m", "One"]);
        std::fs::remove_dir_all(&worktree).unwrap();

        let mut candidate = crate::candidates_ui::tests::candidate(1, "Fix", 100);
        candidate.project = project.join(".git");
        candidate.worktree = worktree;
        let comparison = compare(&candidate).unwrap();
        assert_eq!(comparison.files.len(), 1);
        let rendered = render(&comparison, &[0], SyntaxTheme::default());
        assert!(
            matches!(rendered[0].1.as_ref(), RenderedDiff::Text { .. }),
            "{rendered:?}"
        );

        // What isn't committed can't be told, which is said beside them.
        let branch = compare_branch(&candidate).unwrap();
        assert_eq!(branch.files, comparison.files);
        assert_eq!(branch.gaps, [Gap::Uncommitted]);
    }

    #[test]
    fn refs_read_as_people_name_them() {
        assert_eq!(short_ref("refs/heads/main"), "main");
        assert_eq!(short_ref("refs/remotes/origin/main"), "origin/main");
        assert_eq!(short_ref("main"), "main");
    }
}

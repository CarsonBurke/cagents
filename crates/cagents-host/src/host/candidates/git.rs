//! Local Git facts for a candidate. A worktree can disappear while its
//! branch remains observable through the project's common Git directory.
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use crate::{
    candidates::DiffStat,
    project_location::{GitDirectories, git_directories},
    repository::{
        CancellationToken, Oid, ProcessExecutor, ProcessOutput, RepositoryService,
        ValidatedBranchName, nul_terminated_lines,
    },
    work::{branch_identity, branch_name},
};

const HEADS: &str = "refs/heads/";
const REMOTES: &str = "refs/remotes/";
const MAX_OBSERVED_COMMITS: usize = 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_READ_BYTES: usize = 128 * 1024;

pub(super) struct Checkout {
    pub(super) project: PathBuf,
    pub(super) worktree: PathBuf,
    pub(super) branch: String,
    /// The exact local or remote-tracking ref whose tip we compare.
    pub(super) base_branch: String,
}

pub(super) fn checkout(directory: &Path, base_branch: Option<&str>) -> Result<Checkout, String> {
    checkout_with(&RepositoryService::system("git"), directory, base_branch)
}

fn checkout_with<E: ProcessExecutor>(
    git: &RepositoryService<E>,
    directory: &Path,
    base_branch: Option<&str>,
) -> Result<Checkout, String> {
    if !directory.is_absolute() {
        return Err("Candidate working directory must be absolute".into());
    }
    let output = read(
        git,
        directory,
        None,
        ["rev-parse", "--path-format=absolute", "--show-toplevel"],
    )?;
    let worktree = Path::new(OsStr::from_bytes(line(&output.stdout)))
        .canonicalize()
        .map_err(|error| format!("Could not resolve the candidate worktree: {error}"))?;
    let project = git_directories(&worktree)
        .ok_or("Candidate directory must be in a Git worktree")?
        .common;
    crate::workspace_model::canonical_checkout(&project, &worktree)?;
    let head = read(
        git,
        &worktree,
        None,
        ["symbolic-ref", "--quiet", "--no-recurse", "HEAD"],
    )
    .map_err(|error| format!("Candidate worktree must be on a branch: {error}"))?;
    let branch = line(&head.stdout)
        .strip_prefix(HEADS.as_bytes())
        .filter(|name| !name.is_empty())
        .ok_or("Candidate worktree must be on a local branch")?;

    let bases = match base_branch {
        Some(branch) => base_refs(branch)?,
        None => {
            let reference = git
                .default_branch_ref(&project, &CancellationToken::new())
                .map_err(|error| error.to_string())?
                .ok_or("No default base branch found. Specify a base branch.")?;
            base_refs(&reference)?
        }
    };
    let branch_ref = OsStr::from_bytes(line(&head.stdout));
    let tips = ref_tips(
        git,
        &project,
        bases.iter().map(OsStr::new).chain([branch_ref]),
    )?;
    if !tips.contains_key(branch_ref) {
        return Err("Candidate branch must have a commit".into());
    }
    let base_branch = bases
        .into_iter()
        .find(|reference| tips.contains_key(OsStr::new(reference)))
        .ok_or("Candidate base branch does not exist locally")?;
    Ok(Checkout {
        project,
        worktree,
        branch: branch_identity(OsStr::from_bytes(branch)),
        base_branch,
    })
}

fn base_refs(branch: &str) -> Result<Vec<String>, String> {
    match branch
        .strip_prefix(HEADS)
        .or_else(|| branch.strip_prefix(REMOTES))
    {
        Some(short) => {
            ValidatedBranchName::parse(short).map_err(|error| error.to_string())?;
            Ok(vec![branch.to_owned()])
        }
        None if branch.starts_with("refs/") => {
            Err("Candidate base must be a local or remote-tracking branch".into())
        }
        None => {
            let branch = ValidatedBranchName::parse(branch).map_err(|error| error.to_string())?;
            Ok(vec![
                branch.full_ref(),
                format!("{REMOTES}{}", branch.as_str()),
            ])
        }
    }
}

pub(super) fn worktree_exists(project: &Path, worktree: &Path) -> bool {
    candidate_directories(project, worktree).is_some()
}

fn candidate_directories(project: &Path, worktree: &Path) -> Option<GitDirectories> {
    // The recorded path was canonical. A later symlink can otherwise land
    // on another checkout of the very same project.
    if worktree.canonicalize().ok()? != worktree {
        return None;
    }
    let directories = git_directories(worktree)?;
    if directories.private != directories.common {
        // A copied linked-worktree marker can still name the right project
        // but Git's backlink names the original checkout.
        crate::workspace_model::canonical_checkout(project, worktree).ok()?;
    }
    (directories.common == project && crate::git_marker::present(&directories.private).ok()?)
        .then_some(directories)
}

/// Recheck the branch before starting an agent in an existing checkout.
/// Reading loose HEAD lets an ordinary worktree pass without starting Git.
pub(super) fn check_worktree_branch(
    project: &Path,
    worktree: &Path,
    branch: &str,
) -> Result<(), String> {
    let directories =
        candidate_directories(project, worktree).ok_or("The candidate worktree is gone")?;
    let path = directories.private.join("HEAD");
    let metadata = path
        .symlink_metadata()
        .map_err(|error| format!("Could not read the candidate worktree HEAD: {error}"))?;
    let head = (!metadata.is_symlink())
        .then(|| loose_head(&path))
        .transpose()
        .map_err(|error| format!("Could not read the candidate worktree HEAD: {error}"))?;
    // Reftable's compatibility marker and legacy symbolic-link HEAD do not
    // carry a loose symbolic ref. Ask Git for its actual worktree HEAD.
    let reference = head
        .as_deref()
        .and_then(|bytes| bytes.strip_prefix(b"ref:"))
        .map(<[u8]>::trim_ascii);
    let mut expected = OsString::from(HEADS);
    expected.push(branch_name(branch));
    let matches = match (metadata.is_symlink(), reference) {
        (true, _) | (_, Some(b"refs/heads/.invalid")) => {
            let git_head = read(
                &RepositoryService::system("git"),
                worktree,
                None,
                ["symbolic-ref", "--quiet", "--no-recurse", "HEAD"],
            )?;
            line(&git_head.stdout) == expected.as_bytes()
        }
        (false, reference) => reference == Some(expected.as_bytes()),
    };
    if matches {
        Ok(())
    } else {
        Err(format!("The candidate worktree must be on branch {branch}"))
    }
}

fn loose_head(path: &Path) -> std::io::Result<Vec<u8>> {
    const LIMIT: u64 = 64 * 1024;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("HEAD is not a regular file"));
    }
    let bytes = crate::fs_safety::read_bounded(&mut file, LIMIT)?;
    if bytes.len() as u64 > LIMIT {
        return Err(std::io::Error::other("HEAD exceeds 64 KiB"));
    }
    Ok(bytes)
}

pub(super) struct Observation {
    pub(super) head: String,
    pub(super) base: String,
    /// The newest 1024 commits reachable from head but outside base, returned
    /// oldest first. Only object identities are stored in candidate history.
    pub(super) commits: Vec<String>,
    pub(super) diff_stat: Option<DiffStat>,
}

pub(super) fn observe_tips(
    project: &Path,
    tips: (String, String),
    previous: Option<&(String, String)>,
) -> Result<Observation, String> {
    observe_tips_with(&RepositoryService::system("git"), project, tips, previous)
}

pub(super) fn diff_stat(project: &Path, tips: &(String, String)) -> Option<DiffStat> {
    diff_stat_with(&RepositoryService::system("git"), project, tips).ok()
}

/// The branch and base tips of each `(branch, base_branch)` in `project`,
/// read in one Git call, so a list of candidates can tell which moved
/// without a call per candidate. A pair whose branch or base no longer
/// resolves has none.
pub(super) fn tips(
    project: &Path,
    branches: &[(&str, &str)],
) -> Result<Vec<Option<(String, String)>>, String> {
    tips_with(&RepositoryService::system("git"), project, branches)
}

fn tips_with<E: ProcessExecutor>(
    git: &RepositoryService<E>,
    project: &Path,
    branches: &[(&str, &str)],
) -> Result<Vec<Option<(String, String)>>, String> {
    let heads: Vec<OsString> = branches
        .iter()
        .map(|(branch, _)| {
            let mut head = OsString::from(HEADS);
            head.push(branch_name(branch));
            head
        })
        .collect();
    let references = heads
        .iter()
        .map(OsString::as_os_str)
        .chain(branches.iter().map(|(_, base)| OsStr::new(*base)));
    let tips = ref_tips(git, project, references)?;
    Ok(heads
        .iter()
        .zip(branches)
        .map(|(head, (_, base))| {
            let head = tips.get(head.as_os_str())?;
            let base = tips.get(OsStr::new(*base))?;
            Some((head.as_str().to_owned(), base.as_str().to_owned()))
        })
        .collect())
}

fn observe_tips_with<E: ProcessExecutor>(
    git: &RepositoryService<E>,
    project: &Path,
    tips: (String, String),
    previous: Option<&(String, String)>,
) -> Result<Observation, String> {
    let commits = if previous == Some(&tips) {
        Vec::new()
    } else {
        let (head, base) = &tips;
        let output = read(
            git,
            project,
            Some(project),
            [
                "rev-list",
                &format!("--max-count={MAX_OBSERVED_COMMITS}"),
                "--reverse",
                &format!("{base}..{head}"),
                "--",
            ],
        )?;
        line(&output.stdout)
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| object_id(line).map(String::from))
            .collect::<Result<_, _>>()?
    };
    let diff_stat = diff_stat_with(git, project, &tips).ok();
    let (head, base) = tips;
    Ok(Observation {
        head,
        base,
        commits,
        diff_stat,
    })
}

fn diff_stat_with<E: ProcessExecutor>(
    git: &RepositoryService<E>,
    project: &Path,
    tips: &(String, String),
) -> Result<DiffStat, String> {
    let head = object_id(tips.0.as_bytes())?;
    let base = object_id(tips.1.as_bytes())?;
    if head == base {
        return Ok(DiffStat::default());
    }
    let output = read(
        git,
        project,
        Some(project),
        [
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--shortstat",
            &format!("{}...{}", base.as_str(), head.as_str()),
            "--",
        ],
    )?;
    let mut stat = DiffStat::default();
    // LC_ALL=C fixes the shortstat field labels. Git omits zero counts.
    for part in String::from_utf8_lossy(&output.stdout).split(',') {
        let mut words = part.split_whitespace();
        let (Some(count), Some(kind)) = (words.next(), words.next()) else {
            continue;
        };
        let Ok(count) = count.parse() else {
            continue;
        };
        if kind.starts_with("file") {
            stat.files = count;
        } else if kind.starts_with("insertion") {
            stat.additions = count;
        } else if kind.starts_with("deletion") {
            stat.deletions = count;
        }
    }
    Ok(stat)
}

fn ref_tips<'a, E: ProcessExecutor>(
    git: &RepositoryService<E>,
    project: &Path,
    references: impl IntoIterator<Item = &'a OsStr>,
) -> Result<BTreeMap<OsString, Oid>, String> {
    let references: BTreeSet<_> = references.into_iter().collect();
    let mut remaining = references.iter().copied().peekable();
    let mut tips = BTreeMap::new();
    while let Some(first) = remaining.next() {
        // Budget the ref name, up to a SHA-256 object ID, and delimiters.
        let cost = |name: &OsStr| name.as_bytes().len() + 67;
        let mut bytes = cost(first);
        let mut batch = vec![first];
        while let Some(&name) = remaining.peek() {
            let next_bytes = bytes + cost(name);
            if next_bytes > MAX_READ_BYTES / 2 {
                break;
            }
            bytes = next_bytes;
            batch.extend(remaining.next());
        }
        let output = read(
            git,
            project,
            Some(project),
            [
                "for-each-ref",
                "--format=%(refname)%00%(objectname)%00",
                "--",
            ]
            .map(OsStr::new)
            .into_iter()
            .chain(batch),
        )?;
        for record in nul_terminated_lines(&output.stdout) {
            let mut fields = record.split(|byte| *byte == 0);
            let (Some(name), Some(oid), None) = (fields.next(), fields.next(), fields.next())
            else {
                return Err("Git reported an invalid branch reference".into());
            };
            let name = OsStr::from_bytes(name);
            // Git's patterns can include descendants of an absent ref.
            if references.contains(name) {
                tips.insert(name.to_owned(), object_id(oid)?);
            }
        }
    }
    Ok(tips)
}

fn object_id(bytes: &[u8]) -> Result<Oid, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "Git reported an invalid object ID")?;
    Oid::parse_object(text).map_err(|error| error.to_string())
}

fn line(bytes: &[u8]) -> &[u8] {
    bytes.strip_suffix(b"\n").unwrap_or(bytes)
}

fn read<E: ProcessExecutor>(
    git: &RepositoryService<E>,
    directory: &Path,
    common_dir: Option<&Path>,
    args: impl IntoIterator<Item = impl Into<OsString>>,
) -> Result<ProcessOutput, String> {
    let mut command = git.git_read(directory, std::iter::empty::<OsString>());
    if let Some(common_dir) = common_dir {
        // Do not let Git rediscover an enclosing repository if this one moved.
        command = command.args([OsStr::new("--git-dir"), common_dir.as_os_str()]);
    }
    let command = command
        .args(args)
        .env("LC_ALL", "C")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .timeout(READ_TIMEOUT)
        .output_limits(MAX_READ_BYTES, 4096);
    git.run_checked(&command, &CancellationToken::new())
        .map_err(|error| error.reported_detail())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::test_fixture::git::{git, git_output, service};

    fn init(root: &Path) {
        git(root, &["init", "--initial-branch=main"]);
        git(root, &["commit", "--allow-empty", "--message=base"]);
    }

    fn commit(root: &Path, title: &str) -> String {
        git(root, &["commit", "--allow-empty", "--message", title]);
        String::from_utf8(git_output(root, &["rev-parse", "HEAD"]))
            .unwrap()
            .trim_end()
            .to_owned()
    }

    #[test]
    fn observes_branch_after_worktree_removal_and_skips_known_commits() {
        let directory = crate::fixture_tempdir().unwrap();
        let root = directory.path();
        init(root);
        let worktree = root.join("topic-worktree");
        git(
            root,
            &["worktree", "add", "-b", "topic", worktree.to_str().unwrap()],
        );
        let subdir = worktree.join("nested");
        std::fs::create_dir(&subdir).unwrap();
        let first = commit(&worktree, "first");
        let second = commit(&worktree, "second");
        let service = service();
        let checkout = checkout_with(&service, &subdir, None).unwrap();
        assert_eq!(checkout.worktree, worktree);
        assert_eq!(checkout.project, root.join(".git"));
        assert_eq!(checkout.branch, "topic");
        assert_eq!(checkout.base_branch, "refs/heads/main");
        assert!(worktree_exists(&checkout.project, &worktree));

        let copy = root.join("copy");
        std::fs::create_dir(&copy).unwrap();
        std::fs::copy(worktree.join(".git"), copy.join(".git")).unwrap();
        assert!(!worktree_exists(&checkout.project, &copy));
        assert!(checkout_with(&service, &copy, None).is_err());

        git(root, &["worktree", "remove", worktree.to_str().unwrap()]);
        std::os::unix::fs::symlink(root, &worktree).unwrap();
        assert!(!worktree_exists(&checkout.project, &worktree));
        let observe = |previous| {
            let tips = tips_with(
                &service,
                &checkout.project,
                &[(&checkout.branch, &checkout.base_branch)],
            )
            .unwrap()
            .pop()
            .flatten()
            .unwrap();
            observe_tips_with(&service, &checkout.project, tips, previous).unwrap()
        };
        let observation = observe(None);
        assert_eq!(observation.head, second);
        assert_eq!(observation.commits, [first, second]);
        let known = (observation.head, observation.base);
        assert!(observe(Some(&known)).commits.is_empty());
        git(root, &["merge", "--ff-only", "topic"]);
        let observation = observe(Some(&known));
        assert!(observation.commits.is_empty());
        assert_eq!(observation.head, observation.base);
    }

    #[test]
    fn reads_many_branches_tips_at_once_and_none_for_a_missing_one() {
        let directory = crate::fixture_tempdir().unwrap();
        let root = directory.path();
        init(root);
        let base = String::from_utf8(git_output(root, &["rev-parse", "HEAD"]))
            .unwrap()
            .trim_end()
            .to_owned();
        git(root, &["switch", "-c", "topic"]);
        let topic = commit(root, "topic");
        git(root, &["switch", "-c", "other", "main"]);
        let other = commit(root, "other");
        // Candidates name the project by its common Git directory.
        let read = tips_with(
            &service(),
            &root.join(".git"),
            &[
                ("topic", "refs/heads/main"),
                ("gone", "refs/heads/main"),
                ("other", "refs/heads/main"),
                ("topic", "refs/heads/gone"),
            ],
        )
        .unwrap();
        assert_eq!(
            read,
            [Some((topic, base.clone())), None, Some((other, base)), None]
        );
    }

    #[test]
    fn base_is_an_exact_branch_and_defaults_to_the_upstream_tracking_ref() {
        let directory = crate::fixture_tempdir().unwrap();
        let root = directory.path();
        init(root);
        git(root, &["update-ref", "refs/remotes/upstream/main", "HEAD"]);
        git(
            root,
            &[
                "symbolic-ref",
                "refs/remotes/upstream/HEAD",
                "refs/remotes/upstream/main",
            ],
        );
        git(root, &["branch", "missing/subbranch"]);
        git(root, &["tag", "missing"]);
        let service = service();
        let checkout = |base| checkout_with(&service, root, base);
        assert_eq!(
            checkout(None).unwrap().base_branch,
            "refs/remotes/upstream/main"
        );
        assert_eq!(
            checkout(Some("main")).unwrap().base_branch,
            "refs/heads/main"
        );
        assert_eq!(
            checkout(Some("upstream/main")).unwrap().base_branch,
            "refs/remotes/upstream/main"
        );
        for invalid in ["refs/tags/missing", "missing", "HEAD~1", "--all"] {
            assert!(checkout(Some(invalid)).is_err());
        }

        git(root, &["switch", "--detach"]);
        assert!(checkout(Some("main")).is_err());
    }

    #[test]
    fn dispatch_refuses_a_checkout_on_another_branch() {
        let directory = crate::fixture_tempdir().unwrap();
        let root = directory.path();
        init(root);
        git(root, &["switch", "-c", "topic"]);
        let checkout = checkout_with(&service(), root, None).unwrap();
        let check =
            || check_worktree_branch(&checkout.project, &checkout.worktree, &checkout.branch);
        assert!(check().is_ok());
        git(root, &["switch", "main"]);
        assert!(worktree_exists(&checkout.project, &checkout.worktree));
        assert!(check().unwrap_err().contains("on branch topic"));
        git(root, &["switch", "--detach"]);
        assert!(check().is_err());
    }
}

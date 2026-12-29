//! What a transcript's signals say was worked on, under the names a card can
//! be looked up by.
//!
//! A pull request is worked on by its number or by its head branch. Either is
//! named on GitHub, by an address or by what a push printed, or in the
//! project the work was done in, which [`super::super`] keys by its common
//! Git directory.
//!
//! Editing a file that Git ignores, such as a reviewer's notes, works on
//! neither: nobody would commit it.

use super::super::{
    store::Touch,
    transcript::{Found, Origin},
};
use crate::{
    github_identity::{GitHubRepoKey, repository_selector},
    host::file_revision::modified_unix_ms,
    project_location::git_directories,
    pull_request_signals::{PullRequestKeyOrd, Reference, Relation, RepoKeyOrd, Signal},
    repository::{CancellationToken, RepositoryService},
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ffi::OsStr,
    os::unix::ffi::OsStrExt as _,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// How long Git may take in all to say which of the files edited it ignores.
const IGNORED_TIMEOUT: Duration = Duration::from_secs(5);

/// Pull request `number` of `repository`.
pub(super) fn pull_request(repository: &RepoKeyOrd, number: u64) -> String {
    format!("{}#{number}", address(repository))
}

/// `branch` as pushed to `repository`.
pub(super) fn pushed(repository: &RepoKeyOrd, branch: &str) -> String {
    format!("{}:{branch}", address(repository))
}

/// Pull request `number` of whatever repository `project` is of.
pub(super) fn numbered(project: &str, number: u64) -> String {
    format!("{project}#{number}")
}

/// `branch` of `project`.
pub(in super::super) fn branch(project: &str, branch: &str) -> String {
    format!("{project}:{branch}")
}

fn address(repository: &RepoKeyOrd) -> String {
    GitHubRepoKey::from(repository).gh_selector()
}

/// What `target` names, as a conversation in `project` would name it. `None`
/// for a number or branch of another project here: only that one's
/// repository says which it is.
pub(in super::super) fn reference(target: &str, project: Option<&str>) -> Option<Reference> {
    if let Some(named) = project.and_then(|project| target.strip_prefix(project)) {
        if let Some(number) = named.strip_prefix('#') {
            return Some(Reference::Number(number.parse().ok()?));
        }
        if let Some(name) = named.strip_prefix(':') {
            return Some(Reference::Branch {
                repository: None,
                name: name.to_owned(),
            });
        }
    }
    // The host may have a port and a branch's name either mark, so the
    // repository's address ends at the first one past its owner.
    let (owner_ends, _) = target.match_indices('/').nth(1)?;
    let ends = owner_ends + target[owner_ends..].find(['#', ':'])?;
    let (address, named) = target.split_at(ends);
    let repository = RepoKeyOrd::from(&repository_selector(address)?);
    Some(match named.strip_prefix('#') {
        Some(number) => Reference::PullRequest(PullRequestKeyOrd {
            repository,
            number: number.parse().ok()?,
        }),
        None => Reference::Branch {
            repository: Some(repository),
            name: named.strip_prefix(':')?.to_owned(),
        },
    })
}

/// What `found` says a conversation started in `directory` worked on, once
/// for each thing, way of working on it and time. Being named is not work.
///
/// Git is run once for each checkout that files were edited in. `None` once
/// cancelled: Git may not have said what it ignores, so what this found is
/// not to be saved.
pub(super) fn of(
    found: &[Found],
    directory: &Path,
    cancellation: &CancellationToken,
) -> Option<Vec<Touch>> {
    let mut places = Places {
        directory,
        checkouts: HashMap::new(),
    };
    let mut touches = Vec::new();
    // By the checkout they were made in, each with the files it changed.
    let mut edits = BTreeMap::<PathBuf, Vec<(Touch, Vec<PathBuf>)>>::new();
    for Found {
        signal,
        by_subagent,
        origin,
    } in found
    {
        let Some(at_unix_ms) = origin.at_unix_ms.filter(|_| signal.relation.worked_on()) else {
            continue;
        };
        let Some(target) = places.target(signal, origin, at_unix_ms) else {
            continue;
        };
        let touch = Touch {
            target,
            relation: signal.relation,
            at_unix_ms,
            by_subagent: *by_subagent,
        };
        match places.edited(signal, origin) {
            Some((root, files)) => edits.entry(root).or_default().push((touch, files)),
            None => touches.push(touch),
        }
    }
    let deadline = Instant::now() + IGNORED_TIMEOUT;
    for (root, edits) in edits {
        let files = edits.iter().flat_map(|(_, files)| files).collect();
        let ignored = ignored(&root, &files, deadline, cancellation);
        touches.extend(
            edits
                .into_iter()
                .filter(|(_, files)| !files.iter().all(|file| ignored.contains(file)))
                .map(|(touch, _)| touch),
        );
    }
    if cancellation.is_cancelled() {
        return None;
    }
    let mut merged = BTreeMap::<(String, Relation, u64), Touch>::new();
    for touch in touches {
        let by_subagent = touch.by_subagent;
        merged
            .entry((touch.target.clone(), touch.relation, touch.at_unix_ms))
            .and_modify(|touch| touch.by_subagent &= by_subagent)
            .or_insert(touch);
    }
    Some(merged.into_values().collect())
}

/// Which of `files`, named from the checkout at `root`, Git would leave out
/// of a commit. One it tracks isn't, whatever the ignore rules say of it, and
/// where Git can't tell by `deadline` none is.
fn ignored(
    root: &Path,
    files: &BTreeSet<&PathBuf>,
    deadline: Instant,
    cancellation: &CancellationToken,
) -> HashSet<PathBuf> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return HashSet::new();
    }
    // `./` keeps a leading `:` from reading as pathspec magic.
    const HERE: &[u8] = b"./";
    let mut input = Vec::new();
    for file in files {
        input.extend_from_slice(HERE);
        input.extend_from_slice(file.as_os_str().as_bytes());
        input.push(0);
    }
    let git = RepositoryService::system("git");
    let command = git
        .git_read(root, ["check-ignore", "-z", "--stdin"])
        .stdin(input)
        .timeout(left);
    // It exits with status 1 when it ignores none of them.
    match git.run(&command, cancellation) {
        Ok(output) if output.success => output
            .stdout
            .split(|byte| *byte == 0)
            .filter_map(|file| file.strip_prefix(HERE))
            .map(|file| PathBuf::from(OsStr::from_bytes(file)))
            .collect(),
        _ => HashSet::new(),
    }
}

/// The checkouts work was done in, each read once.
struct Places<'a> {
    /// Where the conversation was started.
    directory: &'a Path,
    checkouts: HashMap<PathBuf, Option<Checkout>>,
}

#[derive(Clone)]
struct Checkout {
    root: PathBuf,
    /// Whether the way from there to the directory asked about goes through a
    /// symlink.
    linked: bool,
    project: String,
    /// The branch checked out, and since when.
    branch: Option<(String, u64)>,
}

impl Places<'_> {
    fn target(&mut self, signal: &Signal, origin: &Origin, at_unix_ms: u64) -> Option<String> {
        let went = signal.directory.as_deref();
        match &signal.reference {
            Reference::PullRequest(key) => Some(pull_request(&key.repository, key.number)),
            Reference::Number(number) => Some(numbered(&self.project(origin, went)?, *number)),
            Reference::Branch {
                repository: Some(repository),
                name,
            } => Some(pushed(repository, name)),
            Reference::Branch {
                repository: None,
                name,
            } => Some(branch(&self.project(origin, went)?, name)),
            Reference::CurrentBranch { directory } => {
                let checkout =
                    self.checkout(&origin.place(self.directory, directory.as_deref()))?;
                // A branch switched to since says nothing about what was
                // checked out then.
                let (name, _) = checkout
                    .branch
                    .filter(|(_, since_unix_ms)| *since_unix_ms <= at_unix_ms)?;
                Some(branch(&checkout.project, &name))
            }
            // Only the forge can say whether these are pull requests.
            Reference::Issue(_) | Reference::Bare { .. } => None,
        }
    }

    /// The checkout that an edit changed files in, and those files, named
    /// from there. `None` for any other work, and for files beyond a symlink:
    /// Git can't say whether it ignores those, and asked, says no more of any.
    fn edited(&mut self, signal: &Signal, origin: &Origin) -> Option<(PathBuf, Vec<PathBuf>)> {
        let Reference::CurrentBranch { directory } = &signal.reference else {
            return None;
        };
        if origin.files.is_empty() {
            return None;
        }
        let directory = origin.place(self.directory, directory.as_deref());
        let Checkout {
            root,
            linked: false,
            ..
        } = self.checkout(&directory)?
        else {
            return None;
        };
        let within = directory.strip_prefix(&root).ok()?;
        let files = origin.files.iter().map(|name| within.join(name)).collect();
        Some((root, files))
    }

    /// The project a command ran in: that of its directory, or, once that is
    /// gone, of what held it, else the conversation's own.
    fn project(&mut self, origin: &Origin, went: Option<&str>) -> Option<String> {
        let directory = origin.place(self.directory, went);
        let own = self.directory.to_owned();
        [directory, own].iter().find_map(|directory| {
            let existing = directory.ancestors().find(|directory| directory.is_dir())?;
            Some(self.checkout(existing)?.project)
        })
    }

    /// The checkout `directory` is in, while it exists.
    fn checkout(&mut self, directory: &Path) -> Option<Checkout> {
        let directory = super::super::conversations::normalize(directory);
        if let Some(known) = self.checkouts.get(&directory) {
            return known.clone();
        }
        let checkout = directory
            .is_dir()
            .then(|| {
                directory
                    .ancestors()
                    .find_map(|root| Some((root, git_directories(root)?)))
            })
            .flatten()
            .and_then(|(root, git)| {
                let head = git.private.join("HEAD");
                Some(Checkout {
                    root: root.to_owned(),
                    linked: directory
                        .ancestors()
                        .take_while(|within| *within != root)
                        .any(Path::is_symlink),
                    project: git.common.to_str()?.to_owned(),
                    branch: std::fs::metadata(&head)
                        .ok()
                        .as_ref()
                        .and_then(modified_unix_ms)
                        .zip(std::fs::read_to_string(&head).ok())
                        .and_then(|(since, head)| {
                            let name = head.trim_end().strip_prefix("ref: refs/heads/")?;
                            Some((name.to_owned(), since))
                        }),
                })
            });
        self.checkouts.insert(directory, checkout.clone());
        checkout
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_target_is_named_again_as_it_was_or_not_at_all() {
        let project = "/home/me/repo/.git";
        let repository = |host: &str, port| RepoKeyOrd {
            host: host.to_owned(),
            port,
            owner: "me".to_owned(),
            name: "repo.rs".to_owned(),
        };
        for repository in [
            repository("github.com", None),
            repository("github.example.com", Some(8443)),
        ] {
            assert_eq!(
                reference(&pull_request(&repository, 7), Some(project)),
                Some(Reference::PullRequest(PullRequestKeyOrd {
                    repository: repository.clone(),
                    number: 7,
                }))
            );
            for name in ["fix/login", "fix#7", "a:b"] {
                assert_eq!(
                    reference(&pushed(&repository, name), None),
                    Some(Reference::Branch {
                        repository: Some(repository.clone()),
                        name: name.to_owned(),
                    })
                );
            }
        }
        assert_eq!(
            reference(&numbered(project, 7), Some(project)),
            Some(Reference::Number(7))
        );
        assert_eq!(
            reference(&branch(project, "fix/login:#7"), Some(project)),
            Some(Reference::Branch {
                repository: None,
                name: "fix/login:#7".to_owned(),
            })
        );
        assert_eq!(reference(&numbered(project, 7), None), None);
        for elsewhere in [
            numbered("/home/me/repo/.git-old", 7),
            branch("/home/me/other/.git", "fix/login"),
            branch("/a:b/.git", "fix/login"),
        ] {
            assert_eq!(reference(&elsewhere, Some(project)), None, "{elsewhere}");
        }
        for damaged in [
            "",
            "github.com/me",
            "github.com/me/repo",
            "github.com/me/repo#x",
        ] {
            assert_eq!(reference(damaged, Some(project)), None, "{damaged}");
        }
    }
}

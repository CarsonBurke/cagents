//! What a transcript's signals say was worked on, under the names a card can
//! be looked up by.
//!
//! A pull request is worked on by its number or by its head branch. Either is
//! named on GitHub, by an address or by what a push printed, or in the
//! project the work was done in, which [`super::super`] keys by its common
//! Git directory.

use super::super::{
    store::Touch,
    transcript::{Found, Origin},
};
use crate::{
    host::file_revision::modified_unix_ms,
    project_location::git_directories,
    pull_request_signals::{Reference, Relation, RepoKeyOrd, Signal},
};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
};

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
pub(super) fn branch(project: &str, branch: &str) -> String {
    format!("{project}:{branch}")
}

fn address(repository: &RepoKeyOrd) -> String {
    crate::github_identity::GitHubRepoKey::from(repository).gh_selector()
}

/// What `found` says a conversation started in `directory` worked on, once
/// for each thing and way of working on it. Being named is not work.
pub(super) fn of(found: &[Found], directory: &Path) -> Vec<Touch> {
    let mut places = Places {
        directory,
        checkouts: HashMap::new(),
    };
    let mut touches = BTreeMap::<(String, Relation), Touch>::new();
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
        touches
            .entry((target.clone(), signal.relation))
            .and_modify(|touch| {
                touch.first_at_unix_ms = touch.first_at_unix_ms.min(at_unix_ms);
                touch.last_at_unix_ms = touch.last_at_unix_ms.max(at_unix_ms);
                touch.by_subagent &= *by_subagent;
            })
            .or_insert(Touch {
                target,
                relation: signal.relation,
                first_at_unix_ms: at_unix_ms,
                last_at_unix_ms: at_unix_ms,
                by_subagent: *by_subagent,
            });
    }
    touches.into_values().collect()
}

/// `path` with the `~` it starts with, if any, as the shell reads it.
fn from_home(path: &str) -> PathBuf {
    path.strip_prefix('~')
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
        .and_then(|rest| {
            let home = directories::BaseDirs::new()?;
            Some(home.home_dir().join(rest.trim_start_matches('/')))
        })
        .unwrap_or_else(|| path.into())
}

/// The checkouts work was done in, each read once.
struct Places<'a> {
    /// Where the conversation was started.
    directory: &'a Path,
    checkouts: HashMap<PathBuf, Option<Checkout>>,
}

#[derive(Clone)]
struct Checkout {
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
                let checkout = self.checkout(&self.place(origin, directory.as_deref()))?;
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

    /// Where a command started in `origin`, else where the conversation was,
    /// did its work: where it `went` from there, if anywhere.
    fn place(&self, origin: &Origin, went: Option<&str>) -> PathBuf {
        [origin.directory.as_deref(), went]
            .into_iter()
            .flatten()
            .fold(self.directory.to_owned(), |place, next| {
                place.join(from_home(next))
            })
    }

    /// The project a command ran in: that of its directory, or, once that is
    /// gone, of what held it, else the conversation's own.
    fn project(&mut self, origin: &Origin, went: Option<&str>) -> Option<String> {
        let directory = super::super::conversations::normalize(&self.place(origin, went));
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
            .then(|| directory.ancestors().find_map(git_directories))
            .flatten()
            .and_then(|git| {
                let head = git.private.join("HEAD");
                Some(Checkout {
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

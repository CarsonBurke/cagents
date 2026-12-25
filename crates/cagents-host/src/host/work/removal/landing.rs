//! Whether what a pull request merged reached the project, in a clone of more
//! than one repository. One of them may be a person's fork, by either remote's
//! name, and what landed only there is not in the project.
use std::path::Path;

use super::forge::Snapshot;
use crate::{
    github::{GitHubRepoKey, remote_repository_key},
    repository::{CancellationToken, RepositoryService, is_ref_of_branch},
    worktree_content::{Inspection, Verdict},
};

/// Whether the `addresses` of a clone's remotes may name more than one
/// repository. Two that can't be told to be the same one count as two.
pub(in crate::host::work) fn several_repositories<'a>(
    addresses: impl IntoIterator<Item = &'a str>,
) -> bool {
    let mut addresses = addresses.into_iter();
    let Some(first) = addresses.next() else {
        return false;
    };
    let named = remote_repository_key(first);
    addresses.any(|other| {
        other != first
            && !named.as_ref().is_some_and(|named| {
                remote_repository_key(other).is_some_and(|other| other.same_repository(named))
            })
    })
}

/// A clone's remotes, by name and address.
pub(super) struct Remotes(Vec<(String, String)>);

impl Remotes {
    pub(super) fn of(worktree: &Path, cancellation: &CancellationToken) -> Result<Self, String> {
        let remotes = RepositoryService::system("git")
            .remotes(worktree, cancellation)
            .map_err(|error| format!("its remotes can't be read: {error}"))?;
        Ok(Self(
            remotes
                .into_iter()
                .filter_map(|remote| Some((remote.name, remote.fetch_url?)))
                .collect(),
        ))
    }

    fn several(&self) -> bool {
        several_repositories(self.0.iter().map(|(_, address)| address.as_str()))
    }

    /// Whether `refname` is a branch of `repository`, as a remote has it.
    pub(super) fn hold(&self, refname: &str, repository: &GitHubRepoKey) -> bool {
        let Some(name) = refname.strip_prefix("refs/remotes/") else {
            return false;
        };
        self.0.iter().any(|(remote, address)| {
            name.strip_prefix(remote.as_str())
                .is_some_and(|branch| branch.starts_with('/'))
                && remote_repository_key(address).is_some_and(|key| key.same_repository(repository))
        })
    }
}

/// Why the landed work of the `inspection` isn't known to be in the project's
/// default branch. Work that landed nowhere is for its verdict to say.
pub(super) fn elsewhere(
    snapshot: Option<&Snapshot>,
    inspection: &Inspection,
    cancellation: &CancellationToken,
) -> Result<Option<String>, String> {
    if inspection.verdict != Verdict::Landed {
        return Ok(None);
    }
    let default = RepositoryService::system("git")
        .default_branch_ref(&inspection.path, cancellation)
        .map_err(|error| error.to_string())?;
    Ok(
        landing_ref(snapshot, inspection, default, cancellation).map_or_else(Some, |landing| {
            aside(inspection.landed_in.as_deref(), landing.as_deref())
        }),
    )
}

/// Merged into another pull request's branch, work may never reach the default
/// one, and that branch may go.
fn aside(landed_in: Option<&str>, default: Option<&str>) -> Option<String> {
    let landed = landed_in.filter(|landed| Some(*landed) != default)?;
    Some(format!(
        "it landed in {}, not in the default branch",
        landed
            .strip_prefix("refs/remotes/")
            .or_else(|| landed.strip_prefix("refs/heads/"))
            .unwrap_or(landed)
    ))
}

/// The ref that the inspected work has to have landed in: `default`,
/// Git's own idea of the default branch, where the clone has one
/// repository. With several, only its merged pull request says which is
/// the project's, and only GitHub whether that is a fork. Otherwise says
/// why the worktree stays.
fn landing_ref(
    snapshot: Option<&Snapshot>,
    inspection: &Inspection,
    default: Option<String>,
    cancellation: &CancellationToken,
) -> Result<Option<String>, String> {
    let remotes = Remotes::of(&inspection.path, cancellation)?;
    if !remotes.several() {
        return Ok(default);
    }
    let head = inspection.head.as_deref();
    let merged = inspection.branch.as_deref().and_then(|branch| {
        let snapshot = snapshot?;
        let pull_request = snapshot
            .for_branch(branch, head)
            .filter(|pull_request| pull_request.state.0 == "MERGED")?
            .clone();
        Some((snapshot.repository.clone(), pull_request))
    });
    let Some((repository, pull_request)) = merged else {
        return Err(
            "its clone has several remotes, and no merged pull request says which one is \
                 the project's"
                .to_owned(),
        );
    };
    let name = format!("{}/{}", repository.owner, repository.name);
    let Some(base) = pull_request.base_repository else {
        return Err(format!(
            "its pull request merged into {name}, and it isn't known yet whether that is a fork"
        ));
    };
    if base.is_fork {
        return Err(format!(
            "its pull request merged into {name}, which is a fork"
        ));
    }
    if default
        .as_deref()
        .is_some_and(|default| remotes.hold(default, &repository))
    {
        return Ok(default);
    }
    // Git takes a fork's default branch for the clone's, as it does until
    // it has asked `upstream` for its own. GitHub's word then has to cover
    // everything in the worktree: this very commit merged into the
    // project's default branch, and nothing was added to it.
    let covered = Some(pull_request.head_ref_oid.as_str()) == head
        && inspection.staged + inspection.modified + inspection.untracked == 0
        && base
            .default_branch_ref
            .is_some_and(|branch| branch.name == pull_request.base_ref_name)
        && default.is_some_and(|default| {
            default.starts_with("refs/remotes/")
                && is_ref_of_branch(&default, &pull_request.base_ref_name)
        });
    if covered {
        Ok(inspection.landed_in.clone())
    } else {
        Err(format!(
            "it can't be told that it landed in the default branch of {name}"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remotes(remotes: &[(&str, &str)]) -> Remotes {
        Remotes(
            remotes
                .iter()
                .map(|(name, address)| ((*name).to_owned(), (*address).to_owned()))
                .collect(),
        )
    }

    #[test]
    fn remotes_of_one_repository_count_as_one() {
        const PROJECT: &str = "https://github.com/acme/app.git";
        assert!(!remotes(&[]).several());
        assert!(!remotes(&[("origin", "/srv/app.git")]).several());
        assert!(!remotes(&[("origin", PROJECT), ("ssh", "git@github.com:Acme/app")]).several());
        assert!(!remotes(&[("a", "/srv/app.git"), ("b", "/srv/app.git")]).several());
        assert!(
            remotes(&[
                ("origin", PROJECT),
                ("me", "https://github.com/person/app.git")
            ])
            .several()
        );
        assert!(remotes(&[("origin", PROJECT), ("copy", "/srv/app.git")]).several());
    }

    /// The branch a pull request merged into may go without reaching main.
    #[test]
    fn work_that_landed_aside_is_named_with_where() {
        const MAIN: Option<&str> = Some("refs/remotes/origin/main");
        assert_eq!(aside(MAIN, MAIN), None);
        assert_eq!(aside(None, MAIN), None);
        assert_eq!(
            aside(Some("refs/remotes/origin/part-1"), MAIN).unwrap(),
            "it landed in origin/part-1, not in the default branch"
        );
        assert!(aside(MAIN, None).is_some());
    }

    #[test]
    fn a_ref_is_held_by_the_remote_of_its_name() {
        let remotes = remotes(&[
            ("origin", "https://github.com/person/app.git"),
            ("upstream", "git@github.com:acme/app.git"),
        ]);
        let project = GitHubRepoKey::new("github.com", None, "acme", "app").unwrap();
        assert!(remotes.hold("refs/remotes/upstream/main", &project));
        assert!(!remotes.hold("refs/remotes/origin/main", &project));
        assert!(!remotes.hold("refs/remotes/upstream-old/main", &project));
        assert!(!remotes.hold("refs/heads/main", &project));
    }
}

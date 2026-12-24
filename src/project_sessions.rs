//! Ownership rules for closing project sessions on the daemon's machine.
#[cfg(any(feature = "ui", feature = "host"))]
use crate::model::ChannelId;
use crate::model::{ProjectKind, TerminalId};
#[cfg(any(feature = "ui", feature = "host"))]
use crate::repository::{CancellationToken, RepositoryService};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectSessionClosure {
    pub scope: ProjectSessionScope,
    pub ownership: ProjectSessionOwnership,
}

#[cfg(any(test, feature = "test-support"))]
impl ProjectSessionClosure {
    pub fn for_roots(roots: Vec<PathBuf>) -> Self {
        Self {
            scope: ProjectSessionScope::new(roots, Vec::new()),
            ownership: ProjectSessionOwnership::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectSessionScope {
    roots: Vec<PathBuf>,
    protected: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProjectSessionOwnership {
    pub owned: BTreeSet<TerminalId>,
    pub protected: BTreeSet<TerminalId>,
    pub directories: BTreeMap<TerminalId, Vec<PathBuf>>,
    #[serde(skip)]
    pub local_database: Option<PathBuf>,
}

#[cfg(any(feature = "ui", feature = "host"))]
/// Saved ownership evidence from another window. Directory scopes are not
/// project identities: callers must classify them against current shared roots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SavedSessionOwner {
    Project(PathBuf),
    UnpublishedChannel { id: ChannelId, repository: PathBuf },
    Directory(PathBuf),
}

#[cfg(any(feature = "ui", feature = "host"))]
impl ProjectSessionOwnership {
    pub fn extend_saved(&mut self, owners: Vec<(TerminalId, SavedSessionOwner)>, project: &Path) {
        for (id, owner) in owners {
            match owner {
                SavedSessionOwner::Project(path) if path == project => {
                    self.owned.insert(id);
                }
                SavedSessionOwner::Project(_) | SavedSessionOwner::UnpublishedChannel { .. } => {
                    self.protected.insert(id);
                }
                SavedSessionOwner::Directory(path) => {
                    self.directories.entry(id).or_default().push(path);
                }
            }
        }
    }

    pub fn contains(&self, id: TerminalId, directory: &Path, scope: &ProjectSessionScope) -> bool {
        if self.protected.contains(&id) {
            return false;
        }
        if let Some(directories) = self.directories.get(&id) {
            // A retained view wins when windows disagree about ownership.
            if directories.iter().any(|path| !scope.contains(path)) {
                return false;
            }
            return true;
        }
        self.owned.contains(&id) || scope.contains(directory)
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static SCOPE_RESOLUTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many paths this thread has resolved on disk for a project scope.
#[cfg(any(test, feature = "test-support"))]
pub fn scope_resolutions() -> usize {
    SCOPE_RESOLUTIONS.get()
}

/// Resolves `path` on disk, as every root and directory a scope compares is.
/// A device window's paths are the device's, as its daemon reported them,
/// and resolving them here would read this computer's files instead.
fn resolve_scope_path(path: &Path) -> Option<PathBuf> {
    if crate::device::is_remote() {
        return None;
    }
    #[cfg(any(test, feature = "test-support"))]
    SCOPE_RESOLUTIONS.set(SCOPE_RESOLUTIONS.get() + 1);
    path.canonicalize().ok()
}

impl ProjectSessionScope {
    pub fn new(roots: Vec<PathBuf>, protected: Vec<PathBuf>) -> Self {
        let canonical = |paths: Vec<PathBuf>| {
            paths
                .into_iter()
                .map(|path| resolve_scope_path(&path).unwrap_or(path))
                .collect()
        };
        Self {
            roots: canonical(roots),
            protected: canonical(protected),
        }
    }

    pub fn contains(&self, directory: &Path) -> bool {
        let directory = resolve_scope_path(directory).unwrap_or_else(|| directory.to_path_buf());
        let depth = |roots: &[PathBuf]| {
            roots
                .iter()
                .filter(|root| directory.starts_with(root))
                .map(|root| root.components().count())
                .max()
        };
        match (depth(&self.roots), depth(&self.protected)) {
            (Some(owned), Some(protected)) => owned > protected,
            (Some(_), None) => true,
            _ => false,
        }
    }
}

/// The directories whose sessions belong to the Git project kept under `key`:
/// its repository's worktrees, or its folder once that has no `.git`.
#[cfg(any(feature = "ui", feature = "host"))]
pub fn project_worktrees(key: &Path) -> Result<Vec<PathBuf>, String> {
    let repository =
        crate::project_location::recorded_repository(key).map_err(|error| error.to_string())?;
    let Some(repository) = repository else {
        return Ok(vec![key.to_path_buf()]);
    };
    RepositoryService::system("git")
        .list_worktrees(&repository, &CancellationToken::default())
        .map(|records| records.into_iter().map(|record| record.path).collect())
        .map_err(|error| error.to_string())
}

pub fn shared_project_session_scope(
    roots: &[PathBuf],
    repository: &Path,
    projects: &[crate::workspace_model::ModelProject],
    list_worktree_paths: impl Fn(&Path) -> Result<Vec<PathBuf>, String>,
) -> Result<ProjectSessionScope, String> {
    let mut protected = Vec::new();
    for project in projects {
        if project.repository == repository {
            continue;
        }
        match project.kind {
            ProjectKind::Folder => protected.push(project.repository.clone()),
            ProjectKind::Git => {
                let worktrees = list_worktree_paths(&project.repository)
                    .map_err(|error| format!("Could not verify worktrees owned by {} before removing this project: {error}", project.name))?;
                protected.extend(worktrees);
            }
        }
    }
    Ok(ProjectSessionScope::new(roots.to_vec(), protected))
}

#[cfg(all(test, any(feature = "ui", feature = "host")))]
mod tests {
    use super::*;

    /// Closing such a project must not reach the sessions of the repository
    /// around it.
    #[test]
    fn a_folder_that_lost_its_repository_owns_only_itself() {
        let directory = tempfile::tempdir().unwrap();
        let around = directory.path().canonicalize().unwrap();
        let folder = around.join("notes");
        let linked = around.join("linked");
        std::fs::create_dir(&folder).unwrap();
        let git = |cwd: &Path, arguments: &[&str]| {
            let output = std::process::Command::new("git")
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(arguments)
                .current_dir(cwd)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {arguments:?}: {output:?}");
        };
        for repository in [&around, &folder] {
            git(repository, &["init", "--quiet"]);
            git(
                repository,
                &["commit", "--quiet", "--allow-empty", "-m", "one"],
            );
        }
        git(
            &folder,
            &["worktree", "add", "--quiet", linked.to_str().unwrap()],
        );
        assert_eq!(
            project_worktrees(&folder).unwrap(),
            [folder.clone(), linked]
        );
        assert_eq!(
            project_worktrees(&around.join(".git")).unwrap(),
            [around.as_path()]
        );

        std::fs::write(folder.join(".git/HEAD"), "broken\n").unwrap();
        assert!(project_worktrees(&folder).is_err());
        assert!(project_worktrees(&folder.join(".git")).is_err());
        std::fs::remove_dir_all(folder.join(".git")).unwrap();
        assert_eq!(project_worktrees(&folder).unwrap(), [folder.as_path()]);
        assert!(project_worktrees(&around.join("missing")).is_err());
    }
}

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
        depth_in(&self.roots, &directory) > depth_in(&self.protected, &directory)
            && self.worktree_of_another(&directory).is_none()
    }

    /// Protects by its own path every checkout that holds one of `directories`
    /// and belongs to another project, for a window on another computer. It
    /// can't read the file that says so.
    pub fn protect_checkouts_of_others<'a>(
        &mut self,
        directories: impl IntoIterator<Item = &'a Path>,
    ) {
        for directory in directories {
            let directory =
                resolve_scope_path(directory).unwrap_or_else(|| directory.to_path_buf());
            if let Some(checkout) = self.worktree_of_another(&directory).map(Path::to_path_buf)
                && !self.protected.contains(&checkout)
            {
                self.protected.push(checkout);
            }
        }
    }

    /// The checkout inside the owned roots that holds `directory` and belongs
    /// to a protected project. A project can't list the worktrees of a
    /// repository that is gone, nor always a main checkout kept apart from its
    /// Git directory. One among these is left to it by the repository its
    /// `.git` names. No open project there, as after a rename, leaves it with
    /// the root.
    fn worktree_of_another<'a>(&self, directory: &'a Path) -> Option<&'a Path> {
        if self.protected.is_empty() || crate::device::is_remote() {
            return None;
        }
        depth_in(&self.roots, directory)?;
        directory
            .ancestors()
            .take_while(|path| !self.roots.iter().any(|root| root == path))
            .find_map(|path| {
                let repository = crate::project_location::claimed_repository(path)?;
                let repository =
                    crate::project_location::canonicalize_with_missing_tail(&repository)
                        .unwrap_or(repository);
                let checkout = crate::project_location::main_checkout_of(&repository);
                let claimed = |paths: &[PathBuf]| {
                    paths
                        .iter()
                        .any(|path| *path == repository || Some(path.as_path()) == checkout)
                };
                if claimed(&self.roots) {
                    Some(None)
                } else {
                    claimed(&self.protected).then_some(Some(path))
                }
            })
            .flatten()
    }
}

/// How deep the deepest of `roots` that holds `directory` is, which owns it.
/// `None`, less than any depth, when none does.
fn depth_in(roots: &[PathBuf], directory: &Path) -> Option<usize> {
    roots
        .iter()
        .filter(|root| directory.starts_with(root))
        .map(|root| root.components().count())
        .max()
}

fn is_missing(path: &Path) -> bool {
    matches!(
        path.symlink_metadata(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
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
            ProjectKind::Git => match list_worktree_paths(&project.repository) {
                Ok(worktrees) => protected.extend(worktrees),
                // Deleted, or on a drive that isn't mounted. Its own place
                // stays protected, and the scope finds its worktrees by it.
                Err(_) if is_missing(&project.repository) => protected.extend([
                    crate::workspace_model::primary_checkout(&project.repository).to_path_buf(),
                    project.repository.clone(),
                ]),
                Err(error) => {
                    return Err(format!(
                        "Could not verify worktrees owned by {} before removing this project: {error}",
                        project.name
                    ));
                }
            },
        }
    }
    Ok(ProjectSessionScope::new(roots.to_vec(), protected))
}

#[cfg(all(test, any(feature = "ui", feature = "host")))]
mod tests {
    use super::*;

    fn git(cwd: &Path, arguments: &[&str]) {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(arguments)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {arguments:?}: {output:?}");
    }

    /// Closing such a project must not reach the sessions of the repository
    /// around it.
    #[test]
    fn a_folder_that_lost_its_repository_owns_only_itself() {
        let directory = tempfile::tempdir().unwrap();
        let around = directory.path().canonicalize().unwrap();
        let folder = around.join("notes");
        let linked = around.join("linked");
        std::fs::create_dir(&folder).unwrap();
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

    /// Its project can't list it any more, so nothing else says whose it is.
    #[test]
    fn a_worktree_whose_repository_is_gone_is_not_the_surrounding_projects() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let around = root.join("around");
        let notes = root.join("notes");
        let bare = root.join("bare.git");
        for folder in [&around, &notes] {
            std::fs::create_dir(folder).unwrap();
        }
        git(&notes, &["init", "--quiet"]);
        git(&notes, &["commit", "--quiet", "--allow-empty", "-m", "one"]);
        git(
            &root,
            &[
                "clone",
                "--quiet",
                "--bare",
                "notes",
                bare.to_str().unwrap(),
            ],
        );
        let of_notes = around.join("of-notes");
        let of_bare = around.join("of-bare");
        let inside = notes.join("inside");
        for (repository, checkout) in [(&notes, &of_notes), (&notes, &inside), (&bare, &of_bare)] {
            git(
                repository,
                &[
                    "worktree",
                    "add",
                    "--quiet",
                    "--detach",
                    checkout.to_str().unwrap(),
                ],
            );
        }
        let project = |repository: &Path| crate::workspace_model::ModelProject {
            repository: repository.to_path_buf(),
            name: "Project".into(),
            kind: ProjectKind::Git,
            ordinal: 1,
        };
        let projects = [project(&notes), project(&bare)];
        let closing = |key: &Path| {
            shared_project_session_scope(&[key.to_path_buf()], key, &projects, project_worktrees)
                .unwrap()
        };
        let kept = |scope: &ProjectSessionScope| {
            assert!(scope.contains(&around.join("own")));
            for checkout in [&of_notes, &of_bare] {
                assert!(!scope.contains(checkout));
                assert!(!scope.contains(&checkout.join("deeper")));
            }
        };
        kept(&closing(&around));
        std::fs::remove_dir_all(notes.join(".git")).unwrap();
        std::fs::remove_file(bare.join("HEAD")).unwrap();
        kept(&closing(&around));
        assert!(
            closing(&notes).contains(&inside),
            "the project it was made in still closes it"
        );
        assert!(
            ProjectSessionScope::new(vec![of_notes.clone()], vec![notes.clone()])
                .contains(&of_notes),
            "a worktree closed by name is what was asked for"
        );
        assert!(
            ProjectSessionScope::new(vec![around.clone()], Vec::new()).contains(&of_notes),
            "nothing else claims it"
        );
    }

    /// Git lists such a checkout as its Git directory, if as anything.
    #[test]
    fn a_checkout_kept_apart_from_its_git_directory_is_not_the_surrounding_projects() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let around = root.join("around");
        let kept = root.join("kept");
        let apart = around.join("apart");
        std::fs::create_dir(&around).unwrap();
        git(&around, &["init", "--quiet"]);
        git(
            &around,
            &[
                "init",
                "--quiet",
                "--separate-git-dir",
                kept.to_str().unwrap(),
                "apart",
            ],
        );
        let key = around.join(".git");
        let closing = |projects: &[crate::workspace_model::ModelProject]| {
            shared_project_session_scope(
                std::slice::from_ref(&around),
                &key,
                projects,
                project_worktrees,
            )
            .unwrap()
        };
        let project = |repository: &Path| crate::workspace_model::ModelProject {
            repository: repository.to_path_buf(),
            name: "Project".into(),
            kind: ProjectKind::Git,
            ordinal: 1,
        };
        let other = root.join("other");
        std::fs::create_dir(&other).unwrap();
        git(&other, &["init", "--quiet"]);
        let other = project(&other.join(".git"));

        let beside = closing(&[other.clone(), project(&kept)]);
        assert!(!beside.contains(&apart));
        assert!(!beside.contains(&apart.join("deeper")));
        assert!(beside.contains(&around.join("own")));
        assert!(
            closing(std::slice::from_ref(&other)).contains(&apart),
            "no open project claims it"
        );

        // On a drive that isn't mounted, say.
        std::fs::remove_dir_all(&kept).unwrap();
        let beside = closing(&[other.clone(), project(&kept)]);
        assert!(!beside.contains(&apart));
        assert!(!beside.contains(&apart.join("deeper")));
        assert!(beside.contains(&around.join("own")));
        assert!(closing(std::slice::from_ref(&other)).contains(&apart));

        // A submodule's is named the same way. Only a project open for the
        // submodule itself keeps it from the one around it.
        let submodule = around.join("submodule");
        std::fs::create_dir(&submodule).unwrap();
        std::fs::write(
            submodule.join(".git"),
            "gitdir: ../.git/modules/submodule\n",
        )
        .unwrap();
        let of_submodule = project(&key.join("modules/submodule"));
        assert!(!closing(&[other.clone(), of_submodule]).contains(&submodule));
        assert!(closing(&[other]).contains(&submodule));
    }

    /// Its worktrees still name the place it was in before.
    #[test]
    fn a_renamed_repository_closes_the_sessions_in_its_worktrees() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let (old, new) = (root.join("old"), root.join("new"));
        std::fs::create_dir(&old).unwrap();
        git(&old, &["init", "--quiet"]);
        git(&old, &["commit", "--quiet", "--allow-empty", "-m", "one"]);
        git(
            &old,
            &["worktree", "add", "--quiet", "--detach", ".worktrees/a"],
        );
        std::fs::rename(&old, &new).unwrap();
        let linked = new.join(".worktrees/a");
        let closing_beside = |protected: &Path| {
            ProjectSessionScope::new(vec![new.clone()], vec![protected.to_path_buf()])
        };
        assert!(
            closing_beside(&root).contains(&linked),
            "an open folder around both places doesn't claim it"
        );
        std::fs::create_dir(&old).unwrap();
        assert!(
            !closing_beside(&old).contains(&linked),
            "a project open there may have made it"
        );
        assert!(
            !ProjectSessionScope::new(vec![old], vec![new.clone()]).contains(&linked),
            "nor does that project end it from outside"
        );
    }
}

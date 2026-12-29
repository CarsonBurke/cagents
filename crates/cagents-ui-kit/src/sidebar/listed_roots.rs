//! Where the listed projects' checkouts are: what the folder of a chat is
//! looked up in to put its news on a row.
//!
//! Agents start and stop all the time, a checkout comes or goes now and then,
//! and a repository can have thousands. So the lookups are kept until a
//! project lists other checkouts, rather than built for each change of an
//! agent.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
};

use super::{SidebarProject, attention_roots};
use crate::{
    model::{ProjectId, ProjectKind, WorktreeId},
    revision::SharedRevisioned,
};

/// A worktree's row, or a Folder's root, which has none.
pub(super) type Checkout = (ProjectId, WorktreeId);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ListedRoots {
    /// What each project listed, in order: it says whether the rest still
    /// holds.
    projects: Vec<Listed>,
    /// The checkout at each folder, or `None` where two are listed at one.
    at: HashMap<Arc<Path>, Option<Checkout>>,
    checkouts: HashSet<Checkout>,
}

#[derive(Debug, Clone)]
struct Listed {
    project: ProjectId,
    kind: ProjectKind,
    roots: Vec<(WorktreeId, Arc<Path>)>,
    /// The revision of the project's rows last found to have these roots.
    revision: u64,
}

impl PartialEq for Listed {
    fn eq(&self, other: &Self) -> bool {
        self.project == other.project && self.kind == other.kind && self.roots == other.roots
    }
}

impl Eq for Listed {}

impl Listed {
    fn describes(&self, project: &SidebarProject) -> bool {
        if (self.project, self.kind) != (project.id, project.kind) {
            return false;
        }
        // The rows say all there is but for a Folder, whose root has none.
        let same_rows = self.kind != ProjectKind::Folder
            && self.revision == SharedRevisioned::revision(&project.worktrees);
        same_rows
            || self
                .roots
                .iter()
                .map(|(worktree, path)| (*worktree, &**path))
                .eq(attention_roots(project))
    }
}

impl ListedRoots {
    pub(super) fn read(projects: &[SidebarProject]) -> Self {
        let mut read = Self::default();
        for project in projects {
            let roots = attention_roots(project)
                .map(|(worktree, path)| (worktree, Arc::<Path>::from(path)))
                .collect::<Vec<_>>();
            for (worktree, path) in &roots {
                let checkout = (project.id, *worktree);
                read.checkouts.insert(checkout);
                read.at
                    .entry(path.clone())
                    .and_modify(|listed| {
                        if *listed != Some(checkout) {
                            *listed = None;
                        }
                    })
                    .or_insert(Some(checkout));
            }
            read.projects.push(Listed {
                project: project.id,
                kind: project.kind,
                roots,
                revision: SharedRevisioned::revision(&project.worktrees),
            });
        }
        read
    }

    /// Whether these are the roots of `projects`, in order.
    pub(super) fn describe(&self, projects: &[SidebarProject]) -> bool {
        self.projects.len() == projects.len()
            && self
                .projects
                .iter()
                .zip(projects)
                .all(|(listed, project)| listed.describes(project))
    }

    /// [`Self::describe`], which costs next to nothing the next time unless
    /// the rows change again.
    pub(super) fn still_describe(&mut self, projects: &[SidebarProject]) -> bool {
        if !self.describe(projects) {
            return false;
        }
        for (listed, project) in self.projects.iter_mut().zip(projects) {
            listed.revision = SharedRevisioned::revision(&project.worktrees);
        }
        true
    }

    /// The checkout whose own folder is `path`, or `None` if it is none's. A
    /// folder two are listed at is `Some(None)`: it places nothing.
    pub(super) fn at(&self, path: &Path) -> Option<Option<Checkout>> {
        self.at.get(path).copied()
    }

    pub(super) fn has(&self, checkout: Checkout) -> bool {
        self.checkouts.contains(&checkout)
    }

    pub(super) fn has_project(&self, project: ProjectId) -> bool {
        self.projects.iter().any(|listed| listed.project == project)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{repository::RepositoryId, sidebar::SidebarWorktree};
    use uuid::Uuid;

    fn row(id: u128, path: &str) -> SidebarWorktree {
        SidebarWorktree::new(
            WorktreeId::from_uuid(Uuid::from_u128(id)),
            path.into(),
            None,
            false,
            false,
            None,
            None,
            None,
        )
    }

    /// A repository with a linked worktree, and one that is listed as a
    /// Folder too.
    fn projects() -> Vec<SidebarProject> {
        let project = |id, repository: &str, rows| {
            let id = Uuid::from_u128(id);
            SidebarProject::new(
                ProjectId::from_uuid(id),
                RepositoryId(id),
                "Project".into(),
                repository.into(),
                rows,
                Vec::new(),
            )
        };
        vec![
            project(1, "/app", vec![row(10, "/app"), row(11, "/app-fix")]),
            project(2, "/notes", vec![row(20, "/notes")]),
            project(3, "/notes", Vec::new()).with_kind(ProjectKind::Folder),
        ]
    }

    #[test]
    fn a_folder_is_looked_up_as_the_checkout_at_it() {
        let projects = projects();
        let roots = ListedRoots::read(&projects);
        let linked = (projects[0].id, projects[0].worktrees[1].id);
        assert_eq!(roots.at(Path::new("/app-fix")), Some(Some(linked)));
        assert_eq!(roots.at(Path::new("/app-fix/src")), None);
        assert_eq!(roots.at(Path::new("/notes")), Some(None), "two are there");
        assert!(roots.has(linked));
        assert!(!roots.has((projects[1].id, linked.1)));
        assert!(roots.has_project(projects[2].id));
    }

    #[test]
    fn the_roots_hold_until_a_project_lists_others() {
        let mut projects = projects();
        let mut roots = ListedRoots::read(&projects);
        projects[0].worktrees[1].created_at_unix_ms = Some(1);
        assert!(
            roots.still_describe(&projects),
            "what else a row says moves no checkout"
        );

        let changes: [(&str, fn(&mut Vec<SidebarProject>)); 8] = [
            ("a worktree moved", |all| {
                all[0].worktrees[1].path = "/moved".into()
            }),
            ("another took its place", |all| {
                all[0].worktrees[1] = row(12, "/app-fix")
            }),
            ("a worktree went", |all| drop(all[0].worktrees.pop())),
            ("a worktree came", |all| {
                all[1].worktrees.push(row(21, "/notes-fix"))
            }),
            ("a Folder moved", |all| {
                all[2].repository = "/elsewhere".into()
            }),
            ("a repository became a Folder", |all| {
                all[1].kind = ProjectKind::Folder
            }),
            ("a project went", |all| drop(all.pop())),
            ("the projects changed places", |all| all.swap(0, 1)),
        ];
        for (what, change) in changes {
            let mut changed = projects.clone();
            change(&mut changed);
            assert!(!roots.still_describe(&changed), "{what}");
            assert_ne!(roots, ListedRoots::read(&changed), "{what}");
        }
        assert!(roots.still_describe(&projects));
    }
}

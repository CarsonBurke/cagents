//! Where a pane works, which the inspector's quick actions name.

use super::*;

impl Cagents {
    /// Where `card` works: its branch and project, as Projects lists them,
    /// else its folder, with the full path, home as `~`, which the
    /// inspector's header names.
    pub(super) fn pane_place(&self, card: CardId) -> Place {
        let Some(directory) = self.quick_action_directory(card) else {
            return Place {
                label: "No folder".to_owned(),
                path: String::new(),
                project: None,
                branch: None,
            };
        };
        let path = display_path(directory).into_owned();
        let folder = || {
            directory
                .file_name()
                .map_or_else(|| path.clone(), |name| name.to_string_lossy().into_owned())
        };
        // The first project that lists the folder, as a worktree ahead of as
        // its repository.
        let worktree = self.first_worktree_at(directory);
        let listed = self
            .sidebar_model
            .projects
            .iter()
            .find_map(|project| match worktree {
                Some((owner, worktree)) if owner.id == project.id => {
                    Some((project, worktree.branch.clone()))
                }
                _ => (project.repository == directory).then_some((project, None)),
            });
        let (label, project, branch) = match listed {
            Some((project, branch)) => {
                let place = branch.clone().unwrap_or_else(folder);
                let label = format!("{place} · {}", project.name);
                (label, project.name.clone(), branch)
            }
            None => (folder(), folder(), None),
        };
        Place {
            label,
            path,
            project: Some(project),
            branch,
        }
    }
}

pub(super) struct Place {
    pub(super) label: String,
    pub(super) path: String,
    /// The project Projects lists the folder under, or the folder's own
    /// name when Projects doesn't list it; none without a folder.
    pub(super) project: Option<String>,
    /// The branch checked out there, when Projects lists it as a worktree.
    pub(super) branch: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The place `app`'s focused pane, a terminal, shows after it moves to
    /// `directory`.
    fn place_in(app: &mut Cagents, directory: &str) -> String {
        let terminal = app.workspace.focused().unwrap();
        let CardKind::Terminal(session) = &mut app.card_state_mut(terminal).unwrap().kind else {
            unreachable!("the test app's pane is a terminal")
        };
        session.launch.working_directory = directory.into();
        app.pane_place(terminal).label
    }

    /// Checks places before the update that indexes what Projects lists, and
    /// after it.
    fn assert_places(app: &mut Cagents, places: &[(&str, &str)]) {
        for indexed in [false, true] {
            if indexed {
                app.refresh_worktree_owners(None);
            }
            for (directory, place) in places {
                assert_eq!(place_in(app, directory), *place, "indexed: {indexed}");
            }
        }
    }

    #[test]
    fn a_panes_place_is_its_branch_and_project_or_its_folder() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        app.sidebar_model = crate::sidebar::test_support::panel_model();
        assert_places(
            &mut app,
            &[
                ("/repo/fix-sidebar", "fix-sidebar · cagents"),
                // The repository itself, and a folder Projects doesn't list.
                ("/repo/cagents", "cagents · cagents"),
                ("/elsewhere/scratch", "scratch"),
            ],
        );

        // A change to Projects is seen at the next draw.
        app.sidebar_model.projects[0].name = "renamed".into();
        app.sidebar_model.projects[0].worktrees[1].branch = None;
        assert_places(
            &mut app,
            &[
                ("/repo/main", "main · renamed"),
                ("/repo/fix-sidebar", "fix-sidebar · renamed"),
            ],
        );
    }

    #[test]
    fn the_first_project_to_list_a_folder_places_it() {
        let project = |name: &str, repository: &str, worktrees: &[(&str, &str)]| {
            let worktrees = worktrees
                .iter()
                .map(|(path, branch)| {
                    let mut worktree = sidebar::SidebarWorktree::from_durable(
                        crate::model::WorktreeId::new(),
                        path.into(),
                        None,
                    );
                    worktree.branch = Some((*branch).into());
                    worktree
                })
                .collect();
            sidebar::SidebarProject::new(
                ProjectId::new(),
                crate::repository::RepositoryId::new(),
                name.into(),
                repository.into(),
                worktrees,
                Vec::new(),
            )
        };
        let mut app = super::super::tests::context_inspector_test_app(true);
        *app.sidebar_model.projects = vec![
            project("first", "/shared", &[("/first/wt", "one")]),
            project(
                "second",
                "/second",
                &[("/shared", "two"), ("/first/wt", "three")],
            ),
            project("third", "/third", &[("/third", "main")]),
        ];
        assert_places(
            &mut app,
            &[
                ("/shared", "shared · first"),
                ("/first/wt", "one · first"),
                // Within a project, its worktree comes ahead of its repository.
                ("/third", "main · third"),
            ],
        );
    }
}

//! Tells which project, and which of its worktrees, a directory is part of.
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

/// Where agents keep worktrees within a project.
const WORKTREES: [&[&str]; 2] = [&[".worktrees"], &[".claude", "worktrees"]];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located {
    /// The project's directory.
    pub project: PathBuf,
    /// The worktree's name, or `None` in the project's own checkout.
    pub worktree: Option<String>,
}

/// Locates directories, looking at each once.
#[derive(Debug, Default)]
pub struct Locator {
    /// The projects cagents knows.
    projects: Vec<PathBuf>,
    known: HashMap<PathBuf, Located>,
}

impl Locator {
    pub fn new(projects: impl IntoIterator<Item = PathBuf>) -> Self {
        let mut projects: Vec<_> = projects.into_iter().collect();
        // The innermost of two that contain a directory is its project.
        projects.sort_by_key(|project| std::cmp::Reverse(project.components().count()));
        Self {
            projects,
            known: HashMap::new(),
        }
    }

    pub fn locate(&mut self, directory: &Path) -> &Located {
        // Not `entry`, which would copy the path of one already known.
        if !self.known.contains_key(directory) {
            let located = self.find(directory);
            self.known.insert(directory.to_owned(), located);
        }
        &self.known[directory]
    }

    /// Where a directory located before is.
    pub fn found(&self, directory: &Path) -> &Located {
        &self.known[directory]
    }

    /// The projects of every directory located.
    pub fn projects_found(&self) -> impl Iterator<Item = &Path> {
        self.known.values().map(|located| located.project.as_path())
    }

    fn find(&self, directory: &Path) -> Located {
        // By name alone, which also places a worktree that is long gone.
        if let Some((project, worktree)) = nested(directory) {
            return Located {
                project,
                worktree: Some(worktree),
            };
        }
        if let Some(located) = checkout(directory) {
            return located;
        }
        let project = self
            .projects
            .iter()
            .find(|project| directory.starts_with(project));
        Located {
            project: project.cloned().unwrap_or_else(|| directory.to_owned()),
            worktree: None,
        }
    }
}

/// The project and worktree of a directory within `<project>/.worktrees` or
/// `<project>/.claude/worktrees`.
fn nested(directory: &Path) -> Option<(PathBuf, String)> {
    let parts: Vec<Component<'_>> = directory.components().collect();
    (0..parts.len()).find_map(|at| {
        WORKTREES.iter().find_map(|folders| {
            let after = at + folders.len();
            let found = parts
                .get(at..after)?
                .iter()
                .zip(*folders)
                .all(|(part, folder)| part.as_os_str() == *folder);
            let name = parts.get(after)?.as_os_str().to_string_lossy();
            found.then(|| (parts[..at].iter().collect(), name.into_owned()))
        })
    })
}

/// The repository whose checkout contains `directory`, or as much of it as
/// is left.
fn checkout(directory: &Path) -> Option<Located> {
    directory.ancestors().find_map(|folder| {
        let git = folder.join(".git");
        let metadata = std::fs::symlink_metadata(&git).ok()?;
        if metadata.is_dir() {
            return Some(Located {
                project: folder.to_owned(),
                worktree: None,
            });
        }
        // A linked worktree names its place in the repository's own folder:
        // `gitdir: <project>/.git/worktrees/<name>`.
        let text = std::fs::read_to_string(&git).ok()?;
        let own = folder.join(text.trim().strip_prefix("gitdir: ")?);
        let linked = own.parent().filter(|parent| parent.ends_with("worktrees"));
        Some(match linked.and_then(Path::parent) {
            Some(common) => Located {
                project: if common.ends_with(".git") {
                    common.parent().unwrap_or(common).to_owned()
                } else {
                    common.to_owned()
                },
                worktree: Some(folder.file_name()?.to_string_lossy().into_owned()),
            },
            // A submodule is a project of its own.
            None => Located {
                project: folder.to_owned(),
                worktree: None,
            },
        })
    })
}

/// A name for each project: its folder's, with as many of the folders it is
/// in as it takes to tell it from the others.
pub fn names<'a>(projects: impl IntoIterator<Item = &'a Path>) -> HashMap<&'a Path, String> {
    let mut left: Vec<&Path> = projects.into_iter().collect();
    left.sort_unstable();
    left.dedup();
    let mut names = HashMap::with_capacity(left.len());
    let mut depth = 1;
    while !left.is_empty() {
        let mut same: HashMap<String, Vec<&Path>> = HashMap::new();
        for project in left.drain(..) {
            let parts: Vec<_> = project
                .components()
                .filter(|part| matches!(part, Component::Normal(_)))
                .collect();
            let name: PathBuf = parts[parts.len().saturating_sub(depth)..].iter().collect();
            let name = if name.as_os_str().is_empty() {
                project.display().to_string()
            } else {
                name.display().to_string()
            };
            same.entry(name).or_default().push(project);
        }
        for (name, projects) in same {
            match projects[..] {
                [project] => {
                    names.insert(project, name);
                }
                _ => left.extend(projects),
            }
        }
        depth += 1;
        // Paths that read alike only differ in bytes that aren't text.
        if depth > 64 {
            names.extend(
                left.drain(..)
                    .map(|project| (project, project.display().to_string())),
            );
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_worktree_belongs_to_the_project_it_is_in_even_when_gone() {
        let mut locator = Locator::new([]);
        for (directory, project, worktree) in [
            ("/none/shop/.worktrees/cart/src", "/none/shop", Some("cart")),
            (
                "/none/shop/.claude/worktrees/cart",
                "/none/shop",
                Some("cart"),
            ),
            ("/none/shop/.worktrees", "/none/shop/.worktrees", None),
        ] {
            assert_eq!(
                *locator.locate(Path::new(directory)),
                Located {
                    project: project.into(),
                    worktree: worktree.map(str::to_owned),
                },
                "{directory}"
            );
        }
    }

    #[test]
    fn a_checkout_is_found_from_within_it_and_from_a_linked_worktree() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let shop = root.join("shop");
        std::fs::create_dir_all(shop.join(".git/worktrees/cart")).unwrap();
        std::fs::create_dir_all(shop.join("src")).unwrap();
        let cart = root.join("elsewhere/cart");
        std::fs::create_dir_all(&cart).unwrap();
        std::fs::write(
            cart.join(".git"),
            format!("gitdir: {}\n", shop.join(".git/worktrees/cart").display()),
        )
        .unwrap();
        let mut locator = Locator::new([]);
        assert_eq!(
            *locator.locate(&shop.join("src/gone")),
            Located {
                project: shop.clone(),
                worktree: None
            }
        );
        assert_eq!(
            *locator.locate(&cart),
            Located {
                project: shop,
                worktree: Some("cart".into())
            }
        );
    }

    #[test]
    fn a_folder_without_a_repository_is_part_of_the_innermost_project_known() {
        let mut locator = Locator::new(["/none/notes".into(), "/none/notes/trips".into()]);
        for (directory, project) in [
            ("/none/notes/trips/may", "/none/notes/trips"),
            ("/none/notes/list", "/none/notes"),
            ("/none/other", "/none/other"),
        ] {
            assert_eq!(
                locator.locate(Path::new(directory)).project,
                Path::new(project)
            );
        }
    }

    #[test]
    fn projects_of_one_name_are_told_apart_by_their_folders() {
        let projects = ["/a/work/shop", "/a/home/shop", "/a/work/site", "/"].map(Path::new);
        let names = names(projects);
        assert_eq!(
            projects.map(|project| names[project].as_str()),
            ["work/shop", "home/shop", "site", "/"]
        );
    }
}

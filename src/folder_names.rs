//! Names folders shown side by side.

use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
};

/// A name for each folder: its own, with as many of the folders it is in as it
/// takes to tell it from the others.
pub fn told_apart<'a>(folders: impl IntoIterator<Item = &'a Path>) -> HashMap<&'a Path, String> {
    let mut left: Vec<&Path> = folders.into_iter().collect();
    left.sort_unstable();
    left.dedup();
    let mut names = HashMap::with_capacity(left.len());
    let mut depth = 1;
    while !left.is_empty() {
        let mut same: HashMap<String, Vec<&Path>> = HashMap::new();
        for folder in left.drain(..) {
            let parts: Vec<_> = folder
                .components()
                .filter(|part| matches!(part, Component::Normal(_)))
                .collect();
            let name: PathBuf = parts[parts.len().saturating_sub(depth)..].iter().collect();
            let name = if name.as_os_str().is_empty() {
                folder.display().to_string()
            } else {
                name.display().to_string()
            };
            same.entry(name).or_default().push(folder);
        }
        for (name, folders) in same {
            match folders[..] {
                [folder] => {
                    names.insert(folder, name);
                }
                _ => left.extend(folders),
            }
        }
        depth += 1;
        // Paths that read alike only differ in bytes that aren't text.
        if depth > 64 {
            names.extend(
                left.drain(..)
                    .map(|folder| (folder, folder.display().to_string())),
            );
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_of_one_name_are_told_apart_by_the_folders_they_are_in() {
        let folders = ["/a/work/shop", "/a/home/shop", "/a/work/site", "/"].map(Path::new);
        let names = told_apart(folders);
        assert_eq!(
            folders.map(|folder| names[folder].as_str()),
            ["work/shop", "home/shop", "site", "/"]
        );
    }
}

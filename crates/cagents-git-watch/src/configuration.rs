//! Which part of a repository's shared configuration a write changed.
//!
//! Git keeps every branch's upstream in the one file all worktrees share, and
//! rewrites it for each branch that is created or pushed with one. With many
//! worktrees that is constant, while the settings that bear on all of them
//! hardly ever change.
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    hash::{DefaultHasher, Hasher},
    path::Path,
};

use cagents::model::ProjectId;

/// What a repository's configuration held: a hash of each branch's settings,
/// and one of everything else.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Settings {
    branches: BTreeMap<Vec<u8>, u64>,
    shared: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Moved {
    /// Something other than branches' own settings, or it is not known what.
    Shared,
    /// Only the settings of these branches; none where the file says the same.
    Branches(BTreeSet<Vec<u8>>),
}

impl Settings {
    /// What the configuration in `common_dir` holds, where it can be read.
    fn read(common_dir: &Path) -> Option<Self> {
        let text = std::fs::read(common_dir.join("config")).ok()?;
        Some(Self::parse(&text))
    }

    /// Records the configuration in `common_dir` as what `project` has now, so
    /// that the first write after this can be told from the settings it left
    /// alone.
    ///
    /// A write made before this then counts as no change once its event
    /// arrives. The caller must be about to publish a change that has every
    /// status read before now checked against the file.
    pub fn record(common_dir: &Path, known: &mut BTreeMap<ProjectId, Self>, project: ProjectId) {
        // An earlier record goes, even for a file that can't be read. Statuses
        // are about to be read under the settings there are now, and a write
        // that brings the earlier ones back must not look like no change.
        match Self::read(common_dir) {
            Some(now) => known.insert(project, now),
            None => known.remove(&project),
        };
    }

    /// Compares the configuration in `common_dir` with what `known` recorded,
    /// and records it.
    pub fn moved(common_dir: &Path, known: Entry<'_, ProjectId, Self>) -> Moved {
        let Some(now) = Self::read(common_dir) else {
            if let Entry::Occupied(known) = known {
                known.remove();
            }
            return Moved::Shared;
        };
        match known {
            Entry::Vacant(known) => {
                known.insert(now);
                Moved::Shared
            }
            Entry::Occupied(mut known) => {
                let before = known.insert(now);
                known.get().since(&before)
            }
        }
    }

    fn since(&self, before: &Self) -> Moved {
        if self.shared != before.shared {
            return Moved::Shared;
        }
        let differs = |a: &Self, b: &Self| {
            a.branches
                .iter()
                .filter(|(branch, settings)| b.branches.get(*branch) != Some(settings))
                .map(|(branch, _)| branch.clone())
                .collect::<Vec<_>>()
        };
        let mut moved = BTreeSet::from_iter(differs(self, before));
        moved.extend(differs(before, self));
        Moved::Branches(moved)
    }

    fn parse(text: &[u8]) -> Self {
        let mut shared = DefaultHasher::new();
        let mut branches = BTreeMap::<Vec<u8>, DefaultHasher>::new();
        let mut section: Option<Vec<u8>> = None;
        let mut continued = false;
        for line in text.split_inclusive(|byte| *byte == b'\n') {
            if line.trim_ascii_start().starts_with(b"[") {
                // After a backslash this may be more of a value, or, where a
                // comment ended in it, a section. Only its settings counting
                // as shared is right for both.
                section = (!continued).then(|| branch(line.trim_ascii())).flatten();
            }
            match &section {
                Some(branch) => match branches.get_mut(branch) {
                    Some(settings) => settings.write(line),
                    None => branches.entry(branch.clone()).or_default().write(line),
                },
                None => shared.write(line),
            }
            let line = line.trim_ascii_end();
            let backslashes = line.iter().rev().take_while(|byte| **byte == b'\\').count();
            continued = backslashes % 2 == 1;
        }
        Self {
            branches: branches
                .into_iter()
                .map(|(branch, settings)| (branch, settings.finish()))
                .collect(),
            shared: shared.finish(),
        }
    }
}

/// The branch whose section `header` opens. `None` for any other section, and
/// for a header written in a way Git itself does not write: its settings then
/// count as shared, which only costs a wider read.
fn branch(header: &[u8]) -> Option<Vec<u8>> {
    let quoted = header.strip_prefix(b"[branch \"")?.strip_suffix(b"\"]")?;
    let mut name = Vec::with_capacity(quoted.len());
    let mut bytes = quoted.iter();
    while let Some(&byte) = bytes.next() {
        name.push(match byte {
            b'\\' => *bytes.next()?,
            b'"' => return None,
            byte => byte,
        });
    }
    Some(name)
}

/// The branch checked out in the worktree administered in `git_dir`: empty
/// when its head is detached, `None` when that cannot be told from `HEAD`.
pub(super) fn checked_out(git_dir: &Path) -> Option<Vec<u8>> {
    let head = std::fs::read(git_dir.join("HEAD")).ok()?;
    let head = head.trim_ascii();
    match head.strip_prefix(b"ref:") {
        Some(name) => match name.trim_ascii().strip_prefix(b"refs/heads/") {
            // A reftable repository leaves a placeholder here.
            Some(b".invalid") | None => None,
            Some(branch) => Some(branch.to_vec()),
        },
        None => Some(Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = "[core]\n\tfileMode = true\n[branch \"a\"]\n\tremote = origin\n\
        [branch \"b \\\"q\\\"\"]\n\tremote = origin\n[remote \"origin\"]\n\turl = one\n";

    fn moved(before: &str, now: &str) -> Moved {
        Settings::parse(now.as_bytes()).since(&Settings::parse(before.as_bytes()))
    }

    fn branches(names: &[&str]) -> Moved {
        Moved::Branches(names.iter().map(|name| name.as_bytes().to_vec()).collect())
    }

    #[test]
    fn a_branchs_settings_are_told_from_shared_ones() {
        assert_eq!(moved(CONFIG, CONFIG), branches(&[]));
        let added = format!("{CONFIG}[branch \"c\"]\n\tremote = origin\n");
        assert_eq!(moved(CONFIG, &added), branches(&["c"]));
        assert_eq!(moved(&added, CONFIG), branches(&["c"]));
        // The first section to say something else, and a quoted name.
        let changed = CONFIG.replacen("remote = origin", "remote = fork", 2);
        assert_eq!(moved(CONFIG, &changed), branches(&["a", "b \"q\""]));
        for (from, to) in [
            ("fileMode = true", "fileMode = false"),
            ("url = one", "url = two"),
        ] {
            assert_eq!(moved(CONFIG, &CONFIG.replace(from, to)), Moved::Shared);
        }
    }

    #[test]
    fn unusual_configuration_counts_as_shared() {
        for unusual in [
            "[branch \"c\"] remote = origin\n",
            "[branch.c]\n\tremote = origin\n",
            "[branch]\n\tautoSetupMerge = always\n",
            "[Branch \"c\"]\n\tremote = origin\n",
        ] {
            assert_eq!(moved(CONFIG, &format!("{CONFIG}{unusual}")), Moved::Shared);
        }
        // The bracket is part of the alias, so what follows it is too.
        let alias = "[alias]\n\tx = \"!a \\\n[branch \\\"c\\\"]\"\n\ty = one\n";
        assert_eq!(
            moved(alias, &alias.replace("y = one", "y = two")),
            Moved::Shared
        );
    }

    #[test]
    fn a_section_after_a_comment_ending_in_a_backslash_is_its_own() {
        let config = "[branch \"a\"]\n\t# note \\\n[core]\n\tfileMode = true\n";
        assert_eq!(
            moved(config, &config.replace("true", "false")),
            Moved::Shared
        );
    }

    #[test]
    fn the_first_look_and_an_unreadable_file_count_as_shared() {
        let root = tempfile::tempdir().unwrap();
        let mut known = BTreeMap::new();
        let project = ProjectId::new();
        let mut look = || Settings::moved(root.path(), known.entry(project));
        assert_eq!(look(), Moved::Shared);
        std::fs::write(root.path().join("config"), CONFIG).unwrap();
        assert_eq!(look(), Moved::Shared);
        assert_eq!(look(), branches(&[]));
        std::fs::remove_file(root.path().join("config")).unwrap();
        assert_eq!(look(), Moved::Shared);
        std::fs::write(root.path().join("config"), CONFIG).unwrap();
        assert_eq!(look(), Moved::Shared);
    }

    #[test]
    fn a_record_replaces_an_earlier_one_and_needs_a_readable_file() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let mut known = BTreeMap::new();
        let project = ProjectId::new();
        std::fs::write(&config, CONFIG).unwrap();
        Settings::record(root.path(), &mut known, project);

        // The settings move while nothing watches them, and back afterwards.
        std::fs::write(&config, CONFIG.replace("url = one", "url = two")).unwrap();
        Settings::record(root.path(), &mut known, project);
        std::fs::write(&config, CONFIG).unwrap();
        assert_eq!(
            Settings::moved(root.path(), known.entry(project)),
            Moved::Shared
        );

        std::fs::remove_file(&config).unwrap();
        Settings::record(root.path(), &mut known, project);
        assert!(known.is_empty());
    }

    #[test]
    fn a_head_names_its_branch() {
        let root = tempfile::tempdir().unwrap();
        for (head, branch) in [
            ("ref: refs/heads/fix/a\n", Some("fix/a")),
            ("0123456789abcdef0123456789abcdef01234567\n", Some("")),
            ("ref: refs/heads/.invalid\n", None),
        ] {
            std::fs::write(root.path().join("HEAD"), head).unwrap();
            assert_eq!(
                checked_out(root.path()),
                branch.map(|name| name.as_bytes().to_vec())
            );
        }
        std::fs::remove_file(root.path().join("HEAD")).unwrap();
        assert_eq!(checked_out(root.path()), None);
    }
}

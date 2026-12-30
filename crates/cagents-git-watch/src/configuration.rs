//! Which part of a repository's shared configuration a write changed.
//!
//! Git keeps every branch's upstream in the one file all worktrees share, and
//! rewrites it for each branch that is created or pushed with one. With many
//! worktrees that is constant, while the settings that bear on all of them
//! hardly ever change.
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque, btree_map::Entry},
    ffi::OsStr,
    hash::{DefaultHasher, Hasher},
    io,
    os::unix::ffi::OsStrExt,
    path::Path,
    sync::{Arc, Mutex, PoisonError},
};

use cagents::model::ProjectId;

use super::FileIdentity;

/// What a repository's configuration held: a hash of each branch's settings,
/// and one of everything else.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Settings {
    branches: BTreeMap<Vec<u8>, u64>,
    shared: u64,
    /// Whether the file says all there is to know: each line has a form Git
    /// accepts, no branch's settings count as shared, and it includes no other
    /// file.
    complete: bool,
}

/// The versions of configuration files parsed last. All worktrees share the
/// file, so each version is parsed once and not once for each of them.
struct Parsed(Mutex<VecDeque<(FileIdentity, Arc<Settings>)>>);

impl Parsed {
    /// One for each repository scanned at the same time, with a few to spare.
    /// One more only costs parsing again.
    const KEPT: usize = 8;

    const fn new() -> Self {
        Self(Mutex::new(VecDeque::new()))
    }

    fn at(&self, path: &Path, identity: FileIdentity) -> Option<Arc<Settings>> {
        let known = || self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let parsed = known()
            .iter()
            .find(|(version, _)| *version == identity)
            .map(|(_, settings)| settings.clone());
        let settings = match &parsed {
            Some(settings) => settings.clone(),
            None => Arc::new(Settings::parse(&std::fs::read(path).ok()?)),
        };
        // A write since `identity` was taken may be what was read.
        if FileIdentity::of(path) != Some(identity) {
            return None;
        }
        if parsed.is_none() {
            let mut known = known();
            known.truncate(Self::KEPT - 1);
            known.push_front((identity, settings.clone()));
        }
        Some(settings)
    }
}

/// The settings that can change what status says in a checkout of one branch:
/// those all worktrees share, and that branch's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Bearing {
    shared: u64,
    branch: Option<u64>,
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

    /// What the configuration at `path` holds, where it is still the version
    /// `identity` names.
    pub fn at(path: &Path, identity: FileIdentity) -> Option<Arc<Self>> {
        static PARSED: Parsed = Parsed::new();
        PARSED.at(path, identity)
    }

    /// Whether the file says all there is to know about the settings it holds.
    pub fn complete(&self) -> bool {
        self.complete
    }

    /// The settings that bear on a checkout of `branch`, empty for a detached
    /// head.
    pub fn bearing(&self, branch: &[u8]) -> Bearing {
        Bearing {
            shared: self.shared,
            branch: self.branches.get(branch).copied(),
        }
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
        Moved::Branches(
            self.branches
                .keys()
                .chain(before.branches.keys())
                .filter(|branch| self.bearing(branch) != before.bearing(branch))
                .cloned()
                .collect(),
        )
    }

    pub(super) fn parse(text: &[u8]) -> Self {
        let mut shared = DefaultHasher::new();
        let mut branches = BTreeMap::<Vec<u8>, DefaultHasher>::new();
        let mut section: Option<Vec<u8>> = None;
        let mut continued = false;
        // Git ends each line it writes, so a file that stops short of that may
        // still be being written.
        let mut complete = text.is_empty() || text.ends_with(b"\n");
        let mut headed = false;
        for line in text.split_inclusive(|byte| *byte == b'\n') {
            let header = line.trim_ascii_start().starts_with(b"[");
            headed |= header;
            complete &= match line.trim_ascii() {
                [] | [b'#' | b';', ..] => true,
                line if header => includes_nothing(line),
                line => headed && is_setting(line),
            };
            if header {
                // After a backslash this may be more of a value, or, where a
                // comment ended in it, a section. Only its settings counting
                // as shared is right for both.
                section = (!continued).then(|| branch(line.trim_ascii())).flatten();
                // The last section to name a setting decides its value. Which
                // one that is can change with neither hash, where the settings
                // of one branch are divided between them.
                complete &= section.is_some() || !belongs_to_a_branch(line.trim_ascii());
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
            complete,
        }
    }
}

/// Whether `header` opens a section, in a form Git accepts, that does not bring
/// in another file. One that shares its line with a setting is not looked into.
fn includes_nothing(header: &[u8]) -> bool {
    let Some(header) = header
        .strip_prefix(b"[")
        .and_then(|header| header.strip_suffix(b"]"))
    else {
        return false;
    };
    let end = header
        .iter()
        .position(|byte| !(byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.')))
        .unwrap_or(header.len());
    let (name, subsection) = header.split_at(end);
    let includes = name
        .get(..7)
        .is_some_and(|name| name.eq_ignore_ascii_case(b"include"));
    !name.is_empty()
        && !includes
        && (subsection.is_empty() || {
            let quoted = subsection.trim_ascii_start();
            quoted.len() < subsection.len()
                && quoted
                    .strip_prefix(b"\"")
                    .and_then(|name| name.strip_suffix(b"\""))
                    .is_some_and(|name| unescape(name).is_some())
        })
}

/// Whether `header` opens the section of a branch, in any of the ways to write
/// one.
fn belongs_to_a_branch(header: &[u8]) -> bool {
    header
        .strip_prefix(b"[")
        .and_then(|header| header.split_at_checked(6))
        .is_some_and(|(name, rest)| {
            name.eq_ignore_ascii_case(b"branch")
                && rest
                    .first()
                    .is_some_and(|byte| *byte == b'.' || byte.is_ascii_whitespace())
        })
}

/// Whether `line` is a whole setting, in a form Git accepts. A value that goes
/// on in the next line is not looked into.
fn is_setting(line: &[u8]) -> bool {
    let end = line
        .iter()
        .position(|byte| !(byte.is_ascii_alphanumeric() || *byte == b'-'))
        .unwrap_or(line.len());
    let (name, value) = line.split_at(end);
    name.first().is_some_and(u8::is_ascii_alphabetic)
        && match value.trim_ascii_start() {
            [] => true,
            [b'=', value @ ..] => is_value(value),
            _ => false,
        }
}

/// Whether `value` closes the quotes it opens and escapes only what Git lets it.
fn is_value(value: &[u8]) -> bool {
    let mut quoted = false;
    let mut bytes = value.iter();
    while let Some(byte) = bytes.next() {
        match byte {
            b'"' => quoted = !quoted,
            b'#' | b';' if !quoted => return true,
            b'\\' if !matches!(bytes.next(), Some(b'"' | b'\\' | b'n' | b't' | b'b')) => {
                return false;
            }
            _ => {}
        }
    }
    !quoted
}

/// The branch whose section `header` opens. `None` for any other section, and
/// for a header written in a way Git itself does not write: its settings then
/// count as shared, which only costs a wider read.
fn branch(header: &[u8]) -> Option<Vec<u8>> {
    unescape(header.strip_prefix(b"[branch \"")?.strip_suffix(b"\"]")?)
}

/// The subsection written as `quoted` between its quotes.
fn unescape(quoted: &[u8]) -> Option<Vec<u8>> {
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

/// The branch whose settings Git uses in the worktree administered in
/// `git_dir`: empty when its head is detached, `None` when that cannot be told
/// from `HEAD`.
pub(super) fn checked_out(git_dir: &Path, common_dir: &Path) -> Option<Vec<u8>> {
    let head = read_ref(&git_dir.join("HEAD")).ok()?;
    let Some(name) = head.strip_prefix(b"ref:") else {
        return Some(Vec::new());
    };
    let branch = match name.trim_ascii().strip_prefix(b"refs/heads/") {
        // A reftable repository leaves a placeholder here.
        Some(b".invalid") | None => return None,
        Some(branch) => branch,
    };
    // Git goes by the settings of the branch at the end of the chain, where
    // this one only names another.
    match read_ref(
        &common_dir
            .join("refs/heads")
            .join(OsStr::from_bytes(branch)),
    ) {
        Ok(target) => (!target.starts_with(b"ref:")).then(|| branch.to_vec()),
        // Packed or not yet born; a ref that names another is never packed.
        Err(error) if error.kind() == io::ErrorKind::NotFound => Some(branch.to_vec()),
        Err(_) => None,
    }
}

/// What the ref at `path` holds. A symbolic link names another ref, as `ref:`
/// does, and reading through it would lose the name.
fn read_ref(path: &Path) -> io::Result<Vec<u8>> {
    if std::fs::symlink_metadata(path)?.is_symlink() {
        return Err(io::Error::other("the ref is a symbolic link"));
    }
    Ok(std::fs::read(path)?.trim_ascii().to_vec())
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
                checked_out(root.path(), root.path()),
                branch.map(|name| name.as_bytes().to_vec())
            );
        }
        std::fs::remove_file(root.path().join("HEAD")).unwrap();
        assert_eq!(checked_out(root.path(), root.path()), None);
    }

    #[test]
    fn a_branch_that_names_another_is_not_taken_for_its_own() {
        let root = tempfile::tempdir().unwrap();
        let heads = root.path().join("refs/heads");
        std::fs::create_dir_all(&heads).unwrap();
        std::fs::write(root.path().join("HEAD"), "ref: refs/heads/alias\n").unwrap();
        let alias = heads.join("alias");
        let id = "0123456789abcdef0123456789abcdef01234567\n";
        std::fs::write(heads.join("main"), id).unwrap();
        std::fs::write(&alias, id).unwrap();
        let branch = || checked_out(root.path(), root.path());
        assert_eq!(branch().as_deref(), Some(&b"alias"[..]));
        std::fs::write(&alias, "ref: refs/heads/main\n").unwrap();
        assert_eq!(branch(), None);
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink("main", &alias).unwrap();
        assert_eq!(branch(), None);
        std::fs::remove_file(root.path().join("HEAD")).unwrap();
        std::os::unix::fs::symlink("refs/heads/main", root.path().join("HEAD")).unwrap();
        assert_eq!(branch(), None);
    }

    #[test]
    fn only_a_file_git_would_accept_and_that_includes_no_other_is_complete() {
        for text in [
            "",
            CONFIG,
            "# note\n\n[core] \n\tbare\n\teditor = \"a;b\" ; \"note\n[a.b-c \"x \\\" y\"]\n\tk=\\\\\n",
            "[core]\r\n\tbare = false\r\n",
            "[branch]\n\tautoSetupMerge = always\n[branches \"a\"]\n",
        ] {
            assert!(Settings::parse(text.as_bytes()).complete, "{text}");
        }
        for text in [
            "[include]\n\tpath = other\n",
            "[includeIf \"onbranch:a\"]\n\tpath = other\n",
            "[INCLUDE]\n\tpath = other\n",
            // Settings of a branch that count as shared.
            "[branch.a]\n\tremote = origin\n",
            "[Branch \"a\"]\n\tremote = origin\n",
            "[core]\n\t# note \\\n[branch \"a\"]\n\tremote = origin\n",
            // Cut short, or being written.
            "[core]\n\tbare = fal",
            "[core]\n\teditor = \"a\n",
            "[core]\n\teditor = a\\\n",
            "[bra\n",
            "[branch \"a]\n",
            "[branch \"]\n",
            "[branch\"a\"]\n",
            // Nothing Git accepts, or not looked into.
            "bare = false\n",
            "[core]\n\t= x\n",
            "[core]\n\tbare false\n",
            "[core]\n\teditor = \\x\n",
            "[core] bare = false\n",
            "\u{feff}[core]\n",
        ] {
            assert!(!Settings::parse(text.as_bytes()).complete, "{text}");
        }
    }

    #[test]
    fn a_version_is_parsed_once_and_never_taken_for_another() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        std::fs::write(&config, CONFIG).unwrap();
        let first = FileIdentity::of(&config).unwrap();
        // Other tests share the one `Settings::at` uses.
        let parsed = Parsed::new();
        let settings = parsed.at(&config, first).unwrap();
        assert!(Arc::ptr_eq(&settings, &parsed.at(&config, first).unwrap()));
        let lock = root.path().join("config.lock");
        std::fs::write(&lock, format!("{CONFIG}[core]\n\tbare = true\n")).unwrap();
        std::fs::rename(&lock, &config).unwrap();
        assert!(parsed.at(&config, first).is_none());
        let second = FileIdentity::of(&config).unwrap();
        assert_ne!(parsed.at(&config, second).unwrap(), settings);
    }
}

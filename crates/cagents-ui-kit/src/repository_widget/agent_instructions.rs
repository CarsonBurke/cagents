//! What a project tells every agent that works in it: the `AGENTS.md` and
//! `CLAUDE.md` at the top of its main folder. Most agents read the first and
//! Claude Code the second, so a project often keeps its text in one and has
//! the other lead there.
//!
//! The files are read as an editor pane reads them, on this computer or the
//! window's device, and are held to the project's folder the same way.

use super::FileHost;
use crate::{
    editor::{
        self, FileContent, FileIoError, LinkRefusal, LoadedFile, OversizeKind, PdfTone,
        ReadOnlyReason,
    },
    file_watch::{FileWatch, Target},
};
use std::{
    io,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

pub const AGENTS: &str = "AGENTS.md";
pub const CLAUDE: &str = "CLAUDE.md";
/// Where Claude Code also looks for its file.
const CLAUDE_FOLDER: &str = ".claude";

/// How much of a file is shown before the rest is asked for.
const OPENING_LINES: usize = 24;
/// A file that is only a little longer is shown whole.
const OPENING_SLACK: usize = 6;
/// The longest file a page lays out. An editor takes more.
const MAX_SHOWN_BYTES: usize = 128 * 1024;

/// One of the files, by its path in the project, and what it says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstructionFile {
    pub path: PathBuf,
    pub holds: Holds,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Holds {
    Missing,
    /// Nothing but space.
    Empty,
    Text(Text),
    /// It says what the file at `to`, listed beside it, says.
    Follows {
        to: PathBuf,
        how: Follows,
    },
    /// A link out of the project, which isn't followed, and where it leads.
    Outside(PathBuf),
    /// A link that leads nowhere.
    Broken(PathBuf),
    /// Why it can't be shown, as what follows "can't be shown: ".
    Unreadable(String),
}

/// How one file says what another does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Follows {
    /// It is a symbolic link to it.
    Link,
    /// It holds nothing but an import of it.
    Import,
    /// It is a copy of it.
    Copy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Text {
    text: Arc<str>,
    /// Another file of the project that it is a link to.
    pub from: Option<PathBuf>,
}

impl Text {
    /// All of it, if it isn't too long to lay out in a page.
    pub fn whole(&self) -> Option<&str> {
        (self.text.len() <= MAX_SHOWN_BYTES).then_some(&*self.text)
    }

    /// Where it starts, if that is not nearly all of it.
    pub fn opening(&self) -> Option<&str> {
        let mut ends = self.text.match_indices('\n').map(|(at, _)| at);
        let cut = (ends.by_ref().take(OPENING_LINES).last()).unwrap_or(self.text.len());
        let long = ends.take(OPENING_SLACK + 1).count() > OPENING_SLACK;
        let whole = self.whole().is_some();
        if whole && !long {
            return None;
        }
        // Between two paragraphs, where one ends late enough.
        let head = &self.text[..cut];
        let gap = head.rfind("\n\n").filter(|gap| *gap > cut / 2);
        let head = without_last_heading(&head[..gap.unwrap_or(cut)]);
        // A few lines can still be endless.
        let end = head.floor_char_boundary(MAX_SHOWN_BYTES / 8);
        Some(&head[..end])
    }

    pub fn lines(&self) -> usize {
        self.text.lines().count()
    }
}

/// `text` without the headings it ends on, whose sections would look empty.
fn without_last_heading(text: &str) -> &str {
    let mut kept = text.trim_end();
    while let Some((before, last)) = kept.rsplit_once('\n')
        && last.trim_start_matches('#').starts_with(' ')
        && last.starts_with('#')
    {
        kept = before.trim_end();
    }
    kept
}

/// Reads the files of the project whose main folder is `root`. Blocks.
///
/// # Errors
///
/// The folder couldn't be read, which says nothing of the files.
pub fn read(host: &FileHost, root: &Path) -> Result<Vec<InstructionFile>, String> {
    look(host, root).map(|found| found.files)
}

/// What a read found.
struct Found {
    files: Vec<InstructionFile>,
    /// The other files of the project that they are links to.
    links: Vec<PathBuf>,
}

fn look(host: &FileHost, root: &Path) -> Result<Found, String> {
    let nested = Path::new(CLAUDE_FOLDER).join(CLAUDE);
    // A device says that a file is missing in words alone, so what there is
    // comes from its folders.
    let listed = match host {
        FileHost::Local => {
            std::fs::read_dir(root).map_err(|error| error.to_string())?;
            None
        }
        FileHost::Device(_) => {
            let mut names = host.list_directory(root, Path::new(""))?;
            if names
                .iter()
                .any(|file| file.directory && file.path == Path::new(CLAUDE_FOLDER))
            {
                names.extend(host.list_directory(root, Path::new(CLAUDE_FOLDER))?);
            }
            Some(names)
        }
    };
    let mut links = Vec::new();
    let mut hold = |path: &Path| {
        if listed
            .as_ref()
            .is_some_and(|names| !names.iter().any(|file| file.path == path))
        {
            return Ok(Holds::Missing);
        }
        match host.read(root, path, PdfTone::Original, None, None) {
            Ok(read) => match read.into_parts().1 {
                Ok(file) => {
                    if file.source != path {
                        links.push(file.source.clone());
                    }
                    Ok(holds(path, file))
                }
                Err(FileIoError::Missing(_)) => Ok(Holds::Missing),
                Err(error) => Ok(Holds::Unreadable(error.to_string())),
            },
            Err(FileIoError::Missing(_)) => Ok(Holds::Missing),
            Err(FileIoError::DeviceLost(error)) => Err(error),
            Err(error) => Ok(Holds::Unreadable(error.to_string())),
        }
    };
    let mut files = Vec::new();
    for path in [PathBuf::from(AGENTS), PathBuf::from(CLAUDE), nested] {
        let holds = hold(&path)?;
        files.push(InstructionFile { path, holds });
    }
    // Either place will do for Claude Code, so the one that isn't used is
    // not missed.
    if files[2].holds == Holds::Missing {
        files.pop();
    } else if files[1].holds == Holds::Missing {
        files.remove(1);
    }
    say_once(&mut files);
    Ok(Found { files, links })
}

/// What the `file` read for `path` says, without regard to the others.
fn holds(path: &Path, file: LoadedFile) -> Holds {
    match file.content {
        FileContent::Editable { text, .. } if text.trim().is_empty() => Holds::Empty,
        FileContent::Editable { text, .. } => Holds::Text(Text {
            text: text.into(),
            from: (file.source != path).then_some(file.source),
        }),
        FileContent::ReadOnly(ReadOnlyReason::Symlink { target, refusal }) => match refusal {
            LinkRefusal::LeavesWorktree => Holds::Outside(target),
            LinkRefusal::Dangling | LinkRefusal::TooManyLinks => Holds::Broken(target),
        },
        FileContent::ReadOnly(ReadOnlyReason::Oversize {
            bytes,
            kind: OversizeKind::Editable,
            ..
        }) => Holds::Unreadable(format!("it is {} MB", bytes.div_ceil(1024 * 1024))),
        FileContent::ReadOnly(ReadOnlyReason::NotRegularFile) => {
            Holds::Unreadable("it isn’t a file".into())
        }
        _ => Holds::Unreadable("it isn’t text".into()),
    }
}

/// Has each file that only repeats another say so, as long as the other still
/// says something itself.
fn say_once(files: &mut [InstructionFile]) {
    for at in 0..files.len() {
        let Holds::Text(text) = &files[at].holds else {
            continue;
        };
        let imported = imports(&files[at].path, &text.text);
        let found = files.iter().enumerate().find_map(|(other, file)| {
            if other == at {
                return None;
            }
            let how = if text.from.as_ref() == Some(&file.path) {
                Follows::Link
            } else if imported.as_ref() == Some(&file.path) {
                Follows::Import
            } else if other < at
                && matches!(&file.holds, Holds::Text(held) if held.text == text.text)
            {
                Follows::Copy
            } else {
                return None;
            };
            let says = matches!(
                file.holds,
                Holds::Text(_) | Holds::Empty | Holds::Outside(_) | Holds::Unreadable(_)
            );
            says.then(|| Holds::Follows {
                to: file.path.clone(),
                how,
            })
        });
        if let Some(holds) = found {
            files[at].holds = holds;
        }
    }
}

/// The file that `text`, held by the file at `path`, imports, if that is all
/// it does.
fn imports(path: &Path, text: &str) -> Option<PathBuf> {
    let import = text.trim().strip_prefix('@')?;
    if import.contains(char::is_whitespace) {
        return None;
    }
    let mut found = path.parent()?.to_path_buf();
    for part in Path::new(import).components() {
        match part {
            Component::Normal(name) => found.push(name),
            Component::CurDir => {}
            Component::ParentDir if found.pop() => {}
            _ => return None,
        }
    }
    Some(found)
}

/// What adding a file made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Added {
    /// An empty file, to be written in.
    Empty,
    /// One that says what the project's other file says.
    Following,
}

/// Adds the missing [`AGENTS`] or [`CLAUDE`] file to the project on this
/// computer whose main folder is `root`. Where the project has the other, the
/// new one leads there, so that the two never come to differ. Whatever is at
/// `name` by now stays. Blocks.
pub fn add(root: &Path, name: &str) -> Result<Added, String> {
    let files = read(&FileHost::Local, root)?;
    let says = |file: &&InstructionFile| {
        file.path != Path::new(name)
            && matches!(
                file.holds,
                Holds::Text(_) | Holds::Empty | Holds::Outside(_)
            )
    };
    let to = Path::new(name);
    let other = files.iter().find(says).and_then(|file| {
        let Holds::Text(text) = &file.holds else {
            return Some(file.path.clone());
        };
        // One that already imports the new file is the one that leads.
        let leads = (text.text.split_whitespace())
            .any(|word| imports(&file.path, word).as_deref() == Some(to));
        if leads {
            return None;
        }
        // No other agent reads an import, so the new file leads to its text.
        Some(
            imports(&file.path, &text.text)
                .filter(|imported| name == AGENTS && root.join(imported).is_file())
                .unwrap_or_else(|| file.path.clone()),
        )
    });
    match other {
        // Claude Code imports a file by its name; no other agent does.
        Some(other) if name == CLAUDE => {
            let import = format!("@{}\n", other.display());
            editor::create_file_holding(root, to, import.as_bytes())
                .map_err(|error| error.to_string())?;
            Ok(Added::Following)
        }
        Some(other) => {
            let _protection =
                crate::worktree_cleanup::protect(root).map_err(|error| error.to_string())?;
            // Never replaces what is there.
            std::os::unix::fs::symlink(other, root.join(to)).map_err(|error| {
                if error.kind() == io::ErrorKind::AlreadyExists {
                    format!("{name} already exists")
                } else {
                    error.to_string()
                }
            })?;
            Ok(Added::Following)
        }
        None => {
            editor::create_file(root, to).map_err(|error| error.to_string())?;
            Ok(Added::Empty)
        }
    }
}

/// Reports when the files [`read`] looks for under `root` come, go or change,
/// if `host` can. [`read_watched`] starts it.
pub fn watch(host: &FileHost) -> Option<FileWatch> {
    host.watch()
}

/// [`read`], with `watch` following the files from before they are read, and
/// those they are links to. `followed` is which of the latter it followed
/// already, if it followed any file, and then those it does. Blocks.
///
/// # Errors
///
/// As [`read`] has them.
pub fn read_watched(
    host: &FileHost,
    root: &Path,
    watch: &FileWatch,
    followed: &mut Option<Vec<PathBuf>>,
) -> Result<Vec<InstructionFile>, String> {
    if followed.is_none() {
        arm(watch, root, &[]);
        *followed = Some(Vec::new());
    }
    let mut found = look(host, root)?;
    if followed.as_ref() != Some(&found.links) {
        arm(watch, root, &found.links);
        // One of them may have changed before it was followed.
        *followed = Some(std::mem::take(&mut found.links));
        found = look(host, root)?;
    }
    Ok(found.files)
}

fn arm(watch: &FileWatch, root: &Path, links: &[PathBuf]) {
    let claude = root.join(CLAUDE_FOLDER);
    let mut targets = vec![
        Target::File(root.join(AGENTS)),
        Target::File(root.join(CLAUDE)),
        Target::File(claude.join(CLAUDE)),
    ];
    targets.extend(links.iter().map(|link| Target::File(root.join(link))));
    watch.arm(targets);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    fn read_here(root: &Path) -> Vec<(String, Holds)> {
        read(&FileHost::Local, root)
            .unwrap()
            .into_iter()
            .map(|file| (file.path.display().to_string(), file.holds))
            .collect()
    }

    fn text(text: &str) -> Holds {
        Holds::Text(Text {
            text: text.into(),
            from: None,
        })
    }

    fn follows(to: &str, how: Follows) -> Holds {
        Holds::Follows { to: to.into(), how }
    }

    #[test]
    fn a_project_without_either_lacks_both() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            read_here(root.path()),
            [
                (AGENTS.into(), Holds::Missing),
                (CLAUDE.into(), Holds::Missing)
            ]
        );
        assert!(read(&FileHost::Local, &root.path().join("gone")).is_err());
    }

    #[test]
    fn a_file_that_only_leads_to_the_other_says_so() {
        for (content, how) in [
            (Some("@AGENTS.md\n"), Follows::Import),
            (Some("\n@./AGENTS.md\n\n"), Follows::Import),
            (Some("# Rules\n"), Follows::Copy),
            (None, Follows::Link),
        ] {
            let root = tempfile::tempdir().unwrap();
            fs::write(root.path().join(AGENTS), "# Rules\n").unwrap();
            match content {
                Some(content) => fs::write(root.path().join(CLAUDE), content).unwrap(),
                None => symlink(AGENTS, root.path().join(CLAUDE)).unwrap(),
            }
            assert_eq!(
                read_here(root.path()),
                [
                    (AGENTS.into(), text("# Rules\n")),
                    (CLAUDE.into(), follows(AGENTS, how))
                ]
            );
        }
    }

    #[test]
    fn the_first_may_lead_to_the_second() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join(CLAUDE), "Use tabs.\n").unwrap();
        symlink(CLAUDE, root.path().join(AGENTS)).unwrap();
        assert_eq!(
            read_here(root.path()),
            [
                (AGENTS.into(), follows(CLAUDE, Follows::Link)),
                (CLAUDE.into(), text("Use tabs.\n"))
            ]
        );
    }

    #[test]
    fn what_a_file_adds_to_its_import_is_shown() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join(AGENTS), "Rules\n").unwrap();
        fs::write(root.path().join(CLAUDE), "@AGENTS.md\nAnd be brief.\n").unwrap();
        assert_eq!(
            read_here(root.path())[1].1,
            text("@AGENTS.md\nAnd be brief.\n")
        );
    }

    /// Of two that lead to each other, one still shows what it holds.
    #[test]
    fn two_that_lead_to_each_other_are_not_both_hidden() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join(CLAUDE), "@AGENTS.md\n").unwrap();
        symlink(CLAUDE, root.path().join(AGENTS)).unwrap();
        assert_eq!(
            read_here(root.path()),
            [
                (AGENTS.into(), follows(CLAUDE, Follows::Link)),
                (CLAUDE.into(), text("@AGENTS.md\n"))
            ]
        );
    }

    #[test]
    fn claudes_folder_stands_in_for_its_file() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join(AGENTS), "Rules\n").unwrap();
        fs::create_dir(root.path().join(".claude")).unwrap();
        fs::write(root.path().join(".claude/CLAUDE.md"), "@../AGENTS.md\n").unwrap();
        assert_eq!(
            read_here(root.path()),
            [
                (AGENTS.into(), text("Rules\n")),
                (".claude/CLAUDE.md".into(), follows(AGENTS, Follows::Import))
            ]
        );
    }

    #[test]
    fn links_out_of_the_project_and_to_nowhere_show_where_they_lead() {
        let outside = tempfile::tempdir().unwrap();
        let shared = outside.path().join("shared.md");
        fs::write(&shared, "Not the project’s.\n").unwrap();
        let root = tempfile::tempdir().unwrap();
        symlink(&shared, root.path().join(AGENTS)).unwrap();
        symlink("docs/gone.md", root.path().join(CLAUDE)).unwrap();
        assert_eq!(
            read_here(root.path()),
            [
                (AGENTS.into(), Holds::Outside(shared)),
                (CLAUDE.into(), Holds::Broken("docs/gone.md".into()))
            ]
        );
    }

    #[test]
    fn a_link_within_the_project_is_followed_and_named() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("docs")).unwrap();
        fs::write(root.path().join("docs/agents.md"), "Rules\n").unwrap();
        symlink("docs/agents.md", root.path().join(AGENTS)).unwrap();
        let Holds::Text(text) = &read_here(root.path())[0].1 else {
            panic!("a link inside the project is followed");
        };
        assert_eq!(text.whole(), Some("Rules\n"));
        assert_eq!(text.from.as_deref(), Some(Path::new("docs/agents.md")));
    }

    #[test]
    fn what_is_no_text_says_why() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join(AGENTS)).unwrap();
        fs::write(root.path().join(CLAUDE), b"\0\0").unwrap();
        for (_, holds) in read_here(root.path()) {
            assert!(matches!(holds, Holds::Unreadable(_)), "{holds:?}");
        }
        fs::write(root.path().join(CLAUDE), " \n").unwrap();
        assert_eq!(read_here(root.path())[1].1, Holds::Empty);
    }

    #[test]
    fn a_long_file_shows_where_it_starts() {
        let of = |text: String| Text {
            text: text.into(),
            from: None,
        };
        let short = of("line\n".repeat(OPENING_LINES + OPENING_SLACK));
        assert_eq!(short.opening(), None);
        let long = of("line\n".repeat(200));
        let opening = long.opening().unwrap();
        assert_eq!(opening.lines().count(), OPENING_LINES);
        assert!(long.whole().is_some());
        assert_eq!(long.lines(), 200);

        // It stops between paragraphs rather than within one.
        let paragraphs = of(format!("{}\n{}", "a\n".repeat(20), "b\n".repeat(60)));
        assert_eq!(paragraphs.opening(), Some("a\n".repeat(20).trim_end()));
        // Nor on a heading, under which there would seem to be nothing.
        let headed = of(format!(
            "{}\n## Layout\n\n### Code\n\n{}",
            "#a\n".repeat(18),
            "b\n".repeat(60)
        ));
        assert_eq!(headed.opening(), Some("#a\n".repeat(18).trim_end()));
        assert_eq!(without_last_heading("# Notes\n\n## Layout\n"), "# Notes");

        let endless = of(format!("{}\nend\n", "é".repeat(MAX_SHOWN_BYTES)));
        assert_eq!(endless.whole(), None);
        assert!(endless.opening().unwrap().len() <= MAX_SHOWN_BYTES / 8);
    }

    #[test]
    fn an_added_file_leads_to_the_one_there_is() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        assert_eq!(add(root, AGENTS), Ok(Added::Empty));
        assert_eq!(fs::read(root.join(AGENTS)).unwrap(), b"");
        // Before anything is written in it, too.
        assert_eq!(add(root, CLAUDE), Ok(Added::Following));
        assert_eq!(
            fs::read_to_string(root.join(CLAUDE)).unwrap(),
            "@AGENTS.md\n"
        );

        fs::remove_file(root.join(AGENTS)).unwrap();
        fs::write(root.join(CLAUDE), "Use tabs.\n").unwrap();
        assert_eq!(add(root, AGENTS), Ok(Added::Following));
        assert_eq!(fs::read_link(root.join(AGENTS)).unwrap(), Path::new(CLAUDE));
        assert_eq!(read_here(root)[0].1, follows(CLAUDE, Follows::Link));
    }

    /// What only leads on is no text of its own for another agent to read.
    #[test]
    fn an_added_file_leads_past_an_import() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        fs::write(root.join("RULES.md"), "Use tabs.\n").unwrap();
        fs::write(root.join(CLAUDE), "@RULES.md\n").unwrap();
        assert_eq!(add(root, AGENTS), Ok(Added::Following));
        assert_eq!(
            fs::read_link(root.join(AGENTS)).unwrap(),
            Path::new("RULES.md")
        );

        // The import is of the file that is missing.
        fs::remove_file(root.join(AGENTS)).unwrap();
        fs::write(root.join(CLAUDE), "@AGENTS.md\nAnd be brief.\n").unwrap();
        assert_eq!(add(root, AGENTS), Ok(Added::Empty));
        assert_eq!(fs::read(root.join(AGENTS)).unwrap(), b"");
    }

    #[test]
    fn a_change_to_the_file_a_link_leads_to_is_reported() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        fs::create_dir(root.join("docs")).unwrap();
        fs::write(root.join("docs/rules.md"), "Rules\n").unwrap();
        symlink("docs/rules.md", root.join(AGENTS)).unwrap();
        let watch = FileWatch::here();
        let mut followed = None;
        let files = read_watched(&FileHost::Local, root, &watch, &mut followed).unwrap();
        assert!(matches!(files[0].holds, Holds::Text(_)));
        assert_eq!(followed, Some(vec!["docs/rules.md".into()]));
        let before = watch.revision();
        let changed = watch.receiver();
        fs::write(root.join("docs/rules.md"), "More rules\n").unwrap();
        while watch.revision() == before {
            changed.recv_blocking().unwrap();
        }
    }

    #[test]
    fn adding_never_replaces_what_is_there() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        fs::write(root.join(AGENTS), "Mine\n").unwrap();
        symlink("gone.md", root.join(CLAUDE)).unwrap();
        for name in [AGENTS, CLAUDE] {
            assert!(add(root, name).is_err(), "{name}");
        }
        assert_eq!(fs::read_to_string(root.join(AGENTS)).unwrap(), "Mine\n");
        assert_eq!(
            fs::read_link(root.join(CLAUDE)).unwrap(),
            Path::new("gone.md")
        );
        assert!(!root.join("gone.md").exists());
    }
}

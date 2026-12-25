//! Whether a tool made the build folders that would go with a worktree nobody
//! looks at first. `build`, `coverage`, `dist` and `target` are ordinary words,
//! so a person may keep their own files in an ignored folder by such a name.
use std::{collections::VecDeque, ffi::OsStr, fs, io, path::Path};

use super::analysis;
use crate::{
    repository::{CancellationToken, RepositoryService, default_disposable_ignored_directories},
    worktree_content::Inspection,
};

/// The disposable folders whose name alone doesn't say which tool made them.
const AMBIGUOUS: [&str; 4] = ["build", "coverage", "dist", "target"];
/// How many entries of one folder are read to find out. What a tool leaves is
/// near the top of what it made.
const LIMIT: usize = 10_000;

/// Files that build, packaging and coverage tools write under these names.
const MADE_FILES: [&str; 12] = [
    "CACHEDIR.TAG",
    ".rustc_info.json",
    "CMakeCache.txt",
    "build.ninja",
    "lcov.info",
    "coverage-final.json",
    "coverage-summary.json",
    "clover.xml",
    "cobertura-coverage.xml",
    ".resultset.json",
    ".last_run.json",
    "asset-manifest.json",
];
/// Kinds of files only tools write.
const MADE_KINDS: [&str; 6] = ["class", "o", "obj", "pyc", "whl", "tsbuildinfo"];
/// Kinds of files that people write, and that tools seldom leave at the top
/// of what they make.
const WRITTEN_KINDS: [&str; 57] = [
    "md", "txt", "rst", "adoc", "org", "tex", "doc", "docx", "odt", "rtf", "csv", "tsv", "xls",
    "xlsx", "ods", "ipynb", "sql", "py", "sh", "bash", "zsh", "fish", "ps1", "bat", "rb", "pl",
    "lua", "rs", "go", "java", "kt", "swift", "c", "cc", "cpp", "h", "hpp", "cs", "ts", "tsx",
    "jsx", "vue", "svelte", "toml", "yaml", "yml", "ini", "conf", "env", "pem", "key", "patch",
    "diff", "drawio", "psd", "fig", "sketch",
];
/// Files of those kinds that tools do leave there.
const MADE_ANYWAY: [&str; 4] = [
    "robots.txt",
    "3rdpartylicenses.txt",
    "install_manifest.txt",
    "config.h",
];

/// Why a build folder in the worktree at `path` may hold a person's files. A
/// clone whose own list of disposable folders names it has their word for it.
pub(in crate::host::work) fn handmade(
    path: &Path,
    inspection: &Inspection,
    cancellation: &CancellationToken,
) -> Option<String> {
    let mut folders = inspection
        .ignored
        .iter()
        .filter(|entry| {
            entry.directory
                && Path::new(&entry.path)
                    .file_name()
                    .is_some_and(|name| AMBIGUOUS.iter().any(|ambiguous| name == *ambiguous))
        })
        .map(|entry| entry.path.as_str())
        .peekable();
    folders.peek()?;
    match RepositoryService::system("git").configured_disposable_directories(path, cancellation) {
        Ok(None) => {}
        Ok(Some(_)) => return None,
        Err(error) => {
            return Some(format!(
                "the project's list of disposable folders can't be read: {error}"
            ));
        }
    }
    folders.find_map(|folder| match doubt(&path.join(folder), cancellation) {
        Ok(None) => None,
        Ok(Some(Doubt::Written(name))) => {
            Some(format!("{folder}{name} may be somebody's own file"))
        }
        Ok(Some(Doubt::Unknown)) => Some(format!("nothing shows that a tool made {folder}")),
        Err(error) => Some(format!(
            "it can't be told whether a tool made {folder}: {error}"
        )),
    })
}

#[derive(Debug, PartialEq, Eq)]
enum Doubt {
    /// This file at its top looks like a person's.
    Written(String),
    Unknown,
}

/// Why `folder` may not be what a tool made, reading no more of it than it
/// takes to tell. A folder without files loses nothing.
fn doubt(folder: &Path, cancellation: &CancellationToken) -> io::Result<Option<Doubt>> {
    let others = default_disposable_ignored_directories();
    // What a package manager or an interpreter put there says nothing about
    // the folder around it.
    let foreign = |name: &OsStr| {
        others
            .iter()
            .any(|other| name == other.as_str() && !AMBIGUOUS.contains(&other.as_str()))
    };
    let mut made = analysis::ignores_all(folder);
    let mut empty = true;
    let mut left = LIMIT;
    let mut top = true;
    let mut folders = VecDeque::from([folder.to_owned()]);
    while let Some(current) = folders.pop_front() {
        for entry in fs::read_dir(&current)? {
            if cancellation.is_cancelled() {
                return Err(io::Error::other("this was stopped"));
            }
            left = left
                .checked_sub(1)
                .ok_or_else(|| io::Error::other("it holds too many files"))?;
            let entry = entry?;
            let name = entry.file_name();
            if entry.file_type()?.is_dir() {
                made |= name.as_encoded_bytes().starts_with(b"bdist.");
                if !foreign(&name) {
                    folders.push_back(entry.path());
                }
                continue;
            }
            empty = false;
            let name = name.to_string_lossy();
            if is_made(&name) {
                made = true;
            } else if top && is_written(&name) {
                return Ok(Some(Doubt::Written(name.into_owned())));
            }
        }
        if made {
            return Ok(None);
        }
        top = false;
    }
    Ok((!empty).then_some(Doubt::Unknown))
}

/// Whether only a tool names a file so.
fn is_made(name: &str) -> bool {
    if MADE_FILES.contains(&name) {
        return true;
    }
    let Some((stem, kind)) = name.rsplit_once('.') else {
        return false;
    };
    match kind {
        // A source map is named after what it maps, unlike a game's map.
        "map" => stem.contains('.'),
        "ts" | "mts" | "cts" => stem.ends_with(".d"),
        "js" | "mjs" | "css" => stem.rsplit(['-', '.']).next().is_some_and(is_hash),
        _ => MADE_KINDS.contains(&kind),
    }
}

/// Whether `part` of a name is what a bundler makes of a file's content,
/// rather than a word or a date.
fn is_hash(part: &str) -> bool {
    part.len() >= 8
        && part.bytes().all(|byte| byte.is_ascii_alphanumeric())
        && part.bytes().any(|byte| byte.is_ascii_digit())
        && (part.bytes().any(|byte| byte.is_ascii_uppercase())
            || (part.bytes().all(|byte| byte.is_ascii_hexdigit())
                && part.bytes().any(|byte| byte.is_ascii_alphabetic())))
}

/// Whether a file by this `name` is of a kind that people write.
fn is_written(name: &str) -> bool {
    if MADE_ANYWAY.contains(&name) || name.ends_with(".LICENSE.txt") {
        return false;
    }
    name.starts_with(".env")
        || name.rsplit_once('.').is_some_and(|(_, kind)| {
            WRITTEN_KINDS
                .iter()
                .any(|written| kind.eq_ignore_ascii_case(written))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is in doubt about a folder of these `files`.
    fn doubt_of(files: &[&str]) -> Option<Doubt> {
        let directory = tempfile::tempdir().unwrap();
        for file in files {
            let path = directory.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "content\n").unwrap();
        }
        doubt(directory.path(), &CancellationToken::new()).unwrap()
    }

    #[test]
    fn what_tools_make_is_known_by_what_they_leave_in_it() {
        for made in [
            &["CACHEDIR.TAG", "debug/app"] as &[_],
            &["CMakeCache.txt", "config.h", "install_manifest.txt", "app"],
            &["index.html", "assets/index-BX3k9f2a.js"],
            &["index.html", "main.8f3a1b2c.css", "robots.txt"],
            &["index.js", "index.d.ts"],
            &["index.js", "index.js.map"],
            &["app-1.0-py3-none-any.whl", "app-1.0.tar.gz"],
            &["lib/app/main.py", "bdist.linux-x86_64/wheel/x"],
            &["classes/com/acme/App.class"],
            &["index.html", "lcov-report/index.html", "lcov.info"],
        ] {
            assert_eq!(doubt_of(made), None, "{made:?}");
        }
        // Nothing is in it to lose.
        assert_eq!(doubt_of(&[]), None);
    }

    #[test]
    fn files_no_tool_vouches_for_are_in_doubt() {
        for unknown in [
            &["poster.png"] as &[_],
            &["index.html", "app.js"],
            &["world.map"],
            &["chapter-20260101.js", "photo-background.css"],
            &["deep/er/notes.md"],
            // What is installed in it vouches for nothing else.
            &["poster.png", "node_modules/left-pad/index.d.ts"],
        ] {
            assert_eq!(doubt_of(unknown), Some(Doubt::Unknown), "{unknown:?}");
        }
    }

    #[test]
    fn a_written_file_at_the_top_is_in_doubt_beside_what_a_tool_made() {
        for written in ["notes.md", "deploy.SH", ".env", ".env.local", "main.ts"] {
            assert_eq!(
                doubt_of(&["CACHEDIR.TAG", "app.o", written]),
                Some(Doubt::Written(written.to_owned()))
            );
        }
    }

    #[test]
    fn a_folder_that_ignores_itself_was_made_by_a_tool() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("output"), "").unwrap();
        fs::write(directory.path().join(".gitignore"), "*\n").unwrap();
        let cancellation = CancellationToken::new();
        assert_eq!(doubt(directory.path(), &cancellation).unwrap(), None);
        cancellation.cancel();
        assert!(doubt(directory.path(), &cancellation).is_err());
    }

    #[test]
    fn a_folder_too_large_to_tell_is_an_error() {
        let directory = tempfile::tempdir().unwrap();
        for file in 0..=LIMIT {
            fs::File::create(directory.path().join(file.to_string())).unwrap();
        }
        assert!(doubt(directory.path(), &CancellationToken::new()).is_err());
    }
}

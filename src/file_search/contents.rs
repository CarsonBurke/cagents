//! Blocking worktree content search for a caller-owned worker.

use std::{
    fs::Metadata,
    io::{self, Read},
    mem::size_of,
    ops::{ControlFlow, Range},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use ignore::gitignore::{Gitignore, GitignoreBuilder};

use crate::{
    fs_safety::{self, ResolveError, Root},
    process::CancellationToken,
    settings::EditorFindOptions as FindOptions,
};
use serde::{Deserialize, Serialize};

const MAX_DEPTH: usize = 32;
const MAX_IGNORE_BYTES: usize = 128 * 1024;
const MAX_IGNORE_LINES: usize = 4096;
const SNIPPET_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Options {
    pub find: FindOptions,
    pub include_ignored: bool,
    pub include_hidden: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Match {
    pub path: PathBuf,
    /// Zero-based editor line and UTF-8 byte range within that line.
    pub line: usize,
    pub range: Range<usize>,
    pub snippet: String,
    /// UTF-8 byte offset of the snippet within the line.
    pub snippet_start: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    /// At least one match was omitted by the count, byte or per-file limit.
    pub truncated: bool,
    /// Files or subtrees skipped due to size, binary data, depth or read failures.
    pub skipped: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Complete(Summary),
    Cancelled,
}

/// Runs on the caller's worker thread. The callback streams matches in walk
/// order and must return promptly. Breaking the callback or cancelling the
/// token stops the walk and releases its descriptors before this call returns.
/// A callback already in flight can finish when cancellation races delivery.
///
/// Paths are relative to the selected local root. Nested ignore files apply
/// to their subtrees, with .ignore taking precedence over .gitignore. Hidden
/// entries are excluded by default unless explicitly unignored. Git metadata,
/// links and special files are excluded. Content must be UTF-8 without NULs.
/// Case-insensitive matching uses the regex engine's Unicode case folding.
pub fn search(
    root: &Path,
    query: &str,
    options: Options,
    cancellation: &CancellationToken,
    publish: impl FnMut(Match) -> ControlFlow<()>,
) -> Result<Outcome, String> {
    search_with_limits(root, query, options, cancellation, publish, Limits::DEFAULT)
}

/// What a search found, for showing at once.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contents {
    /// In path order.
    pub files: Vec<FileMatches>,
    pub summary: Summary,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileMatches {
    /// Relative to the searched folder.
    pub path: PathBuf,
    /// In line order.
    pub matches: Vec<LineMatch>,
}

/// A [`Match`] in a file that is named beside it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineMatch {
    pub line: usize,
    pub range: Range<usize>,
    pub snippet: String,
    pub snippet_start: usize,
}

/// [`search`]es to the end and groups what it finds by file.
pub fn collect(
    root: &Path,
    query: &str,
    options: Options,
    cancellation: &CancellationToken,
) -> Result<Contents, String> {
    // The folder may be a person's own link to where it really is.
    let root = root
        .canonicalize()
        .map_err(|error| format!("Could not search {}: {error}", root.display()))?;
    let mut files: Vec<FileMatches> = Vec::new();
    let mut unnameable = 0;
    let outcome = search(&root, query, options, cancellation, |found| {
        let Match {
            path,
            line,
            range,
            snippet,
            snippet_start,
        } = found;
        // A device's answer is text, and so is every name it can carry.
        if path.to_str().is_none() {
            unnameable += 1;
            return ControlFlow::Continue(());
        }
        let found = LineMatch {
            line,
            range,
            snippet,
            snippet_start,
        };
        // A file's matches come one after another.
        match files.last_mut() {
            Some(file) if file.path == path => file.matches.push(found),
            _ => files.push(FileMatches {
                path,
                matches: vec![found],
            }),
        }
        ControlFlow::Continue(())
    })?;
    let Outcome::Complete(mut summary) = outcome else {
        return Err(super::CANCELLED.into());
    };
    summary.skipped += unnameable;
    files.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(Contents { files, summary })
}

const REGEX_SIZE_LIMIT: usize = 2 * 1024 * 1024;

/// What `query`, a regular expression, matches in the editor and in searches.
pub fn pattern(query: &str, options: FindOptions) -> Result<regex::Regex, String> {
    let expression = if options.whole_word {
        format!(r"\b{{start-half}}(?:{query})\b{{end-half}}")
    } else {
        query.to_owned()
    };
    regex::RegexBuilder::new(&expression)
        .case_insensitive(!options.case_sensitive)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(2 * REGEX_SIZE_LIMIT)
        .build()
        .map_err(|error| {
            let message = error.to_string();
            let line = message
                .lines()
                .last()
                .unwrap_or("Invalid regular expression")
                .trim();
            line.strip_prefix("error: ")
                .unwrap_or(line)
                .chars()
                .take(240)
                .collect()
        })
}

#[derive(Clone, Copy)]
struct Limits {
    matches: usize,
    result_bytes: usize,
    matches_per_file: usize,
    file_bytes: usize,
}

impl Limits {
    const DEFAULT: Self = Self {
        matches: 2_000,
        result_bytes: 1024 * 1024,
        matches_per_file: 200,
        file_bytes: 2 * 1024 * 1024,
    };
}

fn search_with_limits(
    root: &Path,
    query: &str,
    options: Options,
    cancellation: &CancellationToken,
    publish: impl FnMut(Match) -> ControlFlow<()>,
    limits: Limits,
) -> Result<Outcome, String> {
    if cancellation.is_cancelled() {
        return Ok(Outcome::Cancelled);
    }
    if query.is_empty() {
        return Ok(Outcome::Complete(Summary::default()));
    }
    let escaped;
    let expression = if options.find.regex {
        query
    } else {
        escaped = regex::escape(query);
        &escaped
    };
    let pattern = pattern(expression, options.find)?;
    let directory = Root::open(root)
        .map_err(|error| format!("Could not search {}: {error}", root.display()))?;
    let mut search = Search {
        root: &directory,
        options,
        cancellation,
        pattern,
        publish,
        limits,
        rules: Vec::new(),
        bytes: Vec::new(),
        summary: Summary::default(),
        stopped: None,
    };
    let result = search.walk(&directory, &mut PathBuf::new(), 0);
    if cancellation.is_cancelled() || search.stopped == Some(Stop::Cancelled) {
        return Ok(Outcome::Cancelled);
    }
    result?;
    Ok(Outcome::Complete(search.summary))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    Cancelled,
    Limit,
}

struct Search<'a, Publish> {
    root: &'a Root,
    options: Options,
    cancellation: &'a CancellationToken,
    pattern: regex::Regex,
    publish: Publish,
    limits: Limits,
    rules: Vec<IgnoreRules>,
    bytes: Vec<u8>,
    summary: Summary,
    stopped: Option<Stop>,
}

impl<Publish: FnMut(Match) -> ControlFlow<()>> Search<'_, Publish> {
    fn stopped(&self) -> bool {
        self.stopped.is_some() || self.cancellation.is_cancelled()
    }

    fn walk(&mut self, directory: &Root, path: &mut PathBuf, depth: usize) -> Result<(), String> {
        if self.stopped() {
            return Ok(());
        }
        if !self.options.include_ignored {
            self.rules
                .push(IgnoreRules::load(directory, self.cancellation)?);
        }
        let read = fs_safety::any_entry_within(directory, |name| {
            if self.stopped() {
                return true;
            }
            if !name.as_encoded_bytes().eq_ignore_ascii_case(b".git") {
                path.push(name);
                self.visit(directory, path, depth);
                path.pop();
            }
            self.stopped()
        });
        if !self.options.include_ignored {
            self.rules.pop();
        }
        read.map(|_| ()).map_err(|error| error.to_string())
    }

    fn visit(&mut self, directory: &Root, path: &mut PathBuf, depth: usize) {
        let name = Path::new(path.file_name().expect("a child has a name"));
        let Ok(metadata) = fs_safety::metadata_beneath(directory, name) else {
            self.summary.skipped += 1;
            return;
        };
        let is_dir = metadata.is_dir();
        if !(is_dir || metadata.is_file())
            || !self.allows(&directory.path().join(name), is_dir)
            || self.stopped()
        {
            return;
        }
        if is_dir {
            // Each recursive level retains a directory handle and its stream.
            if depth == MAX_DEPTH
                || fs_safety::open_directory_beneath(directory, name)
                    .map_err(|error| error.to_string())
                    .and_then(|child| self.walk(&child, path, depth + 1))
                    .is_err()
            {
                self.summary.skipped += 1;
            }
        } else {
            // Resolve against the search root so a retained directory stream
            // cannot publish files from a subtree moved outside the checkout.
            let mut bytes = std::mem::take(&mut self.bytes);
            if metadata.len() <= self.limits.file_bytes as u64
                && read_regular(
                    self.root,
                    path,
                    Some(&metadata),
                    self.limits.file_bytes,
                    self.cancellation,
                    &mut bytes,
                )
                .is_ok_and(|read| read)
                && !bytes.contains(&0)
                && let Ok(text) = std::str::from_utf8(&bytes)
            {
                self.scan(path, text);
            } else if !self.stopped() {
                self.summary.skipped += 1;
            }
            self.bytes = bytes;
        }
    }

    fn allows(&self, path: &Path, directory: bool) -> bool {
        let matching_rule = self
            .rules
            .iter()
            .rev()
            .map(|rules| rules.ordinary.matched(path, directory))
            .find(|matched| !matched.is_none())
            .or_else(|| {
                self.rules
                    .iter()
                    .rev()
                    .scan(false, |at_root, rules| {
                        if *at_root {
                            return None;
                        }
                        *at_root = rules.git_root;
                        Some(rules.git.matched(path, directory))
                    })
                    .find(|matched| !matched.is_none())
            });
        matching_rule.map_or_else(
            || {
                self.options.include_hidden
                    || !path
                        .file_name()
                        .is_some_and(|name| name.as_encoded_bytes().starts_with(b"."))
            },
            |matched| matched.is_whitelist(),
        )
    }

    fn scan(&mut self, path: &Path, text: &str) {
        let mut file_matches = 0;
        for (line, text) in lines(text).enumerate() {
            if self.stopped() {
                return;
            }
            for matched in self.pattern.find_iter(text) {
                if self.cancellation.is_cancelled() {
                    return;
                }
                if file_matches == self.limits.matches_per_file {
                    self.summary.truncated = true;
                    return;
                }
                let start = text.ceil_char_boundary(matched.start().saturating_sub(80));
                let end = text.floor_char_boundary((start + SNIPPET_BYTES).min(text.len()));
                let cost = size_of::<Match>() + path.as_os_str().len() + end - start;
                if self.limits.matches == 0 || cost > self.limits.result_bytes {
                    self.summary.truncated = true;
                    self.stopped = Some(Stop::Limit);
                    return;
                }
                self.limits.matches -= 1;
                self.limits.result_bytes -= cost;
                file_matches += 1;
                if (self.publish)(Match {
                    path: path.to_owned(),
                    line,
                    range: matched.range(),
                    snippet: text[start..end].to_owned(),
                    snippet_start: start,
                })
                .is_break()
                {
                    self.stopped = Some(Stop::Cancelled);
                    return;
                }
            }
        }
    }
}

/// The lines of `text` as the editor numbers them. Two different line ending
/// characters in a row end one line.
fn lines(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = Some(text);
    std::iter::from_fn(move || {
        let text = rest?;
        let Some(end) = text.find(['\r', '\n']) else {
            rest = None;
            return Some(text);
        };
        let bytes = text.as_bytes();
        let paired = bytes
            .get(end + 1)
            .is_some_and(|next| matches!(next, b'\r' | b'\n') && *next != bytes[end]);
        rest = Some(&text[end + 1 + usize::from(paired)..]);
        Some(&text[..end])
    })
}

struct IgnoreRules {
    ordinary: Gitignore,
    git: Gitignore,
    git_root: bool,
}

impl IgnoreRules {
    fn load(directory: &Root, cancellation: &CancellationToken) -> Result<Self, String> {
        let git_root = fs_safety::metadata_beneath(directory, Path::new(".git"))
            .is_ok_and(|metadata| metadata.is_dir() || metadata.is_file());
        Ok(Self {
            ordinary: Self::matcher(directory, Path::new(".ignore"), cancellation)?,
            git: Self::matcher(directory, Path::new(".gitignore"), cancellation)?,
            git_root,
        })
    }

    fn matcher(
        directory: &Root,
        name: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Gitignore, String> {
        let mut bytes = Vec::new();
        let path = directory.path().join(name);
        let error =
            |detail: &dyn std::fmt::Display| format!("Could not read {}: {detail}", path.display());
        if !read_regular(
            directory,
            name,
            None,
            MAX_IGNORE_BYTES,
            cancellation,
            &mut bytes,
        )
        .map_err(|detail| error(&detail))?
        {
            return Ok(Gitignore::empty());
        }
        let text = std::str::from_utf8(&bytes).map_err(|detail| error(&detail))?;
        let mut builder = GitignoreBuilder::new(directory.path());
        for (index, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
            if cancellation.is_cancelled() {
                return Ok(Gitignore::empty());
            }
            if index == MAX_IGNORE_LINES {
                return Err(error(&"too many ignore rules"));
            }
            // Preserve valid rules when an individual pattern is malformed.
            let _ = builder.add_line(None, line);
        }
        builder.build().map_err(|detail| error(&detail))
    }
}

/// Read through a retained directory so symlink swaps cannot redirect the
/// read. A FIFO is opened nonblocking and discarded before any read.
fn read_regular(
    directory: &Root,
    path: &Path,
    expected: Option<&Metadata>,
    limit: usize,
    cancellation: &CancellationToken,
    bytes: &mut Vec<u8>,
) -> io::Result<bool> {
    bytes.clear();
    if cancellation.is_cancelled() {
        return Ok(false);
    }
    let mut file = match fs_safety::open_beneath(directory, path) {
        Ok(file) => file,
        Err(ResolveError::Escaped { .. }) => return Ok(false),
        Err(error) if error.is_not_found() => return Ok(false),
        Err(error) => return Err(io::Error::other(error)),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || expected.is_some_and(|expected| {
            (expected.dev(), expected.ino()) != (metadata.dev(), metadata.ino())
        })
    {
        return Ok(false);
    }
    let too_large = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "file exceeds the search size limit",
        )
    };
    if metadata.len() > limit as u64 {
        return Err(too_large());
    }
    let mut chunk = [0; 16 * 1024];
    while !cancellation.is_cancelled() {
        let remaining = (limit + 1 - bytes.len()).min(chunk.len());
        let count = match file.read(&mut chunk[..remaining]) {
            Ok(0) => return Ok(true),
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if count > limit - bytes.len() {
            return Err(too_large());
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
    Ok(false)
}

#[cfg(test)]
mod tests;

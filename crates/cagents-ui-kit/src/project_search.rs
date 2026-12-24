//! Blocking worktree content search for a caller-owned worker.

use std::{
    collections::HashMap,
    ffi::OsString,
    fs::Metadata,
    io::{self, Read},
    mem::size_of,
    ops::{ControlFlow, Range},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use cosmic::iced::advanced::graphics::text::cosmic_text::LineIter;
use ignore::gitignore::{Gitignore, GitignoreBuilder};

use crate::{
    editor_search::{self, FindOptions},
    fs_safety::{self, ResolveError, Root},
    process::CancellationToken,
};

const MAX_DEPTH: usize = 32;
const MAX_IGNORE_BYTES: usize = 128 * 1024;
const MAX_IGNORE_LINES: usize = 4096;
const SNIPPET_BYTES: usize = 256;

/// How much of a file too large to search is read to tell text from data.
const SNIFF_BYTES: usize = 8 * 1024;

#[derive(Clone, Debug, Default)]
pub struct Options {
    pub find: FindOptions,
    /// The files to look in, as comma-separated path patterns; every file
    /// when empty.
    pub only: String,
    /// The files and folders to leave out, as `only` names them.
    pub except: String,
    pub include_ignored: bool,
    pub include_hidden: bool,
}

/// The text of files with unsaved changes, by path in the worktree, searched
/// in place of what the disk has: it is what the reader sees.
pub type Buffers = HashMap<PathBuf, String>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Match {
    pub path: PathBuf,
    /// Zero-based editor line and UTF-8 byte range within that line.
    pub line: usize,
    pub range: Range<usize>,
    pub snippet: String,
    /// UTF-8 byte offset of the snippet within the line.
    pub snippet_start: usize,
    /// Whether the snippet runs to the line's end.
    pub to_line_end: bool,
    /// The lines before and after, as [`neighbours`] tells them apart.
    pub neighbours: u64,
}

/// Tells one line's surroundings from another's with the same text, by the
/// lines `before` and `after` it; empty past either end of the file.
pub fn neighbours(before: &str, after: &str) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    (before, after).hash(&mut hasher);
    hasher.finish()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// At least one match was omitted by the count, byte or per-file limit.
    pub truncated: bool,
    /// Files or subtrees skipped due to size, binary data, depth or read failures.
    pub skipped: usize,
    /// Those of the skipped files that are text, but too large.
    pub too_large: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    options: &Options,
    buffers: &Buffers,
    cancellation: &CancellationToken,
    publish: impl FnMut(Match) -> ControlFlow<()>,
) -> Result<Outcome, String> {
    search_with_limits(
        root,
        query,
        options,
        buffers,
        cancellation,
        publish,
        Limits::DEFAULT,
    )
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
    options: &Options,
    buffers: &Buffers,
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
    let pattern = editor_search::pattern(expression, options.find)?;
    let by_file = !options.find.regex || reads_the_same_across_lines(query);
    let only = path_patterns(&options.only)?;
    let except = path_patterns(&options.except)?;
    let directory = Root::open(root)
        .map_err(|error| format!("Could not search {}: {error}", root.display()))?;
    let mut search = Search {
        root: &directory,
        options,
        only,
        except,
        buffers,
        cancellation,
        pattern,
        by_file,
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
    options: &'a Options,
    only: Option<Gitignore>,
    except: Option<Gitignore>,
    buffers: &'a Buffers,
    cancellation: &'a CancellationToken,
    pattern: regex::Regex,
    /// Whether a file without a match of the pattern in its whole text has
    /// none in its lines, so most files needn't be read by the line.
    by_file: bool,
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
        // By name, so results arrive in the order they are listed in.
        let mut names: Vec<OsString> = Vec::new();
        let read = fs_safety::any_entry_within(directory, |name| {
            if !name.as_encoded_bytes().eq_ignore_ascii_case(b".git") {
                names.push(name.to_owned());
            }
            self.stopped()
        });
        names.sort_unstable();
        for name in names {
            if self.stopped() {
                break;
            }
            path.push(name);
            self.visit(directory, path, depth);
            path.pop();
        }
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
        if self
            .except
            .as_ref()
            .is_some_and(|except| except.matched(&*path, is_dir).is_ignore())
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
        } else if self
            .only
            .as_ref()
            .is_some_and(|only| !only.matched_path_or_any_parents(&*path, false).is_ignore())
        {
            // Not one of the files asked for.
        } else if let Some(text) = self.buffers.get(path) {
            self.scan(path, text);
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
                if metadata.len() > self.limits.file_bytes as u64
                    && self.starts_as_text(path, &metadata, &mut bytes)
                {
                    self.summary.too_large += 1;
                }
            }
            self.bytes = bytes;
        }
    }

    /// Whether a file too large to search begins as text does, which a
    /// picture or an archive does not.
    fn starts_as_text(&self, path: &Path, metadata: &Metadata, bytes: &mut Vec<u8>) -> bool {
        bytes.clear();
        let Ok(file) = fs_safety::open_beneath(self.root, path) else {
            return false;
        };
        let same = file.metadata().is_ok_and(|opened| {
            opened.is_file() && (opened.dev(), opened.ino()) == (metadata.dev(), metadata.ino())
        });
        same && file.take(SNIFF_BYTES as u64).read_to_end(bytes).is_ok()
            && !bytes.contains(&0)
            // A character may be cut short where the reading stopped.
            && std::str::from_utf8(bytes)
                .map_or_else(|error| error.error_len().is_none(), |_| true)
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
        if self.by_file && !self.pattern.is_match(text) {
            return;
        }
        let mut file_matches = 0;
        let mut lines = LineIter::new(text)
            .map(|(range, _)| &text[range])
            .enumerate()
            .peekable();
        let mut before = "";
        while let Some((line, text)) = lines.next() {
            if self.stopped() {
                return;
            }
            let after = lines.peek().map_or("", |(_, text)| *text);
            let mut around = None;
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
                    to_line_end: end == text.len(),
                    neighbours: *around.get_or_insert_with(|| neighbours(before, after)),
                })
                .is_break()
                {
                    self.stopped = Some(Stop::Cancelled);
                    return;
                }
            }
            before = text;
        }
    }
}

/// Whether every match of the regular expression `query` in a line is also one
/// in the text around it. Only what marks where the text begins or ends can
/// tell a line on its own from one among others.
fn reads_the_same_across_lines(query: &str) -> bool {
    // `[^` begins a class of the characters it doesn't list.
    let query = query.replace("[^", "[");
    !["^", "$", r"\A", r"\z"]
        .iter()
        .any(|edge| query.contains(edge))
}

/// `patterns` as Git reads the lines of an ignore file: a name matches in any
/// folder, a path from the worktree's own, and a folder everything in it.
/// `None` when there are none.
fn path_patterns(patterns: &str) -> Result<Option<Gitignore>, String> {
    let mut builder = GitignoreBuilder::new("");
    let mut any = false;
    for pattern in split_patterns(patterns) {
        let pattern = pattern.strip_prefix("./").unwrap_or(pattern);
        builder
            .add_line(None, pattern)
            .map_err(|_| format!("“{pattern}” isn’t a path pattern"))?;
        any = true;
    }
    if !any {
        return Ok(None);
    }
    builder
        .build()
        .map(Some)
        .map_err(|error| format!("The path patterns can’t be read: {error}"))
}

/// The patterns between the commas, except commas inside `{a,b}`.
fn split_patterns(patterns: &str) -> impl Iterator<Item = &str> {
    let mut depth = 0_usize;
    patterns
        .split(move |character| {
            match character {
                '{' => depth += 1,
                '}' => depth = depth.saturating_sub(1),
                _ => {}
            }
            character == ',' && depth == 0
        })
        .map(str::trim)
        .filter(|pattern| !pattern.is_empty())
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
        // Git reads bytes; a rule in another encoding is the only one lost.
        let text = String::from_utf8_lossy(&bytes);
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

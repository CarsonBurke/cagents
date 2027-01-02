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
    sync::atomic::{AtomicBool, Ordering},
    thread,
};

use cosmic::iced::advanced::graphics::text::cosmic_text::LineIter;
use crossbeam_channel::{Receiver, Sender};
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

/// How many files are listed ahead of those being read, and read ahead of the
/// one published. Results nobody takes yet hold the search back here.
const AHEAD: usize = 128;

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

/// Blocks the caller's worker thread, while others list and read the files.
/// The callback runs on the caller's, given matches in walk order, and must
/// return promptly. Breaking it or cancelling the token stops the search and
/// releases its descriptors before this call returns.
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
    let matcher = if !options.find.regex && options.find.case_sensitive && !options.find.whole_word
    {
        Matcher::Literal(query)
    } else {
        let escaped;
        let expression = if options.find.regex {
            query
        } else {
            escaped = regex::escape(query);
            &escaped
        };
        let pattern = editor_search::pattern(expression, options.find)?;
        let by_file = !options.find.regex || reads_the_same_across_lines(query);
        Matcher::Regex { pattern, by_file }
    };
    let only = path_patterns(&options.only)?;
    let except = path_patterns(&options.except)?;
    let directory = Root::open(root)
        .map_err(|error| format!("Could not search {}: {error}", root.display()))?;
    let halt = &Halt {
        cancellation,
        stopped: AtomicBool::new(false),
    };
    let (files, waiting) = crossbeam_channel::bounded(AHEAD);
    let (scanned, results) = crossbeam_channel::bounded(AHEAD);
    let mut summary = Summary::default();
    let (heard, walked) = thread::scope(|scope| {
        for _ in 0..readers() {
            let mut reader = Reader {
                root: &directory,
                buffers,
                halt,
                matcher: matcher.clone(),
                limits,
                bytes: Vec::new(),
            };
            let (waiting, scanned) = (waiting.clone(), scanned.clone());
            scope.spawn(move || {
                for file in waiting {
                    if halt.is_set() || scanned.send(reader.read(file)).is_err() {
                        break;
                    }
                }
            });
        }
        // Theirs are now the only ends, so each side hears when the other is
        // done.
        drop((waiting, scanned));
        let walk = scope.spawn(|| {
            let mut walk = Walk {
                options,
                only,
                except,
                halt,
                files,
                rules: Vec::new(),
                listed: 0,
                skipped: 0,
            };
            walk.directory(&directory, &mut PathBuf::new(), 0)
                .map(|()| walk.skipped)
        });
        let heard = deliver(results, limits, cancellation, publish, &mut summary);
        halt.stopped.store(true, Ordering::Relaxed);
        let walked = walk
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        (heard, walked)
    });
    if cancellation.is_cancelled() || heard.is_break() {
        return Ok(Outcome::Cancelled);
    }
    summary.skipped += walked?;
    Ok(Outcome::Complete(summary))
}

/// How many threads read files at once. Most of the time a search takes is in
/// waiting for them, but the rest of the computer's work goes on too.
fn readers() -> usize {
    thread::available_parallelism().map_or(2, |threads| (threads.get() / 2).clamp(1, 8))
}

/// Tells the threads of a search to stop.
struct Halt<'a> {
    cancellation: &'a CancellationToken,
    stopped: AtomicBool,
}

impl Halt<'_> {
    fn is_set(&self) -> bool {
        self.stopped.load(Ordering::Relaxed) || self.cancellation.is_cancelled()
    }
}

/// A file to search.
struct Listed {
    /// Its place among those listed.
    place: usize,
    path: PathBuf,
    metadata: Metadata,
}

/// What a file held.
#[derive(Default)]
struct Scanned {
    place: usize,
    matches: Vec<Match>,
    /// It has more matches than a file may.
    truncated: bool,
    skipped: bool,
    too_large: bool,
}

/// Publishes what `results` holds in the order the files were listed, however
/// the reading of them ended. Breaks once nobody is left to publish to.
fn deliver(
    results: Receiver<Scanned>,
    mut limits: Limits,
    cancellation: &CancellationToken,
    mut publish: impl FnMut(Match) -> ControlFlow<()>,
    summary: &mut Summary,
) -> ControlFlow<()> {
    // Those read before one listed ahead of them.
    let mut early = HashMap::new();
    let mut next = 0;
    for scanned in results {
        early.insert(scanned.place, scanned);
        while let Some(file) = early.remove(&next) {
            next += 1;
            summary.truncated |= file.truncated;
            summary.skipped += usize::from(file.skipped);
            summary.too_large += usize::from(file.too_large);
            for found in file.matches {
                if cancellation.is_cancelled() {
                    return ControlFlow::Break(());
                }
                let cost = size_of::<Match>() + found.path.as_os_str().len() + found.snippet.len();
                if limits.matches == 0 || cost > limits.result_bytes {
                    summary.truncated = true;
                    return ControlFlow::Continue(());
                }
                limits.matches -= 1;
                limits.result_bytes -= cost;
                publish(found)?;
            }
        }
    }
    ControlFlow::Continue(())
}

/// Lists the files to search.
struct Walk<'a> {
    options: &'a Options,
    only: Option<Gitignore>,
    except: Option<Gitignore>,
    halt: &'a Halt<'a>,
    files: Sender<Listed>,
    rules: Vec<IgnoreRules>,
    listed: usize,
    /// Those and the folders that couldn't be looked at.
    skipped: usize,
}

impl Walk<'_> {
    fn directory(
        &mut self,
        directory: &Root,
        path: &mut PathBuf,
        depth: usize,
    ) -> Result<(), String> {
        if self.halt.is_set() {
            return Ok(());
        }
        // Read directory entries first so `.git`, `.ignore`, and `.gitignore`
        // are only probed when present in this directory (saving 3 syscalls per
        // ordinary directory).
        let mut has_git = false;
        let mut has_ignore = false;
        let mut has_gitignore = false;
        let mut names: Vec<OsString> = Vec::new();
        let read = fs_safety::any_entry_within(directory, |name| {
            let bytes = name.as_encoded_bytes();
            if bytes.eq_ignore_ascii_case(b".git") {
                has_git = true;
            } else {
                if bytes.eq_ignore_ascii_case(b".ignore") {
                    has_ignore = true;
                } else if bytes.eq_ignore_ascii_case(b".gitignore") {
                    has_gitignore = true;
                }
                names.push(name.to_owned());
            }
            self.halt.is_set()
        });
        if self.halt.is_set() {
            return read.map(|_| ()).map_err(|error| error.to_string());
        }
        let pushed_rules =
            !self.options.include_ignored && (has_git || has_ignore || has_gitignore);
        if pushed_rules {
            self.rules.push(IgnoreRules::load(
                directory,
                has_git,
                has_ignore,
                has_gitignore,
                self.halt.cancellation,
            )?);
        }
        // By name, so results arrive in the order they are listed in.
        names.sort_unstable();
        for name in names {
            if self.halt.is_set() {
                break;
            }
            path.push(name);
            self.entry(directory, path, depth);
            path.pop();
        }
        if pushed_rules {
            self.rules.pop();
        }
        read.map(|_| ()).map_err(|error| error.to_string())
    }

    fn entry(&mut self, directory: &Root, path: &mut PathBuf, depth: usize) {
        let name = Path::new(path.file_name().expect("a child has a name"));
        let Ok(metadata) = fs_safety::metadata_beneath(directory, name) else {
            self.skipped += 1;
            return;
        };
        let is_dir = metadata.is_dir();
        if !(is_dir || metadata.is_file())
            || !self.allows(&directory.path().join(name), is_dir)
            || self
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
                    .and_then(|child| self.directory(&child, path, depth + 1))
                    .is_err()
            {
                self.skipped += 1;
            }
        } else if self
            .only
            .as_ref()
            .is_none_or(|only| only.matched_path_or_any_parents(&*path, false).is_ignore())
        {
            // Refused once the search has stopped, which the walk sees next.
            let _ = self.files.send(Listed {
                place: self.listed,
                path: path.clone(),
                metadata,
            });
            self.listed += 1;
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
}

#[derive(Clone)]
enum Matcher<'a> {
    /// Fast path for plain case-sensitive literal queries without whole-word
    /// boundaries: avoids regex compilation and scans directly with substring
    /// search, skipping non-matching lines and exiting after the last match.
    Literal(&'a str),
    Regex {
        pattern: regex::Regex,
        /// Whether a file without a match of the pattern in its whole text has
        /// none in its lines, so most files needn't be read by the line.
        by_file: bool,
    },
}

/// Reads the files listed, one at a time.
struct Reader<'a> {
    root: &'a Root,
    buffers: &'a Buffers,
    halt: &'a Halt<'a>,
    matcher: Matcher<'a>,
    limits: Limits,
    bytes: Vec<u8>,
}

impl Reader<'_> {
    fn read(&mut self, file: Listed) -> Scanned {
        let Listed {
            place,
            path,
            metadata,
        } = file;
        let mut scanned = Scanned {
            place,
            ..Scanned::default()
        };
        if let Some(text) = self.buffers.get(&path) {
            self.scan(&path, text, &mut scanned);
            return scanned;
        }
        let mut bytes = std::mem::take(&mut self.bytes);
        let too_large = metadata.len() > self.limits.file_bytes as u64;
        // Resolve against the search root so a retained directory stream
        // cannot publish files from a subtree moved outside the checkout.
        if !too_large
            && read_regular(
                self.root,
                &path,
                Some(&metadata),
                self.limits.file_bytes,
                self.halt.cancellation,
                &mut bytes,
            )
            .is_ok_and(|read| read)
            && !bytes.contains(&0)
            && let Ok(text) = std::str::from_utf8(&bytes)
        {
            self.scan(&path, text, &mut scanned);
        } else {
            scanned.skipped = true;
            scanned.too_large = too_large && self.starts_as_text(&path, &metadata, &mut bytes);
        }
        self.bytes = bytes;
        scanned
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

    fn scan(&self, path: &Path, text: &str, scanned: &mut Scanned) {
        match &self.matcher {
            Matcher::Literal(needle) => {
                if needle.contains(['\n', '\r']) {
                    return;
                }
                let Some(mut next_match) = text.find(*needle) else {
                    return;
                };
                let mut lines = LineIter::new(text).enumerate().peekable();
                let mut before = "";
                while let Some((line, (range, _))) = lines.next() {
                    if self.halt.is_set() {
                        return;
                    }
                    let line_text = &text[range.clone()];
                    if range.end <= next_match {
                        before = line_text;
                        continue;
                    }
                    let after = lines
                        .peek()
                        .map_or("", |(_, (next_range, _))| &text[next_range.clone()]);
                    let mut around = None;
                    for (offset, matched) in line_text.match_indices(*needle) {
                        if scanned.matches.len() == self.limits.matches_per_file {
                            scanned.truncated = true;
                            return;
                        }
                        let match_range = offset..offset + matched.len();
                        let start =
                            line_text.ceil_char_boundary(match_range.start.saturating_sub(80));
                        let end = line_text
                            .floor_char_boundary((start + SNIPPET_BYTES).min(line_text.len()));
                        scanned.matches.push(Match {
                            path: path.to_owned(),
                            line,
                            range: match_range,
                            snippet: line_text[start..end].to_owned(),
                            snippet_start: start,
                            to_line_end: end == line_text.len(),
                            neighbours: *around.get_or_insert_with(|| neighbours(before, after)),
                        });
                    }
                    before = line_text;
                    match text[range.end..].find(*needle) {
                        Some(offset) => next_match = range.end + offset,
                        None => return,
                    }
                }
            }
            Matcher::Regex { pattern, by_file } => {
                if *by_file && !pattern.is_match(text) {
                    return;
                }
                let mut lines = LineIter::new(text)
                    .map(|(range, _)| &text[range])
                    .enumerate()
                    .peekable();
                let mut before = "";
                while let Some((line, text)) = lines.next() {
                    if self.halt.is_set() {
                        return;
                    }
                    let after = lines.peek().map_or("", |(_, text)| *text);
                    let mut around = None;
                    for matched in pattern.find_iter(text) {
                        if scanned.matches.len() == self.limits.matches_per_file {
                            scanned.truncated = true;
                            return;
                        }
                        let start = text.ceil_char_boundary(matched.start().saturating_sub(80));
                        let end = text.floor_char_boundary((start + SNIPPET_BYTES).min(text.len()));
                        scanned.matches.push(Match {
                            path: path.to_owned(),
                            line,
                            range: matched.range(),
                            snippet: text[start..end].to_owned(),
                            snippet_start: start,
                            to_line_end: end == text.len(),
                            neighbours: *around.get_or_insert_with(|| neighbours(before, after)),
                        });
                    }
                    before = text;
                }
            }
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
    fn load(
        directory: &Root,
        has_git: bool,
        has_ignore: bool,
        has_gitignore: bool,
        cancellation: &CancellationToken,
    ) -> Result<Self, String> {
        let git_root = has_git
            && fs_safety::metadata_beneath(directory, Path::new(".git"))
                .is_ok_and(|metadata| metadata.is_dir() || metadata.is_file());
        let ordinary = if has_ignore {
            Self::matcher(directory, Path::new(".ignore"), cancellation)?
        } else {
            Gitignore::empty()
        };
        let git = if has_gitignore {
            Self::matcher(directory, Path::new(".gitignore"), cancellation)?
        } else {
            Gitignore::empty()
        };
        Ok(Self {
            ordinary,
            git,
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

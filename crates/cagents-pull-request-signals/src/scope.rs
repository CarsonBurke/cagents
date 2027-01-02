//! What one message says about which repository its bare `#N` means, read
//! the same way wherever a message is read: by the chat, to label a
//! reference, and by the daemon, to list the pull request it names.

use cagents::markdown_syntax::TRANSCRIPT_OPTIONS;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use std::ops::Range;

const TAIL_OPTIONS: Options = TRANSCRIPT_OPTIONS
    .difference(Options::ENABLE_YAML_STYLE_METADATA_BLOCKS)
    .difference(Options::ENABLE_PLUSES_DELIMITED_METADATA_BLOCKS);

/// A pull request named by number, as `#20` or `acme/tools#20`: the
/// repository it names, in lower case as GitHub compares them, if any.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Reference {
    pub repository: Option<Qualifier>,
    pub number: u64,
}

/// A repository as a message names it, by owner and name in lower case, on
/// the chat's repository's host.
pub type Qualifier = (Box<str>, Box<str>);

/// The most repositories, and numbered pull requests or issues, a message's
/// scope keeps. A message naming more repositories than this is ambiguous
/// already, and the bound keeps a pasted log from costing more.
const SCOPE_ENTRIES: usize = 64;

/// What one message says about which repository its bare `#N` means: the
/// pull requests and issues it names in a repository, as `owner/repo#N`, an
/// address such as `https://github.com/owner/repo/pull/N` or an API path
/// `repos/owner/repo/issues/N`, and the repositories it runs `gh` against
/// with `-R owner/repo`. It is read once from the message's whole source,
/// code included, as a command or an address in code names its repository
/// as plainly as prose does.
///
/// Providers say nothing about which repository an agent means, so this,
/// and the pull requests the rest of the conversation names, is all there is
/// to go on. A message that names none reads
/// its bare numbers in the chat's repository, as GitHub does. A link to a
/// repository's page, such as a file in it, names no number and says
/// nothing about what the message's numbers are.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Scope {
    /// Each repository named, in first-mention order, without repeats.
    pub repositories: Vec<Qualifier>,
    /// Each pull request or issue named, as an index into `repositories`
    /// and its number, without repeats.
    pub numbered: Vec<(usize, u64)>,
    /// How far the message counts with bare numbers: `#1`, `#2` … up to
    /// this one each appear, so they number its own points, as in "Root
    /// cause #1", rather than name pull requests. See [`Scope::counts`].
    pub counted: u64,
    explicit: u64,
}

/// Markdown's emphasis delimiters and escape, which a source sets beside a
/// reference without joining it to the words around it.
pub const MARKDOWN_DELIMITERS: &[char] = &['*', '_', '~', '\\'];

impl Scope {
    /// The scope of `text`, a message's whole source. While it is `growing`,
    /// a repository name or its number at the end waits for something to
    /// follow it. A bare number can already be part of a count.
    pub fn of(text: &str, growing: bool) -> Self {
        Self::scan(text, growing, None)
    }

    /// Read new repository hints from an append inside a known open code
    /// fence. The ordinals in the preceding prose cannot change.
    pub fn extend_open_fence(&self, text: &str) -> Self {
        Self::scan(text, true, Some((self.counted, self.explicit)))
    }

    /// Repository and numbered pull-request hints in `text`, without running
    /// the Markdown prose-count pass. Callers that only need repository
    /// qualification (such as relabeling link indexes) avoid parsing Markdown.
    pub fn repositories_only(text: &str, growing: bool) -> Self {
        Self::scan(text, growing, Some((0, 0)))
    }

    fn scan(text: &str, growing: bool, previous_count: Option<(u64, u64)>) -> Self {
        let mut scope = Self::default();
        // Only a reference by number reads by its scope.
        if !text.contains('#') {
            return scope;
        }
        let mut passes: [Hints; 5] = Default::default();
        let mut candidates = 0u64;
        scan_hints_range(text, 0, text.len(), growing, &mut passes, &mut candidates);
        for pass in &passes {
            pass.replay_into(&mut scope);
        }
        (scope.counted, scope.explicit) = previous_count.unwrap_or_else(|| {
            if candidates & 0b11 == 0b11 {
                prose_count(text)
            } else {
                (0, 0)
            }
        });
        scope
    }

    fn add(&mut self, repository: Qualifier, number: Option<u64>) {
        let index = match self
            .repositories
            .iter()
            .position(|named| *named == repository)
        {
            Some(index) => index,
            None if self.repositories.len() < SCOPE_ENTRIES => {
                self.repositories.push(repository);
                self.repositories.len() - 1
            }
            None => return,
        };
        if let Some(number) = number
            && self.numbered.len() < SCOPE_ENTRIES
            && !self.numbered.contains(&(index, number))
        {
            self.numbered.push((index, number));
        }
    }

    /// Whether a bare `#number` counts the message's own points rather than
    /// naming a pull request: the message has a bare `#1` and `#2`, and this
    /// is one of them or of the `#3` … that follow without a gap. Writers
    /// number points, causes, options and steps from `#1`, while pull
    /// requests that low are in a repository's first days. A number the
    /// message also names in a repository, as `owner/repo#2` or the pull
    /// request's address, or explicitly calls a PR, remains a reference.
    /// The whole message is read, so a list's later numbers count even in
    /// a paragraph before its `#1`.
    pub fn counts(&self, number: u64) -> bool {
        (1..=self.counted).contains(&number)
            && self.explicit & count_bit(number) == 0
            && self.numbering(number).next().is_none()
    }

    /// Each repository the message names pull request or issue `number` in.
    pub fn numbering(&self, number: u64) -> impl Iterator<Item = &Qualifier> {
        self.numbered
            .iter()
            .filter(move |(_, named)| *named == number)
            .map(|(index, _)| &self.repositories[*index])
    }

    /// The references by which what a bare `#number` may mean under this
    /// scope is known: its number in each repository that names it.
    pub fn qualified(&self, number: u64) -> impl Iterator<Item = Reference> + '_ {
        self.numbering(number).map(move |repository| Reference {
            repository: Some(repository.clone()),
            number,
        })
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Hints {
    repositories: Vec<Qualifier>,
    numbered: Vec<(usize, u64)>,
}

impl Hints {
    fn add(&mut self, repository: Qualifier, number: Option<u64>) {
        let index = match self
            .repositories
            .iter()
            .position(|named| *named == repository)
        {
            Some(index) => index,
            None if self.repositories.len() < SCOPE_ENTRIES => {
                self.repositories.push(repository);
                self.repositories.len() - 1
            }
            None => return,
        };
        if let Some(number) = number
            && self.numbered.len() < SCOPE_ENTRIES
            && !self.numbered.contains(&(index, number))
        {
            self.numbered.push((index, number));
        }
    }

    fn replay_into(&self, scope: &mut Scope) {
        for repository in &self.repositories {
            scope.add(repository.clone(), None);
        }
        for &(index, number) in &self.numbered {
            scope.add(self.repositories[index].clone(), Some(number));
        }
    }

    fn has_allocations(&self) -> bool {
        self.repositories.capacity() != 0 || self.numbered.capacity() != 0
    }
}

/// Scans `text[start..end]` (where `start` is 0 or right after `\n`, and `end`
/// is right after `\n` or `text.len()`) for the five line-local hint passes.
fn scan_hints_range(
    text: &str,
    start: usize,
    end: usize,
    growing: bool,
    passes: &mut [Hints; 5],
    candidates: &mut u64,
) {
    let slice = &text[start..end];
    let settled = |match_end: usize| !growing || match_end < text.len();
    for (range, reference) in references_within(text, start..end, MARKDOWN_DELIMITERS) {
        match reference.repository {
            Some(repository) if settled(range.end) => {
                passes[0].add(repository, Some(reference.number));
            }
            Some(_) => {}
            None => *candidates |= count_bit(reference.number),
        }
    }
    for (rel_at, _) in slice.match_indices("github.com/") {
        let at = start + rel_at;
        let host_start = text[start..at]
            .char_indices()
            .rfind(|&(_, ch)| !(ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-')))
            .map_or(start, |(offset, ch)| start + offset + ch.len_utf8());
        let path = &text[at + "github.com/".len()..end];
        let path = match &text[host_start..at] {
            "" | "www." => Some(path),
            // The REST API's address of the same pull request or issue.
            "api." => path.strip_prefix("repos/"),
            _ => None,
        };
        if text[..host_start].ends_with("://")
            && let Some(path) = path
            && let Some((repository, number, match_end)) = repository_path(path)
            && number.is_some()
            && settled(end - path.len() + match_end)
        {
            passes[1].add(repository, number);
        }
    }
    // `gh api repos/owner/repo/...` names its repository without a host;
    // without a number, only `gh`'s does, not a directory of that name.
    for (rel_at, _) in slice.match_indices("repos/") {
        let at = start + rel_at;
        let path = &text[at + "repos/".len()..end];
        if text[..at]
            .chars()
            .next_back()
            .is_none_or(|ch| ch.is_whitespace() || matches!(ch, '"' | '\'' | '`' | '('))
            && let Some((repository, number, match_end)) = repository_path(path)
            && (number.is_some() || runs_gh(text, at))
            && settled(end - path.len() + match_end)
        {
            passes[2].add(repository, number);
        }
    }
    for (pass_index, flag) in [(3usize, "-R"), (4usize, "--repo")] {
        for (rel_at, _) in slice.match_indices(flag) {
            let at = start + rel_at;
            let after = &text[at + flag.len()..end];
            let value = match after.chars().next() {
                Some(' ' | '=') => after[1..].trim_start_matches(' '),
                // `-Rowner/repo`, as `gh` also reads it.
                Some(_) if flag == "-R" => after,
                _ => continue,
            };
            // Only `gh`'s flag: `ls -R src/app` names a directory.
            if text[..at]
                .chars()
                .next_back()
                .is_some_and(|ch| ch.is_whitespace() || matches!(ch, '`' | '"' | '\''))
                && let Some((repository, match_end)) = selector(value)
                && runs_gh(text, at)
                && settled(end - value.len() + match_end)
            {
                passes[pass_index].add(repository, None);
            }
        }
    }
}

/// Incremental [`Scope`] state for append-only growing messages.
///
/// Repository hints are line-local (`\n`-delimited) and committed per complete
/// line in exact [`Scope::of`] pass order. Markdown prose-count parsing commits
/// sealed top-level blocks separated by blank lines so streaming deltas only
/// parse the current unfinished block.
#[derive(Debug, Default, Clone)]
pub struct IncrementalScope {
    bytes: usize,
    has_hash: bool,
    has_ref_def: bool,
    hint_committed: usize,
    passes: [Hints; 5],
    candidates: u64,
    prose_committed: usize,
    prose_bare: u64,
    prose_explicit: u64,
    last_count: (u64, u64),
    #[cfg(test)]
    prose_parsed_bytes: usize,
}

impl IncrementalScope {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn has_allocations(&self) -> bool {
        self.passes.iter().any(Hints::has_allocations)
    }

    #[cfg(test)]
    pub fn prose_parsed_bytes(&self) -> usize {
        self.prose_parsed_bytes
    }

    fn advance_prefix(&mut self, text: &str) {
        if text.len() < self.bytes {
            self.reset();
        }
        if text.len() > self.bytes {
            if !self.has_hash && text[self.bytes..].contains('#') {
                self.has_hash = true;
            }
            if !self.has_ref_def {
                let from = if self.bytes > 0 && text.as_bytes()[self.bytes - 1] == b']' {
                    self.bytes - 1
                } else {
                    self.bytes
                };
                if text[from..].contains("]:") {
                    self.has_ref_def = true;
                }
            }
            self.bytes = text.len();
        }
    }

    fn sync_hints(&mut self, text: &str, growing: bool) -> (Scope, u64) {
        self.advance_prefix(text);
        if !self.has_hash {
            return (Scope::default(), 0);
        }
        let new_committed = text[self.hint_committed..]
            .rfind('\n')
            .map_or(self.hint_committed, |nl| self.hint_committed + nl + 1);
        if new_committed > self.hint_committed {
            scan_hints_range(
                text,
                self.hint_committed,
                new_committed,
                false,
                &mut self.passes,
                &mut self.candidates,
            );
            self.hint_committed = new_committed;
        }
        let mut tail_passes: [Hints; 5] = Default::default();
        let mut tail_candidates = 0u64;
        if self.hint_committed < text.len() {
            scan_hints_range(
                text,
                self.hint_committed,
                text.len(),
                growing,
                &mut tail_passes,
                &mut tail_candidates,
            );
        }
        let mut scope = Scope::default();
        for (committed, tail) in self.passes.iter().zip(&tail_passes) {
            committed.replay_into(&mut scope);
            tail.replay_into(&mut scope);
        }
        (scope, self.candidates | tail_candidates)
    }

    /// Repository and numbered pull-request hints for `text`, advancing the
    /// committed line cursor without running the Markdown prose-count pass.
    pub fn repositories_only(&mut self, text: &str, growing: bool) -> Scope {
        self.sync_hints(text, growing).0
    }

    /// Full [`Scope`] for `text`, matching [`Scope::of`] (and reusing the
    /// preceding prose count when `inside_fence` is true).
    pub fn update(&mut self, text: &str, growing: bool, inside_fence: bool) -> Scope {
        let (mut scope, total_candidates) = self.sync_hints(text, growing);
        if !self.has_hash {
            self.last_count = (0, 0);
            return scope;
        }
        let count = if inside_fence {
            self.last_count
        } else if total_candidates & 0b11 == 0b11 {
            let count = self.incremental_prose_count(text);
            self.last_count = count;
            count
        } else {
            self.last_count = (0, 0);
            (0, 0)
        };
        (scope.counted, scope.explicit) = count;
        scope
    }

    fn incremental_prose_count(&mut self, text: &str) -> (u64, u64) {
        if self.has_ref_def {
            #[cfg(test)]
            {
                self.prose_parsed_bytes += text.len();
            }
            return prose_count(text);
        }
        let base = self.prose_committed.min(text.len());
        let opts = if base == 0 {
            TRANSCRIPT_OPTIONS
        } else {
            TAIL_OPTIONS
        };
        #[cfg(test)]
        {
            self.prose_parsed_bytes += text.len() - base;
        }
        let mut bare = self.prose_bare;
        let mut explicit = self.prose_explicit;
        let mut literal = 0usize;
        let mut depth = 0usize;
        let mut saw_html = false;
        let mut prev_block_ended = false;
        let mut new_committed = base;
        let mut committed_bare = self.prose_bare;
        let mut committed_explicit = self.prose_explicit;

        for (event, range) in Parser::new_ext(&text[base..], opts).into_offset_iter() {
            let abs_start = base + range.start;
            let abs_end = base + range.end;
            if depth == 0 && prev_block_ended && !saw_html && abs_start > new_committed {
                let starts_at_col0 = !matches!(text.as_bytes().get(abs_start), Some(b' ' | b'\t'));
                if starts_at_col0 && ends_with_blank_line(&text[..abs_start]) {
                    new_committed = abs_start;
                    committed_bare = bare;
                    committed_explicit = explicit;
                }
            }
            match event {
                Event::Start(tag) => {
                    depth += 1;
                    if matches!(
                        tag,
                        Tag::CodeBlock(_)
                            | Tag::Link { .. }
                            | Tag::Image { .. }
                            | Tag::MetadataBlock(_)
                    ) {
                        literal += 1;
                    }
                    if matches!(tag, Tag::HtmlBlock) {
                        saw_html = true;
                    }
                }
                Event::End(tag) => {
                    depth = depth.saturating_sub(1);
                    if matches!(
                        tag,
                        TagEnd::CodeBlock | TagEnd::Link | TagEnd::Image | TagEnd::MetadataBlock(_)
                    ) {
                        literal = literal.saturating_sub(1);
                    }
                    if depth == 0 {
                        prev_block_ended = true;
                    }
                }
                Event::Rule => {
                    if depth == 0 {
                        prev_block_ended = true;
                    }
                }
                Event::Html(_) | Event::InlineHtml(_) => {
                    saw_html = true;
                }
                Event::Text(_) if literal == 0 => {
                    for (ref_range, reference) in
                        references_within(text, abs_start..abs_end, MARKDOWN_DELIMITERS)
                    {
                        let bit = count_bit(reference.number);
                        if bit == 0 || reference.repository.is_some() {
                            continue;
                        }
                        if named_as_pull_request(text, ref_range.start) {
                            explicit |= bit;
                        } else {
                            bare |= bit;
                        }
                    }
                }
                _ => {}
            }
        }
        self.prose_committed = new_committed;
        self.prose_bare = committed_bare;
        self.prose_explicit = committed_explicit;
        let run = bare.trailing_ones();
        (if run >= 2 { run.into() } else { 0 }, explicit)
    }
}

fn ends_with_blank_line(prefix: &str) -> bool {
    let Some(before_last_nl) = prefix.strip_suffix('\n') else {
        return false;
    };
    let before_last_nl = before_last_nl.strip_suffix('\r').unwrap_or(before_last_nl);
    let last_line_start = before_last_nl.rfind('\n').map_or(0, |nl| nl + 1);
    last_line_start > 0
        && before_last_nl[last_line_start..]
            .bytes()
            .all(|byte| matches!(byte, b' ' | b'\t' | b'\r'))
}

fn count_bit(number: u64) -> u64 {
    if (1..=u64::from(u64::BITS)).contains(&number) {
        1 << (number - 1)
    } else {
        0
    }
}

/// Count only the parts of Markdown where the reader could see a reference.
/// Repository hints are collected separately, including commands and URLs
/// in code. Invoke the parser only when the source could contain a count.
fn prose_count(text: &str) -> (u64, u64) {
    let mut bare = 0u64;
    let mut explicit = 0;
    let mut literal = 0;
    for (event, range) in Parser::new_ext(text, TRANSCRIPT_OPTIONS).into_offset_iter() {
        match event {
            Event::Start(
                Tag::CodeBlock(_) | Tag::Link { .. } | Tag::Image { .. } | Tag::MetadataBlock(_),
            ) => {
                literal += 1;
            }
            Event::End(
                TagEnd::CodeBlock | TagEnd::Link | TagEnd::Image | TagEnd::MetadataBlock(_),
            ) => {
                literal -= 1;
            }
            Event::Text(_) if literal == 0 => {
                for (range, reference) in references_within(text, range, MARKDOWN_DELIMITERS) {
                    let bit = count_bit(reference.number);
                    if bit == 0 || reference.repository.is_some() {
                        continue;
                    }
                    if named_as_pull_request(text, range.start) {
                        explicit |= bit;
                    } else {
                        bare |= bit;
                    }
                }
            }
            _ => {}
        }
    }
    let run = bare.trailing_ones();
    (if run >= 2 { run.into() } else { 0 }, explicit)
}

/// An explicit `PR #1` or a member of `PRs #1, #2 and #3`. Inspect only the
/// nearby text on this line, so a long list cannot cause quadratic scans.
fn named_as_pull_request(text: &str, at: usize) -> bool {
    let before = &text[qualifier_floor(text, at)..at];
    let line = before.rsplit('\n').next().unwrap_or_default();
    let mut words = line
        .rsplit(|ch: char| ch.is_whitespace() || ch == ',')
        .map(|word| word.trim_matches(MARKDOWN_DELIMITERS))
        .filter(|word| !word.is_empty());
    let noun = words.find(|word| {
        !matches!(*word, "and" | "or" | "&")
            && !word.strip_prefix('#').is_some_and(|digits| {
                !digits.is_empty() && digits.bytes().all(|digit| digit.is_ascii_digit())
            })
    });
    noun.is_some_and(|word| {
        word.eq_ignore_ascii_case("pr")
            || word.eq_ignore_ascii_case("prs")
            || ((word.eq_ignore_ascii_case("request") || word.eq_ignore_ascii_case("requests"))
                && words
                    .next()
                    .is_some_and(|word| word.eq_ignore_ascii_case("pull")))
    })
}

/// Whether the line of `text` before `at` runs `gh`, looking back no
/// further than a command takes, so a long line of flags is never read
/// whole for each.
fn runs_gh(text: &str, at: usize) -> bool {
    let mut start = at.saturating_sub(GH_COMMAND_BYTES);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let before = &text[start..at];
    before[before.rfind('\n').map_or(0, |start| start + 1)..]
        .split_whitespace()
        .any(|word| word.trim_start_matches(['`', '$', '(']) == "gh")
}

/// How far before a `-R` or an API path its `gh` is looked for.
const GH_COMMAND_BYTES: usize = 200;

/// The `owner/repo` that `path` starts with, as an address names it, the
/// number of the pull request or issue it goes on to name, if any, and where
/// what it names ends.
fn repository_path(path: &str) -> Option<(Qualifier, Option<u64>, usize)> {
    let owner_end = path.find('/')?;
    let owner = &path[..owner_end];
    let rest = &path[owner_end + 1..];
    let name_end = rest
        .find(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_')))
        .unwrap_or(rest.len());
    let name = rest[..name_end].trim_end_matches(".git");
    let repository = qualified_name(owner, name)?;
    let mut end = owner_end + 1 + name_end;
    let mut number = None;
    for kind in ["/pull/", "/pulls/", "/issues/"] {
        if let Some(digits) = rest[name_end..].strip_prefix(kind) {
            let count = digits.bytes().take_while(u8::is_ascii_digit).count();
            if (1..=NUMBER_DIGITS).contains(&count)
                && !digits[count..]
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_alphanumeric() || ch == '_')
            {
                number = digits[..count].parse().ok().filter(|number| *number > 0);
                end += kind.len() + count;
            }
            break;
        }
    }
    Some((repository, number, end))
}

/// The repository a `gh -R` value names, `owner/repo` or `host/owner/repo`,
/// and where it ends.
fn selector(value: &str) -> Option<(Qualifier, usize)> {
    let end = value
        .find(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | '/')))
        .unwrap_or(value.len());
    let parts = value[..end].split('/').collect::<Vec<_>>();
    let (owner, name) = match parts[..] {
        [owner, name] | [_, owner, name] => (owner, name),
        _ => return None,
    };
    Some((qualified_name(owner, name.trim_end_matches(".git"))?, end))
}

/// `owner/name` in lower case, as GitHub compares them, when GitHub allows
/// them: an owner of letters, digits and inner hyphens, and a name of
/// letters, digits, `.`, `-` and `_`.
fn qualified_name(owner: &str, name: &str) -> Option<Qualifier> {
    let owner_valid = (1..=39).contains(&owner.len())
        && owner
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        && !owner.starts_with('-')
        && !owner.ends_with('-');
    let name_valid = (1..=100).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        && !matches!(name, "." | "..");
    (owner_valid && name_valid).then(|| (owner.to_lowercase().into(), name.to_lowercase().into()))
}

/// The longest number a reference is read with; GitHub's are far shorter,
/// and a longer run of digits is something else.
const NUMBER_DIGITS: usize = 12;

/// The most of the text before a `#` that an `owner/repo` takes, with room
/// for the character before it: an owner of up to 39 characters, a slash and
/// a name of up to 100.
pub const QUALIFIER_BYTES: usize = 39 + 1 + 100 + 4;

/// Where, at most [`QUALIFIER_BYTES`] before `hash`, the `owner/repo` of a
/// reference could start, so a long run of name characters before each `#`
/// is never read whole.
pub fn qualifier_floor(text: &str, hash: usize) -> usize {
    let mut floor = hash.saturating_sub(QUALIFIER_BYTES);
    while !text.is_char_boundary(floor) {
        floor += 1;
    }
    floor
}

/// Whether `ch`, beside a reference, would make it part of a longer word,
/// path, address or entity, as GitHub's autolinker reads one. Scripts
/// written without spaces between words, such as Chinese and Japanese, set a
/// reference straight after a word.
fn joins(ch: char) -> bool {
    (ch.is_alphanumeric()
        && !matches!(ch, '\u{2e80}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{ff00}'..='\u{ffef}'))
        || matches!(
            ch,
            '_' | '#' | '/' | '&' | '@' | '\\' | '$' | '%' | '=' | '+'
        )
}

/// The whole-token references in `text[range]`: `#N` or `owner/repo#N`, not
/// joined to the text around them, so `#20,` and `(#20)` are references and
/// `#20abc`, `abc#20`, `##20`, `#20.5` and an address's `/#20` are not.
/// Characters in `transparent`, such as Markdown's emphasis delimiters in a
/// source, are skipped when looking at what is beside a reference.
pub fn references_within<'a>(
    text: &'a str,
    range: Range<usize>,
    transparent: &'a [char],
) -> impl Iterator<Item = (Range<usize>, Reference)> + 'a {
    let mut from = range.start;
    std::iter::from_fn(move || {
        while let Some(hash) = text[from..range.end].find('#').map(|at| from + at) {
            from = hash + 1;
            let digits = text[hash + 1..range.end]
                .bytes()
                .take_while(u8::is_ascii_digit)
                .count();
            if digits == 0 || digits > NUMBER_DIGITS || text.as_bytes()[hash + 1] == b'0' {
                continue;
            }
            let end = hash + 1 + digits;
            from = end;
            let after = text[end..].trim_start_matches(transparent);
            let mut following = after.chars();
            let ended = match following.next() {
                None => true,
                // A sentence's punctuation ends it; a version's or a file's
                // dot, or a range's dash, continues it.
                Some('.' | ':' | '-') => following
                    .next()
                    .is_none_or(|ch| !ch.is_alphanumeric() && ch != '_'),
                Some(ch) => !joins(ch),
            };
            if !ended {
                continue;
            }
            let Ok(number) = text[hash + 1..end].parse() else {
                continue;
            };
            // An `owner/repo` never follows a hyphen: one before it would be
            // its owner's, cut off where reading it began.
            let begins = |start: usize, qualified: bool| {
                text[..start]
                    .trim_end_matches(transparent)
                    .chars()
                    .next_back()
                    .is_none_or(|ch| !joins(ch) && ch != '.' && !(qualified && ch == '-'))
            };
            let floor = qualifier_floor(text, hash).max(range.start);
            if let Some((start, owner, name)) =
                qualifier(&text[floor..hash]).map(|(at, owner, name)| (floor + at, owner, name))
            {
                if begins(start, true) {
                    let repository =
                        Some((owner.to_lowercase().into(), name.to_lowercase().into()));
                    return Some((start..end, Reference { repository, number }));
                }
                continue;
            }
            if begins(hash, false) {
                return Some((
                    hash..end,
                    Reference {
                        repository: None,
                        number,
                    },
                ));
            }
        }
        None
    })
}

/// The `owner/repo` that `before` ends with, where it starts in `before`,
/// with the owner and name: a name of letters, digits, `.`, `-` and `_`, and
/// an owner of letters, digits and inner hyphens, as GitHub allows them.
pub fn qualifier(before: &str) -> Option<(usize, &str, &str)> {
    let head = before
        .trim_end_matches(|ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'));
    let name = &before[head.len()..];
    let rest = head.strip_suffix('/')?;
    let owner_start = rest
        .trim_end_matches(|ch: char| ch.is_ascii_alphanumeric() || ch == '-')
        .len();
    let owner = &rest[owner_start..];
    (!name.is_empty()
        && name.len() <= 100
        && !owner.is_empty()
        && owner.len() <= 39
        && !owner.starts_with('-')
        && !owner.ends_with('-'))
    .then_some((owner_start, owner, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_scope_matches_batch_scope_across_chunked_streams() {
        let documents = [
            concat!(
                "Root cause #1 and PR #2.\n\n",
                "See octo/stats#20 and https://github.com/acme/tools/pull/21.\n\n",
                "```sh\n",
                "# #2 inside code\n",
                "gh pr view 30 -R other/repo\n",
                "gh api repos/org/api-repo/issues/31\n",
                "```\n\n",
                "Also #2, #3, and `#4` plus [step #5](https://example.com) and https://api.github.com/repos/org/sub/pulls/32.\n\n",
                "---\n\n",
                "## Heading #6\n\n",
                "> Quote #7\n\n",
                "- Bullet #8\n",
            ),
            concat!(
                "See #1 and [step #2][ref].\n\n",
                "More text with #3.\n\n",
                "[ref]: https://example.com/pr\n",
            ),
            concat!(
                "See #1.\n\n",
                "Use `#2 as a placeholder in this example`.\n\n",
                "Then other/tools#20.5 and acme/widgets#20*a and acme/widgets#20*.\n",
            ),
        ];

        for doc in documents {
            for step in [1usize, 3, 7, 19] {
                for growing in [true, false] {
                    let mut tracker = IncrementalScope::default();
                    let boundaries: Vec<usize> = doc
                        .char_indices()
                        .map(|(at, _)| at)
                        .chain([doc.len()])
                        .collect();
                    for &end in boundaries
                        .iter()
                        .step_by(step)
                        .chain(std::iter::once(&doc.len()))
                    {
                        let prefix = &doc[..end];
                        let incremental = tracker.update(prefix, growing, false);
                        let batch = Scope::of(prefix, growing);
                        assert_eq!(
                            incremental, batch,
                            "step={step} growing={growing} prefix={prefix:?}"
                        );
                        let repos_inc = tracker.repositories_only(prefix, growing);
                        let repos_batch = Scope::repositories_only(prefix, growing);
                        assert_eq!(
                            repos_inc, repos_batch,
                            "repos_only step={step} growing={growing} prefix={prefix:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn incremental_scope_commits_sealed_paragraphs_for_linear_prose_work() {
        let mut body = String::from("Root cause #1 and #2.\n\n");
        let mut tracker = IncrementalScope::default();
        assert_eq!(tracker.update(&body, true, false).counted, 2);

        for i in 0..30 {
            let para = format!(
                "Paragraph {i}: check src/module_{i}/file.rs and item #{}.\n\n",
                i + 100
            );
            body.push_str(&para);
            let scope = tracker.update(&body, true, false);
            assert_eq!(scope, Scope::of(&body, true));
        }
        // Without block sealing, 30 paragraphs would parse ~15x the final body
        // length. With sealing, total parsed bytes stay bounded near O(N).
        assert!(
            tracker.prose_parsed_bytes() < body.len() * 3,
            "expected O(N) prose parsing (< {}), got {}",
            body.len() * 3,
            tracker.prose_parsed_bytes()
        );
    }
}

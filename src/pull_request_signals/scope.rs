//! What one message says about which repository its bare `#N` means, read
//! the same way wherever a message is read: by the chat, to label a
//! reference, and by the daemon, to list the pull request it names.

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use std::ops::Range;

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

/// The transcript's Markdown extensions, shared with the ordinal scan.
pub const MARKDOWN_OPTIONS: Options = Options::ENABLE_YAML_STYLE_METADATA_BLOCKS
    .union(Options::ENABLE_PLUSES_DELIMITED_METADATA_BLOCKS)
    .union(Options::ENABLE_TABLES)
    .union(Options::ENABLE_STRIKETHROUGH)
    .union(Options::ENABLE_TASKLISTS)
    .union(Options::ENABLE_MATH);

const MARKDOWN_DELIMITERS: &[char] = &['*', '_', '~', '\\'];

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

    fn scan(text: &str, growing: bool, previous_count: Option<(u64, u64)>) -> Self {
        let mut scope = Self::default();
        // Only a reference by number reads by its scope.
        if !text.contains('#') {
            return scope;
        }
        let settled = |end: usize| !growing || end < text.len();
        let mut candidates = 0;
        for (range, reference) in references_within(text, 0..text.len(), MARKDOWN_DELIMITERS) {
            match reference.repository {
                Some(repository) if settled(range.end) => {
                    scope.add(repository, Some(reference.number));
                }
                Some(_) => {}
                None => candidates |= count_bit(reference.number),
            }
        }
        (scope.counted, scope.explicit) = previous_count.unwrap_or_else(|| {
            if candidates & 0b11 == 0b11 {
                prose_count(text)
            } else {
                (0, 0)
            }
        });
        for (at, _) in text.match_indices("github.com/") {
            let host_start = text[..at]
                .char_indices()
                .rfind(|&(_, ch)| !(ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-')))
                .map_or(0, |(start, ch)| start + ch.len_utf8());
            let path = &text[at + "github.com/".len()..];
            let path = match &text[host_start..at] {
                "" | "www." => Some(path),
                // The REST API's address of the same pull request or issue.
                "api." => path.strip_prefix("repos/"),
                _ => None,
            };
            if text[..host_start].ends_with("://")
                && let Some(path) = path
                && let Some((repository, number, end)) = repository_path(path)
                && number.is_some()
                && settled(text.len() - path.len() + end)
            {
                scope.add(repository, number);
            }
        }
        // `gh api repos/owner/repo/...` names its repository without a host;
        // without a number, only `gh`'s does, not a directory of that name.
        for (at, _) in text.match_indices("repos/") {
            let path = &text[at + "repos/".len()..];
            if text[..at]
                .chars()
                .next_back()
                .is_none_or(|ch| ch.is_whitespace() || matches!(ch, '"' | '\'' | '`' | '('))
                && let Some((repository, number, end)) = repository_path(path)
                && (number.is_some() || runs_gh(text, at))
                && settled(text.len() - path.len() + end)
            {
                scope.add(repository, number);
            }
        }
        for flag in ["-R", "--repo"] {
            for (at, _) in text.match_indices(flag) {
                let after = &text[at + flag.len()..];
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
                    && let Some((repository, end)) = selector(value)
                    && runs_gh(text, at)
                    && settled(text.len() - value.len() + end)
                {
                    scope.add(repository, None);
                }
            }
        }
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
    for (event, range) in Parser::new_ext(text, MARKDOWN_OPTIONS).into_offset_iter() {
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

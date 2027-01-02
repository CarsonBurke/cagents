//! Naming a command or a skill from the composer.
//!
//! Completion works on the word at the caret, wherever in the draft that is,
//! and choosing a row replaces that word and nothing else. A skill is part of
//! the sentence it is named in, so a reader can name several in one message
//! and go on writing around them; a command is the whole message, so it is
//! offered only where the provider will read it as one.

use cagents::chat::Skill;
use cagents::chat::compose::{COMMAND_SIGIL, bare, invocations, is_name_character, sigil_of};
use cagents_ui_kit::editor_history::{TextChange, native};
use cagents_ui_kit::interaction::selection_offset;
use cosmic::widget::text_editor::{self, Cursor, Position};
use std::borrow::Cow;
use std::cell::Cell;

/// The word being completed: a sigil opening a word, up to the caret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub line: usize,
    /// The byte column of the sigil.
    pub start: usize,
    /// The byte column the word ends at, which may be past the caret when the
    /// reader has gone back into a word to change it.
    pub end: usize,
    pub sigil: char,
    /// What the reader has typed after the sigil, up to the caret.
    pub query: String,
    /// The rest of the name past the caret.
    pub tail: String,
    /// Whether the word is a slash with only whitespace before it in the
    /// whole draft, which is the one place a provider reads a command.
    pub leading: bool,
}

impl Token {
    /// The token the caret is in, or `None` when the reader is not naming
    /// something.
    ///
    /// `line` is the caret's line as the editor holds it, and the caret's
    /// column is a byte offset into it. `earlier_blank` answers whether every
    /// line above it is blank; it is only asked for a slash opening its line,
    /// so the common keystroke reads nothing but the line being typed on.
    pub fn at(
        line: &str,
        caret: Position,
        sigils: &[char],
        earlier_blank: impl FnOnce() -> bool,
    ) -> Option<Self> {
        // A column the editor reports is always on a character boundary; one
        // that is not means the draft changed under it, and there is nothing
        // sensible to complete.
        let before = line.get(..caret.column)?;
        let mut start = 0;
        for (index, character) in before.char_indices().rev() {
            if character.is_whitespace() {
                start = index + character.len_utf8();
                break;
            }
            // A dot goes on, as it may be in a file's name; the word it is in
            // is judged below, once its sigil is known.
            if !is_name_character(character)
                && !matches!(character, '/' | '.')
                && !sigils.contains(&character)
            {
                return None;
            }
        }
        let word = &before[start..];
        let sigil = word.chars().next().filter(|sigil| sigils.contains(sigil))?;
        let query = &word[sigil.len_utf8()..];
        // Anything but a name inside the word makes it a path, an expression
        // or punctuation, `/usr/bin` or `$HOME/x`, rather than a name. A file
        // is named by its path, extension and all.
        let name_character = |character| {
            is_name_character(character) || (sigil == '@' && matches!(character, '/' | '.'))
        };
        if !query.chars().all(name_character) {
            return None;
        }
        // The word runs on past the caret as far as the name does, so a comma
        // or a closing parenthesis after it stays where it is, and so does
        // the full stop of a sentence that ends with a file. A sigil typed
        // just ahead of a word names something of its own, and the word it
        // was typed against stays.
        let after = &line[caret.column..];
        let rest = if query.is_empty() {
            0
        } else {
            let end = after
                .find(|character: char| !name_character(character))
                .unwrap_or(after.len());
            after[..end].trim_end_matches('.').len()
        };
        if after[rest..].starts_with(sigils) {
            return None;
        }
        let leading = sigil == COMMAND_SIGIL && line[..start].trim().is_empty() && earlier_blank();
        Some(Self {
            line: caret.line,
            start,
            end: caret.column + rest,
            sigil,
            query: query.to_owned(),
            tail: after[..rest].to_owned(),
            leading,
        })
    }

    /// Keeps the part of the word past the caret only when the whole word is
    /// still part of a name among `rows`, as when the reader goes back into a
    /// name to change it. Otherwise it is a word of its own the sigil was
    /// typed against, as `/re|please` is, and choosing leaves it be. A file
    /// is part of its path's letters as its search finds them, `s/ch` of
    /// `src/chat.rs`.
    pub fn fit(&mut self, rows: &[Candidate]) {
        if self.tail.is_empty() {
            return;
        }
        let word = format!("{}{}", self.query, self.tail).to_lowercase();
        if !rows.iter().any(|row| {
            row.names().any(|name| name.to_lowercase().contains(&word))
                || opens_any(row.also, &word)
                || (row.kind == Kind::File && finds_path(row.name, &word))
        }) {
            self.end -= self.tail.len();
            self.tail.clear();
        }
    }

    /// Whether the word, with the caret at its end, already sends what
    /// choosing `row` would put there, so there is nothing left for choosing
    /// it to do.
    ///
    /// The word is judged as it is sent: `/commits` goes to Codex as its
    /// `$commits`, and `/review` to OMP as its `/skill:review`. A command in
    /// another case is left to choosing, which spells it as the provider
    /// lists it, and the bare name two skills share is neither of their
    /// links. A file's whole path names it as well with its `@` as without.
    pub fn spells(&self, row: &Candidate, skills: &[Skill]) -> bool {
        self.tail.is_empty()
            && if row.kind == Kind::File {
                self.query == row.name
            } else {
                invocations(&format!("{}{}", self.sigil, self.query), skills)
                    == invocations(&row.insertion, skills)
            }
    }

    /// The selection covering the word, from its sigil to its end, which is
    /// what a chosen row is pasted over.
    pub fn selection(&self) -> Cursor {
        Cursor {
            position: Position {
                line: self.line,
                column: self.end,
            },
            selection: Some(Position {
                line: self.line,
                column: self.start,
            }),
        }
    }
}

/// What a row names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// One of the provider's commands, which the provider reads only as the
    /// whole of a message.
    Command,
    /// A skill, which the provider reads anywhere in a message.
    Skill,
    File,
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    pub static FILE_MATCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Fuzzy subsequence matching preserves path boundaries in the inserted name.
#[cfg(test)]
fn files<'a>(paths: &'a [String], query: &str) -> Vec<Candidate<'a>> {
    file_candidates(paths, &file_matches(paths, query))
}

/// Whether the lowercased `query` finds `path`, as [`file_matches`] does: its
/// letters are in it, in their order.
fn finds_path(path: &str, query: &str) -> bool {
    let path = path.to_lowercase();
    let mut path = path.chars();
    query
        .chars()
        .all(|character| path.any(|held| held == character))
}

/// The best matching paths, in the order shown by the completion list.
pub fn file_matches(paths: &[String], query: &str) -> Vec<usize> {
    const LIMIT: usize = 100;
    #[cfg(any(test, feature = "test-support"))]
    FILE_MATCHES.with(|count| count.set(count.get() + 1));

    struct Ranked<'a> {
        gaps: usize,
        index: usize,
        path: &'a str,
    }
    impl PartialEq for Ranked<'_> {
        fn eq(&self, other: &Self) -> bool {
            self.cmp(other) == std::cmp::Ordering::Equal
        }
    }
    impl Eq for Ranked<'_> {}
    impl PartialOrd for Ranked<'_> {
        fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
            Some(self.cmp(other))
        }
    }
    impl Ord for Ranked<'_> {
        fn cmp(&self, other: &Self) -> std::cmp::Ordering {
            self.gaps
                .cmp(&other.gaps)
                .then_with(|| self.path.len().cmp(&other.path.len()))
                .then_with(|| self.path.cmp(other.path))
                .then_with(|| self.index.cmp(&other.index))
        }
    }

    let mut top = std::collections::BinaryHeap::<Ranked<'_>>::with_capacity(LIMIT);
    if query.is_empty() {
        for (index, path) in paths.iter().enumerate() {
            let candidate = Ranked {
                gaps: 0,
                index,
                path: path.as_str(),
            };
            if top.len() < LIMIT {
                top.push(candidate);
            } else if let Some(worst) = top.peek()
                && candidate < *worst
            {
                top.pop();
                top.push(candidate);
            }
        }
        return top
            .into_sorted_vec()
            .into_iter()
            .map(|entry| entry.index)
            .collect();
    }

    let query = query.to_lowercase();
    let query_ascii = query.is_ascii();
    let query_bytes = query.as_bytes();

    for (index, path) in paths.iter().enumerate() {
        let max_gaps = if top.len() == LIMIT {
            let worst = top.peek().expect("bounded top heap");
            if worst.gaps == 0
                && (path.len() > worst.path.len()
                    || (path.len() == worst.path.len() && path.as_str() >= worst.path))
            {
                continue;
            }
            worst.gaps
        } else {
            usize::MAX
        };
        let gaps = if query_ascii {
            match_ascii_query(path, query_bytes, max_gaps)
        } else {
            match_unicode_query(path, &query, max_gaps)
        };
        let Some(gaps) = gaps else {
            continue;
        };
        let candidate = Ranked {
            gaps,
            index,
            path: path.as_str(),
        };
        if top.len() < LIMIT {
            top.push(candidate);
        } else if let Some(worst) = top.peek()
            && candidate < *worst
        {
            top.pop();
            top.push(candidate);
        }
    }
    top.into_sorted_vec()
        .into_iter()
        .map(|entry| entry.index)
        .collect()
}

fn match_ascii_query(path: &str, query_bytes: &[u8], max_gaps: usize) -> Option<usize> {
    let mut qi = 0usize;
    let mut gaps = 0usize;
    for (pos, &byte) in path.as_bytes().iter().enumerate() {
        if byte < 0x80 {
            if byte.to_ascii_lowercase() == query_bytes[qi] {
                qi += 1;
                if qi == query_bytes.len() {
                    return Some(gaps);
                }
            } else {
                gaps += 1;
                if gaps > max_gaps {
                    return None;
                }
            }
        } else {
            let lower = path[pos..].to_lowercase();
            let mut target = char::from(query_bytes[qi]);
            for character in lower.chars() {
                if character == target {
                    qi += 1;
                    if qi == query_bytes.len() {
                        return Some(gaps);
                    }
                    target = char::from(query_bytes[qi]);
                } else {
                    gaps += 1;
                    if gaps > max_gaps {
                        return None;
                    }
                }
            }
            return None;
        }
    }
    None
}

fn match_unicode_query(path: &str, query: &str, max_gaps: usize) -> Option<usize> {
    if path.is_ascii() {
        return None;
    }
    let lower = path.to_lowercase();
    let mut remaining = query.chars();
    let mut next = remaining.next();
    let mut gaps = 0usize;
    for character in lower.chars() {
        if next == Some(character) {
            next = remaining.next();
            if next.is_none() {
                return Some(gaps);
            }
        } else {
            gaps += 1;
            if gaps > max_gaps {
                return None;
            }
        }
    }
    None
}

pub fn file_candidates<'a>(paths: &'a [String], indices: &[usize]) -> Vec<Candidate<'a>> {
    indices
        .iter()
        .map(|&index| Candidate {
            kind: Kind::File,
            name: &paths[index],
            also: &[],
            insertion: Cow::Borrowed(&paths[index]),
            description: "",
        })
        .collect()
}

/// One row of the completion list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate<'a> {
    pub kind: Kind,
    /// The name the row is matched by.
    pub name: &'a str,
    /// What else people call what it leads to, as they would read it.
    pub also: &'static [&'static str],
    /// What the row puts in the draft. A path-qualified Codex skill is shown
    /// by name in the picker while retaining its exact insertion text.
    pub insertion: Cow<'a, str>,
    pub description: &'a str,
}

impl<'a> Candidate<'a> {
    pub fn label(&self) -> Cow<'a, str> {
        if self.kind == Kind::Skill && self.insertion.starts_with("[$") {
            Cow::Owned(format!("${}", self.name))
        } else {
            self.insertion.clone()
        }
    }

    /// The invocation without its sigil, as `skill:review` is OMP's
    /// `/skill:review`; `None` for a link.
    fn bare(&self) -> Option<&str> {
        bare(&self.insertion)
    }

    /// Every name the row is matched by: its own, and the provider's
    /// spelling of it when that differs.
    fn names(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.name).chain(self.bare().filter(|bare| *bare != self.name))
    }
}

/// How many letters it takes to find a row by another of its names, so that
/// one or two do not list it beneath everything they already find.
const OTHER_NAME_LETTERS: usize = 3;

/// Whether `query` opens one of `also`, by its letters alone: a word after a
/// slash can hold neither the spaces nor the apostrophe such a name may have.
fn opens_any(also: &[&str], query: &str) -> bool {
    let letters = |text: &str| -> String {
        text.chars()
            .filter(|character| character.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    };
    if also.is_empty() {
        return false;
    }
    let query = letters(query);
    query.chars().count() >= OTHER_NAME_LETTERS
        && also.iter().any(|name| letters(name).starts_with(&query))
}

/// The sigils that open a completion for this provider: the command slash,
/// and whatever the provider spells its skills with.
pub fn sigils(skills: &[Skill]) -> Vec<char> {
    let mut sigils = vec![COMMAND_SIGIL, '@'];
    for skill in skills {
        if let Some(sigil) = sigil_of(&skill.invocation)
            && !sigils.contains(&sigil)
        {
            sigils.push(sigil);
        }
    }
    sigils
}

/// The rows offered for `token`, best first.
///
/// A name the query spells out is ranked first, then one the query opens, then
/// one that merely contains it, since that is the order a reader typing from
/// memory means them in; within a rank the provider's own order is kept. A
/// command found only by another of its names comes last.
/// Matching ignores case, because a reader completing is not thinking about
/// how the author capitalized a name.
///
/// `commands` supplies the provider's and the application's commands in
/// display order. It is only evaluated in a position that accepts a command.
/// `also` answers what else the command of a name is found by.
pub fn candidates<'a, Commands>(
    skills: &'a [Skill],
    token: &Token,
    also: impl Fn(&str) -> &'static [&'static str],
    commands: impl FnOnce() -> Commands,
) -> Vec<Candidate<'a>>
where
    Commands: IntoIterator<Item = (&'a str, &'a str)>,
{
    let query = token.query.to_lowercase();
    let rank = |name: &str| {
        let name = name.to_lowercase();
        if name == query {
            Some(0)
        } else if name.starts_with(&query) {
            Some(1)
        } else if name.contains(&query) {
            Some(2)
        } else {
            None
        }
    };
    let mut ranked: Vec<(u8, Candidate<'a>)> = Vec::new();
    // A command is only a command at the head of a message; offered anywhere
    // else it would be sent as words the provider does not act on.
    let mut commanded: Vec<&str> = Vec::new();
    if token.sigil == COMMAND_SIGIL && token.leading {
        for (name, description) in commands() {
            commanded.push(name);
            let also = also(name);
            let rank = rank(name).or_else(|| opens_any(also, &query).then_some(3));
            if let Some(rank) = rank {
                ranked.push((
                    rank,
                    Candidate {
                        kind: Kind::Command,
                        name,
                        also,
                        insertion: Cow::Owned(format!("{COMMAND_SIGIL}{name}")),
                        description,
                    },
                ));
            }
        }
    }
    for skill in skills {
        // The slash reaches every skill, because it is how a reader arriving
        // from any agent asks for one; the provider's own sigil reaches only
        // its own skills.
        if token.sigil != COMMAND_SIGIL && sigil_of(&skill.invocation) != Some(token.sigil) {
            continue;
        }
        // A skill sharing its `/name` with a command, as Antigravity's
        // `/browser` skill does its command, would run the command from the
        // head of a message, so only the command is offered there.
        if skill
            .invocation
            .strip_prefix(COMMAND_SIGIL)
            .is_some_and(|name| {
                commanded.iter().any(|command| {
                    command
                        .trim_start_matches(COMMAND_SIGIL)
                        .eq_ignore_ascii_case(name)
                })
            })
        {
            continue;
        }
        // A skill is also found by the provider's own spelling of it, so a
        // reader typing OMP's `/skill:re` still gets `/skill:review`.
        let spelled = bare(&skill.invocation)
            .filter(|bare| *bare != skill.name)
            .and_then(&rank);
        if let Some(rank) = rank(&skill.name).into_iter().chain(spelled).min() {
            let linked = skill.invocation.starts_with("[$");
            let unique = skills
                .iter()
                .filter(|other| other.name == skill.name)
                .nth(1)
                .is_none();
            ranked.push((
                rank,
                Candidate {
                    kind: Kind::Skill,
                    name: &skill.name,
                    also: &[],
                    // Keep the exact linked path in the catalog for sending,
                    // while a unique skill can be selected by its short name.
                    insertion: if linked && unique {
                        Cow::Owned(format!("${}", skill.name))
                    } else {
                        Cow::Borrowed(&skill.invocation)
                    },
                    description: &skill.description,
                },
            ));
        }
    }
    ranked.sort_by_key(|(rank, _)| *rank);
    ranked.into_iter().map(|(_, candidate)| candidate).collect()
}

/// Puts `insertion` over `token` as one edit and leaves the caret after it,
/// ready for the rest of the sentence.
///
/// A space follows the name, so the reader can go on writing and a word the
/// sigil was typed against is not run into it. Mid-sentence the caret steps
/// over the space already there rather than doubling it, and punctuation
/// right after the word stays against it. Answers the measured edit, for the
/// composer's undo history.
pub fn apply(
    composer: &mut text_editor::Content<cosmic::Renderer>,
    token: &Token,
    insertion: &str,
) -> Option<TextChange> {
    let next = composer
        .line(token.line)
        .and_then(|line| line.text.get(token.end..)?.chars().next());
    let text = match next {
        Some(next) if !is_name_character(next) => insertion.to_owned(),
        _ => format!("{insertion} "),
    };
    composer.move_to(token.selection());
    let change = native::edit(
        composer,
        text_editor::Edit::Paste(std::sync::Arc::new(text)),
    );
    if next.is_some_and(char::is_whitespace) {
        composer.perform(text_editor::Action::Move(text_editor::Motion::Right));
    }
    change
}

/// Where the keyboard is in the completion list, and whether the reader sent
/// it away.
#[derive(Debug, Default)]
pub struct State {
    /// The highlighted row, which Enter and Tab choose.
    pub highlighted: usize,
    /// Where the word Escape dismissed the list for starts, as its line and
    /// byte column. The list stays away while the reader moves about that
    /// word, and returns once they type.
    pub dismissed: Option<(usize, usize)>,
    /// Whether the reader has moved the highlight since the list opened,
    /// which makes Enter a choice even before anything follows the sigil.
    pub browsed: bool,
    /// How far the list is scrolled, so moving the highlight can keep its row
    /// in view. Updated directly by the scroll tracker without emitting
    /// messages on every scroll step.
    offset: Cell<f32>,
}

impl State {
    /// How far the completion list is currently scrolled.
    pub fn offset(&self) -> f32 {
        self.offset.get()
    }

    /// Sets the tracked scroll offset directly.
    pub fn set_offset(&self, offset: f32) {
        self.offset.set(offset);
    }

    /// Replaces the tracked scroll offset and returns the previous value.
    pub fn replace_offset(&self, offset: f32) -> f32 {
        self.offset.replace(offset)
    }

    /// Shared cell written by [`cagents_ui_kit::interaction::track_scroll_y`].
    pub fn offset_cell(&self) -> &Cell<f32> {
        &self.offset
    }

    /// Starts the list again from its first row, after a keystroke that may
    /// have changed the word at the caret. An edit also brings back a list
    /// Escape sent away. Returns whether the list has to scroll back up.
    pub fn restart(&mut self, edited: bool) -> bool {
        self.highlighted = 0;
        self.browsed = false;
        if edited {
            self.dismissed = None;
        }
        self.offset.replace(0.0) > 0.0
    }

    /// Whether Enter chooses `highlighted` for `token`, rather than doing
    /// what it does in the editor: sending, or starting a new line.
    ///
    /// Enter must never change words the reader meant to send. A name
    /// already spelled out is sent, so a reader typing `/clear` from memory
    /// needs one Enter, not two. Until the reader looks into the list, Enter
    /// chooses only a name the word opens: a message ending in a bare "/" or
    /// "$", or in "see /docs", is sent as written rather than completed to
    /// the first name or to one that merely contains the word. So is one that
    /// ends in "see @README.", whose dot can be the sentence's own.
    pub fn enter_chooses(&self, token: &Token, highlighted: &Candidate, skills: &[Skill]) -> bool {
        let query = token.query.to_lowercase();
        !token.spells(highlighted, skills)
            && (self.browsed
                || (!query.is_empty()
                    && !(token.tail.is_empty() && query.ends_with('.'))
                    && (highlighted
                        .names()
                        .any(|name| name.to_lowercase().starts_with(&query))
                        || opens_any(highlighted.also, &query))))
    }

    /// Moves the highlight one row among `count`, wrapping at either end, and
    /// returns the offset that brings its row into a `viewport` of rows
    /// `row` tall when the list has to scroll for it, clear of the list's
    /// overflow fade.
    pub fn step(
        &mut self,
        down: bool,
        count: usize,
        row: f32,
        viewport: f32,
        inset: f32,
    ) -> Option<f32> {
        if count == 0 {
            return None;
        }
        self.browsed = true;
        let current = self.highlighted.min(count - 1);
        self.highlighted = if down {
            (current + 1) % count
        } else {
            (current + count - 1) % count
        };
        let top = inset + self.highlighted as f32 * row;
        let content = count as f32 * row + 2.0 * inset;
        let current_offset = self.offset.get();
        let offset = selection_offset(top, row, viewport, content, current_offset);
        if offset == current_offset {
            return None;
        }
        self.offset.set(offset);
        Some(offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cagents::chat::{SlashCommand, Snapshot};

    #[test]
    fn file_mentions_fuzzy_match_paths_and_replace_only_the_token() {
        let paths = vec![
            "src/app/chat_ui.rs".to_owned(),
            "src/chat.rs".to_owned(),
            "docs/guide.md".to_owned(),
        ];
        let candidates = files(&paths, "s/ch");
        assert_eq!(candidates.first().unwrap().name, "src/chat.rs");
        assert!(candidates.iter().all(|row| row.kind == Kind::File));
        assert!(files(&paths, "missing").is_empty());
        let token = Token::at(
            "read @src/ch carefully",
            Position {
                line: 0,
                column: 12,
            },
            &['@'],
            || false,
        )
        .unwrap();
        assert_eq!(
            (token.start, token.end, token.query.as_str()),
            (5, 12, "src/ch")
        );
    }

    /// The file at `|` in `draft`, chosen as `chosen` from `paths`, and how
    /// the draft then reads.
    fn chosen_file(draft: &str, paths: &[&str], chosen: &str) -> Option<String> {
        let paths: Vec<String> = paths.iter().map(|path| (*path).to_owned()).collect();
        let (draft, at) = marked(draft);
        let mut token = token_in(&draft, at, &['/', '@'])?;
        let rows = files(&paths, &token.query);
        token.fit(&rows);
        let row = rows.iter().find(|row| row.name == chosen)?;
        let mut composer = text_editor::Content::with_text(&draft);
        apply(&mut composer, &token, &row.insertion).expect("the name is put in");
        Some(composer.text())
    }

    /// A file's extension is typed like the rest of its path, and a folder's
    /// name can open with a dot.
    #[test]
    fn a_file_is_named_through_its_dots() {
        let paths = ["Cargo.toml", "Cargo.lock", ".github/ci.yml", "src/main.rs"];
        for (draft, chosen, reads) in [
            ("see @Cargo.t|", "Cargo.toml", "see Cargo.toml "),
            ("see @Cargo.|", "Cargo.lock", "see Cargo.lock "),
            ("@.git|", ".github/ci.yml", ".github/ci.yml "),
            // Back inside the name, all of it is replaced.
            (
                "see @src/ma|in.rs now",
                "src/main.rs",
                "see src/main.rs now",
            ),
            ("see @s/ma|n.rs now", "src/main.rs", "see src/main.rs now"),
            // The sentence's own full stop stays, before it and after.
            ("see @src/ma|in.rs.", "src/main.rs", "see src/main.rs."),
            (
                "see @src/main|. Then",
                "src/main.rs",
                "see src/main.rs. Then",
            ),
            // A word the file is typed against is the reader's.
            ("see @src/ma|then", "src/main.rs", "see src/main.rs then"),
        ] {
            assert_eq!(
                chosen_file(draft, &paths, chosen).as_deref(),
                Some(reads),
                "{draft:?}"
            );
        }
        // Enter sends a path typed in full, and completes one that isn't. A
        // dot last may end the sentence, which is sent as it is.
        let paths = paths.map(str::to_owned);
        for (draft, chooses) in [
            ("see @src/main.rs|", false),
            ("see @src/main.r|", true),
            ("see @Cargo.|", false),
        ] {
            let (draft, at) = marked(draft);
            let token = token_in(&draft, at, &['/', '@']).expect("a file");
            let rows = files(&paths, &token.query);
            assert_eq!(
                State::default().enter_chooses(&token, &rows[0], &[]),
                chooses,
                "{draft:?}"
            );
        }
        // An address isn't a file, and only a file has dots in its name.
        for draft in ["me@example.com|", "/review.x|", "1.5|"] {
            let (draft, at) = marked(draft);
            assert_eq!(token_in(&draft, at, &['/', '@']), None, "{draft:?}");
        }
    }

    fn reference_files<'a>(paths: &'a [String], query: &str) -> Vec<Candidate<'a>> {
        let query = query.to_lowercase();
        let mut matches = paths
            .iter()
            .filter_map(|path| {
                let lower = path.to_lowercase();
                let mut remaining = query.chars();
                let mut next = remaining.next();
                let mut gaps = 0usize;
                for character in lower.chars() {
                    if next == Some(character) {
                        next = remaining.next();
                    } else if next.is_some() {
                        gaps += 1;
                    }
                }
                next.is_none().then_some((gaps, path))
            })
            .collect::<Vec<_>>();
        matches.sort_by(|(a, path_a), (b, path_b)| {
            a.cmp(b)
                .then_with(|| path_a.len().cmp(&path_b.len()))
                .then_with(|| path_a.cmp(path_b))
        });
        matches
            .into_iter()
            .take(100)
            .map(|(_, path)| Candidate {
                kind: Kind::File,
                name: path,
                also: &[],
                insertion: Cow::Borrowed(path),
                description: "",
            })
            .collect()
    }

    #[test]
    fn file_matches_keep_the_full_sort_order_and_cap() {
        let mut paths: Vec<String> = (0..500)
            .rev()
            .map(|index| format!("src/main_{index:03}.rs"))
            .collect();
        paths.extend(
            [
                "docs/ΟΣ/Kelvin\u{212A}.md",
                "src/Straße.rs",
                "src/main_000.rs",
                "src/main_099.rs",
                "src/MAIN.rs",
                "assets/src/map.rs",
                "s-r-c/main.rs",
                "k",
                "docs/İstanbul.md",
            ]
            .map(str::to_owned),
        );
        for query in ["", "s", "src/ma", "ος", "k"] {
            assert_eq!(
                files(&paths, query),
                reference_files(&paths, query),
                "{query:?}"
            );
        }
        assert_eq!(files(&paths, "").len(), 100);
    }

    #[test]
    fn ascii_paths_match_like_unicode_lowercase() {
        let paths = [
            "SRC/MAIN.RS",
            "KEYS.md",
            "docs/Makefile",
            "k",
            "aK",
            "README.md",
        ]
        .map(str::to_owned);
        for query in ["", "s", "SRC/MA", "k", "\u{212A}", "ος"] {
            assert_eq!(
                files(&paths, query),
                reference_files(&paths, query),
                "{query:?}"
            );
        }
    }

    #[test]
    fn file_matches_empty_query_and_unicode_early_exit_match_reference() {
        let mut paths: Vec<String> = (0..600)
            .map(|i| format!("crates/module_{:03}/src/component_{:03}.rs", i % 37, i))
            .collect();
        paths.extend(
            [
                "a.rs",
                "a.rs",
                "z/short.rs",
                "src/café/main.rs",
                "docs/İstanbul/index.md",
                "docs/ΟΣ/Kelvin\u{212A}.md",
                "src/Straße/path_with_very_long_tail_after_match_0123456789.rs",
            ]
            .map(str::to_owned),
        );
        for query in [
            "", "a", "s/c", "cafe", "café", "i", "k", "ος", "ss", "missing",
        ] {
            assert_eq!(
                files(&paths, query),
                reference_files(&paths, query),
                "query={query:?}"
            );
        }
    }

    fn caret(line: usize, column: usize) -> Position {
        Position { line, column }
    }

    /// The token at `caret` in `draft`, found as the composer finds it.
    fn token_in(draft: &str, caret: Position, sigils: &[char]) -> Option<Token> {
        let lines: Vec<&str> = draft.split('\n').collect();
        Token::at(lines.get(caret.line)?, caret, sigils, || {
            lines[..caret.line]
                .iter()
                .all(|line| line.trim().is_empty())
        })
    }

    fn token(draft: &str, caret: Position) -> Option<Token> {
        token_in(draft, caret, &['/', '$'])
    }

    /// The caret placed where `|` is in `draft`, and the draft without it.
    fn marked(draft: &str) -> (String, Position) {
        let (before, after) = draft.split_once('|').expect("a caret mark");
        let line = before.matches('\n').count();
        let column = before.len() - before.rfind('\n').map_or(0, |index| index + 1);
        (format!("{before}{after}"), caret(line, column))
    }

    fn snapshot() -> Snapshot {
        Snapshot {
            commands: vec![
                SlashCommand {
                    name: "clear".into(),
                    description: "Start over".into(),
                },
                SlashCommand {
                    name: "review".into(),
                    description: "Review the diff".into(),
                },
            ],
            skills: vec![
                Skill {
                    name: "commits".into(),
                    description: "Write commits".into(),
                    invocation: "/commits".into(),
                },
                Skill {
                    name: "pr-review".into(),
                    description: "Review a pull request".into(),
                    invocation: "/pr-review".into(),
                },
            ],
            ..Snapshot::default()
        }
    }

    fn candidates<'a>(snapshot: &'a Snapshot, token: &Token) -> Vec<Candidate<'a>> {
        super::candidates(
            &snapshot.skills,
            token,
            |_| &[],
            || {
                snapshot
                    .commands
                    .iter()
                    .map(|command| (command.name.as_str(), command.description.as_str()))
            },
        )
    }

    fn insertions(snapshot: &Snapshot, draft: &str) -> Vec<String> {
        let (draft, caret) = marked(draft);
        let token = token_in(&draft, caret, &sigils(&snapshot.skills)).expect("a token");
        candidates(snapshot, &token)
            .into_iter()
            .map(|row| row.insertion.into_owned())
            .collect()
    }

    #[test]
    fn the_word_at_the_caret_is_completed_wherever_it_is() {
        let (draft, at) = marked("please /rev| the diff");
        let found = token(&draft, at).expect("a token mid-sentence");
        assert_eq!((found.start, found.end), (7, 11));
        assert_eq!(found.query, "rev");
        assert!(!found.leading);

        // Back inside a word, the whole word is replaced, not just its head.
        let (draft, at) = marked("/re|view later");
        let found = token(&draft, at).expect("a token under the caret");
        assert_eq!((found.start, found.end, found.query.as_str()), (0, 7, "re"));
        assert!(found.leading);

        // Blank lines ahead of a word still leave it at the head of the message.
        let (draft, at) = marked("\n  \n  /cl|");
        assert!(token(&draft, at).expect("a token").leading);
        let (draft, at) = marked("context\n/cl|");
        assert!(!token(&draft, at).expect("a token").leading);
        // Only a slash opens a command, wherever it is.
        let (draft, at) = marked("$cl|");
        assert!(!token(&draft, at).expect("a token").leading);

        // The word ends where the name does, so punctuation after it stays.
        let (draft, at) = marked("try /com|mits, then");
        let found = token(&draft, at).expect("a token before a comma");
        assert_eq!(&draft[found.start..found.end], "/commits");
    }

    #[test]
    fn words_that_are_not_names_open_nothing() {
        for draft in [
            "plain|",
            "src/li|b.rs",
            "/usr/bi|n",
            "echo $HOME/x|",
            "a /skill |",
            "/co|mmits/src",
            "(/co|)",
            "",
        ] {
            let (draft, at) = if draft.contains('|') {
                marked(draft)
            } else {
                (draft.to_owned(), caret(0, 0))
            };
            assert_eq!(token(&draft, at), None, "{draft:?}");
        }
        // A column the editor could not have reported is not trusted.
        assert_eq!(token("é/x", caret(0, 1)), None);
        assert_eq!(token("/x", caret(1, 0)), None);
    }

    #[test]
    fn multibyte_text_around_the_word_keeps_byte_columns_right() {
        let (draft, at) = marked("naïve\u{a0}/cö|mm\u{3000}rest");
        let found = token(&draft, at).expect("a token after a no-break space");
        assert_eq!(&draft[found.start..found.end], "/cömm");
        assert_eq!(found.query, "cö");
    }

    #[test]
    fn commands_are_offered_only_at_the_head_of_a_message() {
        let snapshot = snapshot();
        assert_eq!(
            insertions(&snapshot, "/|"),
            ["/clear", "/review", "/commits", "/pr-review"]
        );
        // Mid-message a command would be sent as words; a skill still works.
        assert_eq!(insertions(&snapshot, "then /|"), ["/commits", "/pr-review"]);
        // A second skill after a leading one, as in `/commits /pr-review`.
        assert_eq!(
            insertions(&snapshot, "/commits /|"),
            ["/commits", "/pr-review"]
        );
        // A skill sharing a command's name would run the command at the head
        // of a message, so it is offered only past the head.
        let mut shared = snapshot.clone();
        shared.skills[0].name = "review".into();
        shared.skills[0].invocation = "/review".into();
        let rows = |draft| {
            let (draft, at) = marked(draft);
            let token = token(&draft, at).expect("a token");
            candidates(&shared, &token)
                .into_iter()
                .filter(|row| row.insertion == "/review")
                .map(|row| row.kind)
                .collect::<Vec<_>>()
        };
        assert_eq!(rows("/rev|"), [Kind::Command]);
        assert_eq!(rows("then /rev|"), [Kind::Skill]);
        // A name the query opens ranks above one that merely contains it.
        assert_eq!(insertions(&snapshot, "/REV|"), ["/review", "/pr-review"]);
        // A name spelled out ranks above longer ones it opens, so Enter on it
        // sends rather than completing to one of them.
        let mut snapshot = snapshot;
        snapshot.skills[0].name = "review-fast".into();
        snapshot.skills[0].invocation = "/review-fast".into();
        snapshot.commands[1].name = "review-all".into();
        snapshot.skills[1].name = "review".into();
        snapshot.skills[1].invocation = "/review".into();
        assert_eq!(
            insertions(&snapshot, "/review|"),
            ["/review", "/review-all", "/review-fast"]
        );
    }

    /// OMP invokes a skill as `/skill:name`, so a reader typing that finds it
    /// as well as one typing its bare name.
    #[test]
    fn a_skill_is_found_by_the_provider_spelling_of_it() {
        let snapshot = Snapshot {
            skills: vec![Skill {
                name: "review".into(),
                description: String::new(),
                invocation: "/skill:review".into(),
            }],
            ..Snapshot::default()
        };
        assert_eq!(insertions(&snapshot, "/skill:re|"), ["/skill:review"]);
        assert_eq!(insertions(&snapshot, "then /rev|"), ["/skill:review"]);
        assert_eq!(
            invocations("/review then /skill:review", &snapshot.skills),
            "/skill:review then /skill:review"
        );
        // Back inside the provider's spelling, the whole word is replaced.
        let (draft, at) = marked("/skill:re|view");
        let mut found = token(&draft, at).expect("a token");
        found.fit(&candidates(&snapshot, &found));
        assert_eq!(&draft[found.start..found.end], "/skill:review");
    }

    #[test]
    fn the_provider_sigil_reaches_only_its_own_skills() {
        let snapshot = Snapshot {
            skills: vec![Skill {
                name: "commits".into(),
                description: String::new(),
                invocation: "$commits".into(),
            }],
            ..Snapshot::default()
        };
        assert_eq!(sigils(&snapshot.skills), ['/', '@', '$']);
        assert_eq!(insertions(&snapshot, "use $co|"), ["$commits"]);
        // The slash names a skill in the provider's own spelling.
        assert_eq!(insertions(&snapshot, "/c|"), ["$commits"]);
    }

    /// Two Codex skills sharing a name are each invoked by their path, and
    /// the provider's sigil still reaches both.
    #[test]
    fn skills_sharing_a_name_are_offered_by_their_links() {
        let snapshot = Snapshot {
            skills: vec![
                Skill {
                    name: "lint".into(),
                    description: "user · Lint".into(),
                    invocation: "[$lint](/home/u/.codex/skills/lint/SKILL.md)".into(),
                },
                Skill {
                    name: "lint".into(),
                    description: "repo · Lint".into(),
                    invocation: "[$lint](/repo/.codex/skills/lint/SKILL.md)".into(),
                },
            ],
            ..Snapshot::default()
        };
        assert_eq!(sigils(&snapshot.skills), ['/', '@', '$']);
        assert_eq!(
            insertions(&snapshot, "then $li|"),
            [
                "[$lint](/home/u/.codex/skills/lint/SKILL.md)",
                "[$lint](/repo/.codex/skills/lint/SKILL.md)"
            ]
        );
        // A slash names neither, since it could mean either.
        assert!(matches!(
            invocations("run /lint", &snapshot.skills),
            Cow::Borrowed(_)
        ));
        // A link spelled out in the draft is left exactly as it is.
        let linked = "run [$lint](/repo/.codex/skills/lint/SKILL.md) now";
        assert!(matches!(
            invocations(linked, &snapshot.skills),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn a_unique_linked_skill_uses_a_short_draft_and_exact_sent_path() {
        let path = "[$steward-pr](/home/u/skills/steward-pr/SKILL.md)";
        let snapshot = Snapshot {
            skills: vec![Skill {
                name: "steward-pr".into(),
                description: "Own a pull request".into(),
                invocation: path.into(),
            }],
            ..Snapshot::default()
        };
        assert_eq!(insertions(&snapshot, "$ste|"), ["$steward-pr"]);
        assert_eq!(
            invocations("Use $steward-pr now", &snapshot.skills),
            format!("Use {path} now")
        );
        let (text, at) = marked("$steward-pr|");
        let row = candidates(&snapshot, &token(&text, at).unwrap()).remove(0);
        assert!(token(&text, at).unwrap().spells(&row, &snapshot.skills));
    }

    fn apply_at(draft: &str, insertion: &str) -> (String, Position) {
        let (draft, at) = marked(draft);
        let mut composer = text_editor::Content::with_text(&draft);
        composer.move_to(Cursor {
            position: at,
            selection: None,
        });
        let mut found = token(&composer.text(), at).expect("a token");
        let snapshot = snapshot();
        found.fit(&candidates(&snapshot, &found));
        let _ = apply(&mut composer, &found, insertion);
        (composer.text(), composer.cursor().position)
    }

    /// Choosing a row changes the word being typed and nothing else, so
    /// several skills can be named in one message around its prose.
    #[test]
    fn choosing_replaces_only_the_word_and_keeps_the_draft() {
        assert_eq!(
            apply_at("/comm|", "/commits"),
            ("/commits ".into(), caret(0, 9))
        );
        assert_eq!(
            apply_at("please /comm| and push", "/commits"),
            ("please /commits and push".into(), caret(0, 16))
        );
        assert_eq!(
            apply_at("first line\nthen /re|view it", "/pr-review"),
            ("first line\nthen /pr-review it".into(), caret(1, 16))
        );
        assert_eq!(
            apply_at("quoted\u{a0}$co|", "$commits"),
            ("quoted\u{a0}$commits ".into(), caret(0, 17))
        );
        assert_eq!(
            apply_at("try /comm|its, then", "/commits"),
            ("try /commits, then".into(), caret(0, 12))
        );
        // A slash typed against a word leaves the word to follow the name.
        assert_eq!(
            apply_at("/|please look", "/review"),
            ("/review please look".into(), caret(0, 8))
        );
        assert_eq!(
            apply_at("/re|please look", "/review"),
            ("/review please look".into(), caret(0, 8))
        );

        // A second skill after the first leaves the first where it was.
        let (draft, _) = apply_at("run /comm|", "/commits");
        let (draft, _) = apply_at(&format!("{draft}then /pr|"), "/pr-review");
        assert_eq!(draft, "run /commits then /pr-review ");
    }

    #[test]
    fn highlight_reveal_accounts_for_scrolling_padding() {
        let mut state = State::default();
        // The last row and the first reveal their end of the list, inset and
        // all: nothing lies beyond them to fade.
        assert_eq!(state.step(false, 10, 28.0, 92.0, 4.0), Some(196.0));
        assert_eq!(state.step(true, 10, 28.0, 92.0, 4.0), Some(0.0));
        assert_eq!(state.step(true, 10, 28.0, 92.0, 4.0), None);
    }

    #[test]
    fn the_highlight_wraps_and_keeps_its_row_in_view() {
        let mut state = State::default();
        // Up from the first row wraps to the last, scrolling it into view.
        assert_eq!(state.step(false, 10, 28.0, 84.0, 0.0), Some(196.0));
        assert_eq!(state.highlighted, 9);
        // Down from the last wraps to the first, back at the top.
        assert_eq!(state.step(true, 10, 28.0, 84.0, 0.0), Some(0.0));
        assert_eq!(state.highlighted, 0);
        // Moving within the rows clear of the fade does not scroll.
        assert_eq!(state.step(true, 10, 28.0, 84.0, 0.0), None);
        // A row reaching the faded bottom edge scrolls up with it, keeping the
        // fade's depth of the next row in view below.
        assert_eq!(state.step(true, 10, 28.0, 84.0, 0.0), Some(24.0));
        assert_eq!(state.step(true, 10, 28.0, 84.0, 0.0), Some(52.0));
        assert_eq!(state.highlighted, 3);

        state.dismissed = Some((0, 0));
        assert!(state.restart(false));
        assert_eq!(state.highlighted, 0);
        assert!(!state.browsed);
        assert!(
            state.dismissed.is_some(),
            "moving the caret keeps Escape's word"
        );
        assert!(!state.restart(true));
        assert!(state.dismissed.is_none(), "typing brings the list back");
    }

    /// Enter goes to the list only while choosing still does something, and
    /// never rewrites words the reader meant to send: a name typed out in
    /// full sends in one keystroke, and a sentence ending in a bare sigil or
    /// in a word only contained in a name is sent as written.
    #[test]
    fn enter_chooses_only_a_name_the_word_opens() {
        let mut state = State::default();
        let at = |draft: &str| {
            let (draft, at) = marked(draft);
            token(&draft, at).expect("a token")
        };
        let row = |kind, name: &'static str, insertion: &'static str| Candidate {
            kind,
            name,
            also: &[],
            insertion: Cow::Borrowed(insertion),
            description: "",
        };
        let skill = |name: &str, invocation: &str| Skill {
            name: name.into(),
            description: String::new(),
            invocation: invocation.into(),
        };
        let clear = row(Kind::Command, "clear", "/clear");
        let codex = [
            skill("commits", "$commits"),
            skill("Commits", "$Commits"),
            skill("lint", "[$lint](/home/lint/SKILL.md)"),
            skill("lint", "[$lint](/repo/lint/SKILL.md)"),
        ];
        let commits = row(Kind::Skill, "commits", "$commits");
        assert!(state.enter_chooses(&at("/cle|"), &clear, &codex));
        assert!(!state.enter_chooses(&at("/clear|"), &clear, &codex));
        // A command in another case is chosen, which spells it as the
        // provider lists it.
        assert!(state.enter_chooses(&at("/CLEAR|"), &clear, &codex));
        // Codex is sent `$commits` for a slash, so the slash spelling is whole.
        assert!(!state.enter_chooses(&at("use /commits|"), &commits, &codex));
        // Of two skills whose names differ only in case, each spelling names
        // its own, and another names neither.
        assert!(state.enter_chooses(&at("$Commits|"), &commits, &codex));
        assert!(state.enter_chooses(&at("$COMMITS|"), &commits, &codex));
        // Back inside a whole word, choosing still replaces the rest of it.
        assert!(state.enter_chooses(&at("/cl|ear"), &clear, &codex));
        // A bare sigil is sent as it is, at the head of a message or not.
        assert!(!state.enter_chooses(&at("/|"), &clear, &codex));
        assert!(!state.enter_chooses(&at("cd /|"), &commits, &codex));
        assert!(!state.enter_chooses(&at("cost $|"), &commits, &codex));
        // A word a name opens chooses it; one the name merely contains does
        // not.
        assert!(state.enter_chooses(&at("see /Com|"), &commits, &codex));
        assert!(!state.enter_chooses(&at("see /its|"), &commits, &codex));
        // A skill sharing its name with another is named by its link, which
        // the bare name does not spell.
        let linked = row(Kind::Skill, "lint", "[$lint](/repo/lint/SKILL.md)");
        assert!(state.enter_chooses(&at("$lint|"), &linked, &codex));
        assert!(state.enter_chooses(&at("/lint|"), &linked, &codex));

        // OMP's own spelling of a skill is whole, as is the slash before its
        // name, which is sent as OMP spells it; a word either opens chooses.
        let omp = [skill("review", "/skill:review")];
        let review = row(Kind::Skill, "review", "/skill:review");
        assert!(!state.enter_chooses(&at("/skill:review|"), &review, &omp));
        assert!(!state.enter_chooses(&at("/review|"), &review, &omp));
        assert!(state.enter_chooses(&at("/skill:re|"), &review, &omp));
        assert!(state.enter_chooses(&at("/rev|"), &review, &omp));
        // A name in another case is found, and sent as OMP spells it.
        assert!(!state.enter_chooses(&at("/Review|"), &review, &omp));

        // Once the reader looks into the list, Enter takes what they chose.
        state.step(true, 2, 28.0, 56.0, 0.0);
        assert!(state.enter_chooses(&at("cd /|"), &commits, &codex));
        assert!(state.enter_chooses(&at("see /its|"), &commits, &codex));
        assert!(!state.enter_chooses(&at("/clear|"), &clear, &codex));
    }

    /// A command is found by what else it is called, beneath any row whose
    /// own name answers, and Enter chooses it as it does by its name.
    #[test]
    fn a_command_is_found_by_its_other_names() {
        let skills = [Skill {
            name: "donate".into(),
            description: String::new(),
            invocation: "/donate".into(),
        }];
        let rows = |draft: &str| {
            let (draft, at) = marked(draft);
            let mut token = token(&draft, at).expect("a token");
            let rows = super::candidates(
                &skills,
                &token,
                |name| match name {
                    "permissions" => &["Don't ask"],
                    _ => &[],
                },
                || [("clear", ""), ("permissions", "")],
            );
            token.fit(&rows);
            let chosen = rows
                .first()
                .is_some_and(|row| State::default().enter_chooses(&token, row, &skills));
            let names: Vec<_> = rows.iter().map(|row| row.name.to_owned()).collect();
            (names, chosen, token.end)
        };
        let names = |names: &[&str]| -> Vec<String> {
            names.iter().map(|name| (*name).to_owned()).collect()
        };
        assert_eq!(rows("/dontAsk|"), (names(&["permissions"]), true, 8));
        assert_eq!(rows("/dont-a|"), (names(&["permissions"]), true, 7));
        // Back inside the name, choosing replaces all of it.
        assert_eq!(rows("/dont|Ask"), (names(&["permissions"]), true, 8));
        assert_eq!(rows("/don|"), (names(&["donate", "permissions"]), true, 4));
        assert_eq!(rows("/do|"), (names(&["donate"]), true, 3));
        // A name's middle is no name.
        assert_eq!(rows("/ask|"), (names(&[]), false, 4));
        // Past the head of a message there is no command to choose.
        assert_eq!(rows("then /dontAsk|"), (names(&[]), false, 13));
    }

    #[test]
    fn a_path_qualified_skill_has_a_short_picker_label() {
        let candidate = Candidate {
            kind: Kind::Skill,
            name: "review",
            also: &[],
            insertion: Cow::Borrowed("[$review](/workspace/skills/review/SKILL.md)"),
            description: "Review changes",
        };
        assert_eq!(candidate.label(), "$review");
        assert_eq!(
            candidate.insertion,
            "[$review](/workspace/skills/review/SKILL.md)"
        );
    }

    #[test]
    fn tracked_offset_cell_drives_step_from_wheeled_position() {
        let mut state = State::default();
        // Simulate wheel scroll writing directly into the shared cell with 0 messages.
        state.offset_cell().set(140.0);
        assert_eq!(state.offset(), 140.0);
        // Stepping down from row 0 to row 1 must scroll back up from the wheeled
        // offset 140.0 to bring row 1 into view, rather than assuming offset 0.0.
        let revealed = state.step(true, 20, 28.0, 84.0, 4.0);
        assert!(
            revealed.is_some_and(|offset| offset < 140.0),
            "expected step to reveal row 1 from wheeled offset 140.0, got {revealed:?}"
        );
        assert_eq!(state.offset(), revealed.unwrap());
        assert!(state.restart(true));
        assert_eq!(state.offset(), 0.0);
    }
}

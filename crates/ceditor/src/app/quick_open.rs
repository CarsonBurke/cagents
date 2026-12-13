//! What quick open lists for a query, and in what order.
//!
//! A query names files the way people remember them: by part of the file
//! name, often abbreviated, sometimes with a folder to tell two apart. Each
//! word of the query must match a file's path, and a match in the file name
//! ranks above one only in its folders. A `:line` suffix, as compilers
//! print it, goes to that line, and a query of only `:line` goes to a line of
//! the open file.
//!
//! Matching ignores ASCII case only. Folding ASCII keeps every byte offset
//! the same in the folded and original text, so highlights need no mapping
//! back; other letters match as typed.
use super::*;
use std::{cmp::Ordering, ops::Range};

/// The most rows the palette shows at once.
pub(super) const LIMIT: usize = 40;

/// A line, and optionally a column on it, counted from one as editors show
/// them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LineTarget {
    pub line: usize,
    pub column: Option<usize>,
}

/// A parsed quick-open query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Query {
    /// ASCII-lowercased words, each of which a path must match.
    terms: Vec<String>,
    /// Where to go in the chosen file.
    pub line: Option<LineTarget>,
    /// The query named only a place, as `:42` does: a line of the open file.
    pub line_only: bool,
}

impl Query {
    pub fn parse(raw: &str) -> Self {
        let raw = raw.trim();
        let (path, line) = split_line(raw);
        Self {
            terms: path
                .split_whitespace()
                .map(str::to_ascii_lowercase)
                .collect(),
            line,
            line_only: raw.starts_with(':') && path.trim().is_empty(),
        }
    }
}

/// Splits a trailing `:line` or `:line:column` from `raw`. The suffix may be
/// partly typed, as `app.rs:` is on the way to `app.rs:42`: that still
/// names no line, but the colon is not part of the path.
fn split_line(raw: &str) -> (&str, Option<LineTarget>) {
    for (index, _) in raw.match_indices(':') {
        let rest = &raw[index + 1..];
        let mut parts = rest.splitn(2, ':');
        let line = parts.next().unwrap_or_default();
        let column = parts.next();
        let digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
        if !digits(line) || column.is_some_and(|column| !digits(column)) {
            continue;
        }
        let number = |part: &str| part.parse::<usize>().ok().filter(|&value| value > 0);
        let target = number(line).map(|line| LineTarget {
            line,
            column: column.and_then(number),
        });
        return (&raw[..index], target);
    }
    (raw, None)
}

/// One file quick open can offer, prepared once per listing so a keystroke
/// only compares text.
#[derive(Debug, Clone)]
pub(super) struct Candidate {
    pub path: PathBuf,
    /// The path as shown.
    pub text: String,
    /// `text` with ASCII letters lowercased; byte offsets match `text`.
    folded: String,
    /// Where the file name starts in `text`.
    pub name: usize,
}

impl Candidate {
    pub fn new(path: PathBuf) -> Self {
        let text = path.to_string_lossy().into_owned();
        let folded = text.to_ascii_lowercase();
        let name = text.rfind('/').map_or(0, |slash| slash + 1);
        Self {
            path,
            text,
            folded,
            name,
        }
    }
}

/// How one word matched a path. Lower tiers rank first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Tier {
    /// The file name is the word.
    Name,
    /// The file name starts with the word.
    NamePrefix,
    /// The word starts a part of the file name, as `widget` in `repository_widget.rs`.
    NameWord,
    /// The word is somewhere in the file name.
    NameInside,
    /// The word starts a folder or a part of one, as `src/app`.
    PathWord,
    /// The word is somewhere in the path.
    PathInside,
    /// The word's letters appear in order in the file name, as `rwid` in
    /// `repository_widget.rs`.
    NameLetters,
    /// The word's letters appear in order in the path.
    PathLetters,
}

/// Whether `index` in `text` starts a word: the start of the text, after a
/// separator, or at a capital after a lowercase letter.
fn starts_word(text: &str, index: usize) -> bool {
    let bytes = text.as_bytes();
    index == 0
        || matches!(bytes[index - 1], b'/' | b'_' | b'-' | b'.' | b' ')
        || (bytes[index - 1].is_ascii_lowercase() && bytes[index].is_ascii_uppercase())
}

/// The first occurrence of `word` in `folded[from..]` that starts a word of
/// `text`, else the first occurrence; with whether it starts a word.
fn find(text: &str, folded: &str, from: usize, word: &str) -> Option<(usize, bool)> {
    let mut first = None;
    for (index, _) in folded[from..].match_indices(word) {
        let index = from + index;
        if starts_word(text, index) {
            return Some((index, true));
        }
        first.get_or_insert(index);
    }
    first.map(|index| (index, false))
}

/// Where `word`'s characters fall, in order, in `folded[from..]`, and how
/// loosely: each break between runs of adjacent letters costs more than the
/// letters skipped, and a run that starts mid-word costs a little more, so
/// `rwid` reads `repository_widget` before `report_window`.
fn letters(text: &str, folded: &str, from: usize, word: &str) -> Option<(Vec<usize>, usize)> {
    let mut positions: Vec<usize> = Vec::with_capacity(word.len());
    let mut at = from;
    for wanted in word.chars() {
        let index = if positions.is_empty() {
            // The first letter may wait for the start of a word further on.
            let mut first = None;
            for (offset, character) in folded[at..].char_indices() {
                let index = at + offset;
                if character != wanted {
                    continue;
                }
                if starts_word(text, index) {
                    first = Some(index);
                    break;
                }
                first.get_or_insert(index);
            }
            first?
        } else {
            // Later ones take the next occurrence, keeping runs whole.
            at + folded[at..].find(wanted)?
        };
        positions.push(index);
        at = index + wanted.len_utf8();
    }
    let mut penalty = positions.last()? - positions.first()? + 1 - positions.len();
    let mut previous: Option<usize> = None;
    for &index in &positions {
        let continues = previous.is_some_and(|previous| {
            index == previous + text[previous..].chars().next().map_or(1, char::len_utf8)
        });
        if !continues {
            penalty += 8;
            if !starts_word(text, index) {
                penalty += 4;
            }
        }
        previous = Some(index);
    }
    Some((positions, penalty))
}

/// How well `word` matches `candidate`, as a tier and a penalty within it.
fn score(candidate: &Candidate, word: &str) -> Option<(Tier, usize)> {
    let (text, folded, name) = (&candidate.text, &candidate.folded, candidate.name);
    let file = &folded[name..];
    if !word.contains('/') {
        if file == word {
            return Some((Tier::Name, 0));
        }
        if file.starts_with(word) {
            return Some((Tier::NamePrefix, file.len() - word.len()));
        }
        if let Some((index, boundary)) = find(text, folded, name, word) {
            return Some(if boundary {
                (Tier::NameWord, index - name)
            } else {
                (Tier::NameInside, index - name)
            });
        }
    }
    if let Some((index, boundary)) = find(text, folded, 0, word) {
        // Nearer the file name is more specific.
        let distance = name.saturating_sub(index);
        return Some(if boundary {
            (Tier::PathWord, distance)
        } else {
            (Tier::PathInside, distance)
        });
    }
    if !word.contains('/')
        && let Some((_, spread)) = letters(text, folded, name, word)
    {
        return Some((Tier::NameLetters, spread));
    }
    letters(text, folded, 0, word).map(|(_, spread)| (Tier::PathLetters, spread))
}

/// The byte ranges of `candidate.text` that `word` matched, as [`score`]
/// matched it.
fn highlight(candidate: &Candidate, word: &str, ranges: &mut Vec<Range<usize>>) {
    let (text, folded, name) = (&candidate.text, &candidate.folded, candidate.name);
    let Some((tier, _)) = score(candidate, word) else {
        return;
    };
    let from = match tier {
        Tier::Name | Tier::NamePrefix | Tier::NameWord | Tier::NameInside | Tier::NameLetters => {
            name
        }
        Tier::PathWord | Tier::PathInside | Tier::PathLetters => 0,
    };
    match tier {
        Tier::Name | Tier::NamePrefix => ranges.push(name..name + word.len()),
        Tier::NameWord | Tier::NameInside | Tier::PathWord | Tier::PathInside => {
            if let Some((index, _)) = find(text, folded, from, word) {
                ranges.push(index..index + word.len());
            }
        }
        Tier::NameLetters | Tier::PathLetters => {
            if let Some((positions, _)) = letters(text, folded, from, word) {
                ranges.extend(positions.into_iter().map(|index| {
                    index..index + text[index..].chars().next().map_or(1, char::len_utf8)
                }));
            }
        }
    }
}

/// A file quick open lists, with the parts of its path the query matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Ranked {
    pub index: usize,
    pub highlights: Vec<Range<usize>>,
}

/// The files that match `query`, best first, at most [`LIMIT`] of them, and
/// how many matched in all.
///
/// Every word must match. A file ranks by its worst-matching word, then by
/// how loosely the words matched, then by how recently it was opened, as
/// `recent` lists paths most recent first, then by the shorter path. With no
/// words, recent files come first, then the rest in listing order.
pub(super) fn rank(
    candidates: &[Candidate],
    query: &Query,
    recent: &[PathBuf],
) -> (Vec<Ranked>, usize) {
    // Each candidate's place among the recent files, looked up once rather
    // than in every comparison.
    let mut places: std::collections::HashMap<&Path, usize> =
        std::collections::HashMap::with_capacity(recent.len());
    for (place, path) in recent.iter().enumerate() {
        places.entry(path.as_path()).or_insert(place);
    }
    let recency = |candidate: &Candidate| {
        places
            .get(candidate.path.as_path())
            .copied()
            .unwrap_or(usize::MAX)
    };
    if query.terms.is_empty() {
        // Recent files first, then the rest in listing order.
        let mut first: Vec<(usize, usize)> = candidates
            .iter()
            .enumerate()
            .filter_map(|(index, candidate)| Some((*places.get(candidate.path.as_path())?, index)))
            .collect();
        first.sort_unstable();
        let rest = candidates
            .iter()
            .enumerate()
            .filter(|(_, candidate)| recency(candidate) == usize::MAX)
            .map(|(index, _)| index);
        let rows = first
            .into_iter()
            .map(|(_, index)| index)
            .chain(rest)
            .take(LIMIT)
            .map(|index| Ranked {
                index,
                highlights: Vec::new(),
            })
            .collect();
        return (rows, candidates.len());
    }
    // Worst tier, summed penalty, recency, then the candidate.
    type Key = (Tier, usize, usize, usize);
    let mut matched: Vec<Key> = candidates
        .iter()
        .enumerate()
        .filter_map(|(index, candidate)| {
            let mut worst = Tier::Name;
            let mut penalty = 0usize;
            for word in &query.terms {
                let (tier, cost) = score(candidate, word)?;
                worst = worst.max(tier);
                penalty = penalty.saturating_add(cost);
            }
            Some((worst, penalty, recency(candidate), index))
        })
        .collect();
    let order = |left: &Key, right: &Key| -> Ordering {
        let (a, b) = (&candidates[left.3], &candidates[right.3]);
        (left.0, left.1, left.2)
            .cmp(&(right.0, right.1, right.2))
            .then_with(|| a.text.len().cmp(&b.text.len()))
            .then_with(|| a.text.cmp(&b.text))
    };
    let total = matched.len();
    if matched.len() > LIMIT {
        matched.select_nth_unstable_by(LIMIT - 1, order);
        matched.truncate(LIMIT);
    }
    matched.sort_by(order);
    let rows = matched
        .into_iter()
        .map(|(_, _, _, index)| {
            let candidate = &candidates[index];
            let mut highlights = Vec::new();
            for word in &query.terms {
                highlight(candidate, word, &mut highlights);
            }
            highlights.sort_by_key(|range| range.start);
            highlights.dedup();
            Ranked { index, highlights }
        })
        .collect();
    (rows, total)
}

/// The height of one result row, which keyboard selection scrolls by.
pub(super) const ROW_HEIGHT: f32 = 40.0;
pub(super) const ROW_SPACING: f32 = 2.0;
const QUERY_ID: &str = "ceditor.quick-open.query";
pub(super) const RESULTS_ID: &str = "ceditor.quick-open.results";

/// The open quick-open palette: the files of the tab it opened over, listed
/// once, and the rows the current query ranks from them.
pub(super) struct Palette {
    pub(super) query: String,
    parsed: Query,
    index: usize,
    card: CardId,
    candidates: Vec<Candidate>,
    recent: Vec<PathBuf>,
    rows: Vec<Ranked>,
    matched: usize,
    /// A folder's files are still being walked; `candidates` holds what its
    /// tree has listed so far.
    listing: bool,
    /// The walk stopped before it reached every file.
    partial: bool,
    generation: u64,
    cancel: CancellationToken,
}

impl Drop for Palette {
    /// A dismissed palette abandons the walk it started.
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Palette {
    fn set_query(&mut self, query: String) {
        self.parsed = Query::parse(&query);
        self.query = query;
        // A new query means a new result list: start at its top.
        self.index = 0;
        self.rerank();
    }

    fn rerank(&mut self) {
        (self.rows, self.matched) = rank(&self.candidates, &self.parsed, &self.recent);
    }

    /// How many rows the keyboard can move through.
    fn entries(&self) -> usize {
        if self.parsed.line_only {
            usize::from(self.parsed.line.is_some())
        } else {
            self.rows.len()
        }
    }

    /// The selection, held to the rows listed, so a shrinking result set
    /// never leaves the highlight off the end.
    pub(super) fn selection(&self) -> usize {
        self.index.min(self.entries().saturating_sub(1))
    }

    /// The path the row at `index` offers.
    pub(super) fn path(&self, index: usize) -> Option<&Path> {
        let row = self.rows.get(index)?;
        Some(&self.candidates[row.index].path)
    }

    /// Lists `paths` in place of the tab's files.
    #[cfg(test)]
    pub(super) fn list(&mut self, paths: Vec<PathBuf>) {
        self.listing = false;
        self.candidates = paths.into_iter().map(Candidate::new).collect();
        self.rerank();
    }

    fn reveal(&self) -> Task<Message> {
        cagents_ui_kit::interaction::reveal_list_selection(
            widget::Id::new(RESULTS_ID),
            self.selection(),
            ROW_HEIGHT,
            ROW_SPACING,
        )
    }
}

impl Editor {
    /// Opens the palette over the active tab with `query` typed, or closes
    /// it when it is already open with nothing new to type.
    pub(super) fn open_quick_open(&mut self, query: &str) -> Task<Message> {
        if let Some(palette) = &mut self.quick_open {
            if palette.query == query || query.is_empty() {
                self.quick_open = None;
                return Task::none();
            }
            palette.set_query(query.to_owned());
            return self.focus_quick_open();
        }
        let Some(tab) = self.current() else {
            return Task::none();
        };
        let card = tab.id;
        let walk = tab.runtime.is_directory_only();
        let root = tab.runtime.descriptor.worktree.clone();
        // A Git tab's list already names every file. A folder's tree lists
        // only the folders opened in it, which stands in while the walk runs.
        let candidates = tab
            .runtime
            .listed_files()
            .iter()
            .filter(|file| !file.directory)
            .map(|file| Candidate::new(file.path.clone()))
            .collect();
        let recent = self.recent_files(card);
        self.quick_open_generation = self.quick_open_generation.wrapping_add(1);
        let generation = self.quick_open_generation;
        let cancel = CancellationToken::new();
        let mut palette = Palette {
            query: String::new(),
            parsed: Query::parse(""),
            index: 0,
            card,
            candidates,
            recent,
            rows: Vec::new(),
            matched: 0,
            listing: walk,
            partial: false,
            generation,
            cancel: cancel.clone(),
        };
        palette.set_query(query.to_owned());
        self.quick_open = Some(palette);
        let listing = if walk {
            cosmic::task::future(async move {
                let result = tokio::task::spawn_blocking(move || {
                    repository_widget::walk_directory_files(&root, &cancel)
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
                Message::QuickOpenListed { generation, result }
            })
        } else {
            Task::none()
        };
        Task::batch([self.focus_quick_open(), listing])
    }

    fn focus_quick_open(&self) -> Task<Message> {
        let id = widget::Id::new(QUERY_ID);
        let reveal = self
            .quick_open
            .as_ref()
            .map_or_else(Task::none, Palette::reveal);
        iced::widget::operation::focus(id.clone())
            .chain(widget::text_input::move_cursor_to_end(id))
            .map(cosmic::Action::App)
            .chain(reveal)
    }

    /// Files of the active tab's folder the reader visited, most recent
    /// first: where Back would go, then files open in other tabs.
    fn recent_files(&self, card: CardId) -> Vec<PathBuf> {
        let Some(tab) = self.tab(card) else {
            return Vec::new();
        };
        let worktree = &tab.runtime.descriptor.worktree;
        let current = tab.runtime.selected_path();
        let same_folder = |id: CardId| {
            self.tab(id)
                .is_some_and(|other| other.runtime.descriptor.worktree == *worktree)
        };
        let mut recent: Vec<PathBuf> = Vec::new();
        let visited = self
            .history
            .visited()
            .filter(|(id, _)| same_folder(*id))
            .map(|(_, path)| path.to_path_buf());
        let open = self
            .tab_history
            .recent()
            .iter()
            .chain(self.tabs.iter().map(|tab| &tab.id))
            .filter(|&&id| id != card && same_folder(id))
            .filter_map(|&id| Some(self.tab(id)?.runtime.selected_path()?.to_path_buf()));
        for path in visited.chain(open) {
            if Some(path.as_path()) != current && !recent.contains(&path) {
                recent.push(path);
            }
        }
        recent
    }

    pub(super) fn quick_open_update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::QuickOpen => self.open_quick_open(""),
            Message::GoToLine => self.open_quick_open(":"),
            Message::QuickOpenQueryChanged(query) => {
                let Some(palette) = &mut self.quick_open else {
                    return Task::none();
                };
                palette.set_query(query);
                palette.reveal()
            }
            Message::QuickOpenNext | Message::QuickOpenPrevious => {
                let Some(palette) = &mut self.quick_open else {
                    return Task::none();
                };
                let total = palette.entries();
                if total > 0 {
                    let selected = palette.selection();
                    palette.index = if matches!(message, Message::QuickOpenNext) {
                        (selected + 1) % total
                    } else {
                        selected.checked_sub(1).unwrap_or(total - 1)
                    };
                }
                palette.reveal()
            }
            Message::QuickOpenActivate => {
                let Some(palette) = &self.quick_open else {
                    return Task::none();
                };
                let selected = palette.selection();
                self.pick(selected)
            }
            Message::QuickOpenPick(index) => self.pick(index),
            Message::QuickOpenListed { generation, result } => {
                let Some(palette) = &mut self.quick_open else {
                    return Task::none();
                };
                if palette.generation != generation {
                    return Task::none();
                }
                palette.listing = false;
                match result {
                    Ok(found) => {
                        palette.partial = found.coverage.stopped.is_some();
                        palette.candidates = found
                            .files
                            .into_iter()
                            .map(|file| Candidate::new(file.path))
                            .collect();
                        let index = palette.index;
                        palette.rerank();
                        palette.index = index;
                    }
                    Err(error) => self.notice = Some(error),
                }
                self.quick_open
                    .as_ref()
                    .map_or_else(Task::none, Palette::reveal)
            }
            Message::CloseQuickOpen => {
                self.quick_open = None;
                Task::none()
            }
            _ => Task::none(),
        }
    }

    /// Opens the file, or goes to the line, the row at `index` offers.
    fn pick(&mut self, index: usize) -> Task<Message> {
        let Some(palette) = &self.quick_open else {
            return Task::none();
        };
        let card = palette.card;
        let line = palette.parsed.line;
        if palette.parsed.line_only {
            let Some(line) = line else {
                return Task::none();
            };
            self.quick_open = None;
            return self.go_to_line(card, line);
        }
        let Some(path) = palette.path(index).map(Path::to_path_buf) else {
            return Task::none();
        };
        self.quick_open = None;
        let current = self
            .tab(card)
            .is_some_and(|tab| tab.runtime.selected_path() == Some(path.as_path()));
        if current {
            return match line {
                Some(line) => self.go_to_line(card, line),
                None => self.focus_active_editor(),
            };
        }
        self.request_file_at(card, path, line)
    }

    /// Moves the caret in `card`'s open file to `target`.
    pub(super) fn go_to_line(&mut self, card: CardId, target: LineTarget) -> Task<Message> {
        let Some(tab) = self.tab_mut(card) else {
            return Task::none();
        };
        tab.runtime
            .go_to_line(card, target.line, target.column)
            .map_or_else(Task::none, repository_task)
    }

    /// Moves the caret to `target` in `canonical`, which `card` has open or
    /// is opening, whenever its text is there to move in.
    pub(super) fn go_to_line_when_open(
        &mut self,
        card: CardId,
        canonical: &Path,
        target: LineTarget,
    ) -> Task<Message> {
        let Some(tab) = self.tab_mut(card) else {
            return Task::none();
        };
        if let Some(pending) = tab
            .pending_file
            .as_mut()
            .filter(|pending| pending.canonical.as_deref() == Some(canonical))
        {
            pending.line = Some(target);
            return Task::none();
        }
        if tab.owned_file.as_deref() != Some(canonical) {
            return Task::none();
        }
        if tab.runtime.line_count().is_some() {
            return self.go_to_line(card, target);
        }
        tab.runtime.go_to_line_on_open(target.line, target.column);
        Task::none()
    }

    pub(super) fn quick_open_view<'a>(&'a self, palette: &'a Palette) -> Element<'a, Message> {
        let selected = palette.selection();
        let row = |content: Element<'static, Message>, index: usize, message: Message| {
            widget::button::custom(
                widget::container(content)
                    .height(Length::Fill)
                    .align_y(iced::Alignment::Center),
            )
            .height(ROW_HEIGHT)
            .width(Length::Fill)
            .class(if index == selected {
                cosmic::theme::Button::Suggested
            } else {
                cosmic::theme::Button::Text
            })
            .on_press(message)
            .into()
        };
        let mut rows: Vec<Element<'_, Message>> = Vec::new();
        let mut caption = None;
        if palette.parsed.line_only {
            let lines = self
                .tab(palette.card)
                .and_then(|tab| tab.runtime.line_count());
            match (palette.parsed.line, lines) {
                (_, None) => caption = Some("Open a file to go to a line in it".to_owned()),
                (None, Some(lines)) => {
                    caption = Some(format!("Type a line number from 1 to {lines}"));
                }
                (Some(target), Some(lines)) => {
                    let line = target.line.min(lines);
                    let label = match target.column {
                        Some(column) => format!("Go to line {line}, column {column}"),
                        None => format!("Go to line {line}"),
                    };
                    rows.push(row(
                        design::body(label).into(),
                        0,
                        Message::QuickOpenPick(0),
                    ));
                }
            }
        } else {
            let accent = cosmic::theme::Text::Custom(design::accent_text);
            for (index, ranked) in palette.rows.iter().enumerate() {
                let candidate = &palette.candidates[ranked.index];
                let name = candidate.name;
                let (folder, file) = candidate.text.split_at(name);
                let in_name: Vec<Range<usize>> = ranked
                    .highlights
                    .iter()
                    .filter(|range| range.start >= name)
                    .map(|range| range.start - name..range.end - name)
                    .collect();
                let in_folder: Vec<Range<usize>> = ranked
                    .highlights
                    .iter()
                    .filter(|range| range.end <= name)
                    .cloned()
                    .collect();
                let folder = folder.trim_end_matches('/');
                let mut label = vec![
                    ui_controls::fade_text(file.to_owned())
                        .highlight(&in_name, accent)
                        .into(),
                ];
                if !folder.is_empty() {
                    label.push(
                        ui_controls::FadeText::caption(folder.to_owned())
                            .edge(ui_controls::FadeEdge::Start)
                            .highlight(&in_folder, accent)
                            .width(Length::Fill)
                            .into(),
                    );
                }
                rows.push(row(
                    widget::row::with_children(label)
                        .spacing(8)
                        .align_y(iced::Alignment::Center)
                        .into(),
                    index,
                    Message::QuickOpenPick(index),
                ));
            }
            caption = if palette.listing {
                Some("Listing files…".to_owned())
            } else if rows.is_empty() {
                Some(if palette.candidates.is_empty() {
                    "No files to open".to_owned()
                } else {
                    "No matching files".to_owned()
                })
            } else if palette.matched > rows.len() {
                Some(format!(
                    "Best {} of {} matches. Type more to narrow them.",
                    rows.len(),
                    palette.matched
                ))
            } else {
                None
            };
            if palette.partial {
                let note = "Only part of this folder was searched: it holds too many files.";
                caption = Some(match caption {
                    Some(caption) => format!("{caption} {note}"),
                    None => note.to_owned(),
                });
            }
        }
        let mut content = vec![
            widget::text::title3("Quick open").into(),
            widget::text_input("Search files, or :line to go to a line", &palette.query)
                .id(widget::Id::new(QUERY_ID))
                .on_input(Message::QuickOpenQueryChanged)
                .into(),
        ];
        if !rows.is_empty() {
            content.push(
                widget::scrollable(
                    widget::column::with_children(rows)
                        .spacing(ROW_SPACING)
                        // Every result button fills the row, so the thumb
                        // would sit on top of its background.
                        .padding(design::with_vertical_rail(iced::Padding::ZERO)),
                )
                .direction(iced::widget::scrollable::Direction::Vertical(
                    design::scrollbar(),
                ))
                .id(widget::Id::new(RESULTS_ID))
                .height(Length::Shrink)
                .into(),
            );
        }
        if let Some(caption) = caption {
            content.push(design::caption(caption).into());
        }
        dialog_overlay(
            dialog_surface(widget::column::with_children(content).spacing(12), 620.0),
            Message::CloseQuickOpen,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidates(paths: &[&str]) -> Vec<Candidate> {
        paths
            .iter()
            .map(|path| Candidate::new(PathBuf::from(path)))
            .collect()
    }

    fn ranked(paths: &[&str], query: &str) -> Vec<String> {
        let candidates = candidates(paths);
        rank(&candidates, &Query::parse(query), &[])
            .0
            .into_iter()
            .map(|ranked| candidates[ranked.index].text.clone())
            .collect()
    }

    #[test]
    fn line_suffixes_are_parsed_and_partial_ones_ignored() {
        let query = Query::parse("src/app.rs:42:7");
        assert_eq!(query.terms, ["src/app.rs"]);
        assert_eq!(
            query.line,
            Some(LineTarget {
                line: 42,
                column: Some(7)
            })
        );
        assert!(!query.line_only);
        let typing = Query::parse("app.rs:");
        assert_eq!(typing.terms, ["app.rs"]);
        assert_eq!(typing.line, None);
        let only = Query::parse(" :120 ");
        assert!(only.line_only && only.terms.is_empty());
        assert_eq!(
            only.line,
            Some(LineTarget {
                line: 120,
                column: None
            })
        );
        assert!(Query::parse(":").line_only);
        // A colon that isn't followed by a number belongs to the name.
        assert_eq!(Query::parse("notes: draft").terms, ["notes:", "draft"]);
        // Line zero names nothing.
        assert_eq!(Query::parse("a:0").line, None);
    }

    #[test]
    fn file_names_outrank_folders_and_exact_names_come_first() {
        let paths = [
            "app/src/main.rs",
            "crates/ceditor/src/app.rs",
            "crates/ceditor/src/app/quick_open.rs",
            "docs/apple.md",
            "web/wrapper.js",
        ];
        assert_eq!(
            ranked(&paths, "app"),
            [
                "crates/ceditor/src/app.rs",
                "docs/apple.md",
                "web/wrapper.js",
                // The folder holding the file says more than one further up.
                "crates/ceditor/src/app/quick_open.rs",
                "app/src/main.rs",
            ]
        );
        assert_eq!(ranked(&paths, "app.rs")[0], "crates/ceditor/src/app.rs");
    }

    #[test]
    fn abbreviations_match_letters_in_order_and_prefer_word_starts() {
        let paths = [
            "crates/kit/src/repository_widget.rs",
            "crates/kit/src/report_window.rs",
            "README.md",
        ];
        assert_eq!(
            ranked(&paths, "rwid"),
            [
                "crates/kit/src/repository_widget.rs",
                "crates/kit/src/report_window.rs"
            ]
        );
        assert_eq!(
            ranked(&paths, "rw")[..2],
            [
                "crates/kit/src/report_window.rs",
                "crates/kit/src/repository_widget.rs"
            ]
        );
        assert!(ranked(&paths, "zzz").is_empty());
    }

    #[test]
    fn every_word_must_match_and_folders_tell_names_apart() {
        let paths = ["a/ui/mod.rs", "b/ui/mod.rs", "b/core/mod.rs"];
        assert_eq!(ranked(&paths, "mod b/ui"), ["b/ui/mod.rs"]);
        assert_eq!(ranked(&paths, "ui mod").len(), 2);
    }

    #[test]
    fn case_is_ignored_and_highlights_cover_what_matched() {
        let candidates = candidates(&["src/ReadMe.md", "src/QuickOpen.rs"]);
        let (found, _) = rank(&candidates, &Query::parse("readme"), &[]);
        assert_eq!(found.len(), 1);
        assert_eq!(candidates[found[0].index].text, "src/ReadMe.md");
        assert_eq!(found[0].highlights, [4..10]);
        let (found, _) = rank(&candidates, &Query::parse("qo"), &[]);
        assert_eq!(candidates[found[0].index].text, "src/QuickOpen.rs");
        assert_eq!(found[0].highlights, [4..5, 9..10]);
    }

    #[test]
    fn recent_files_lead_an_empty_query_and_break_ties() {
        let candidates = candidates(&["a.rs", "b.rs", "c.rs"]);
        let recent = [PathBuf::from("c.rs"), PathBuf::from("b.rs")];
        let order = |query: &str| {
            rank(&candidates, &Query::parse(query), &recent)
                .0
                .into_iter()
                .map(|ranked| candidates[ranked.index].text.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(order(""), ["c.rs", "b.rs", "a.rs"]);
        assert_eq!(order(".rs"), ["c.rs", "b.rs", "a.rs"]);
    }

    #[test]
    fn only_the_best_rows_are_kept() {
        let paths: Vec<String> = (0..500)
            .map(|index| format!("dir/file{index}.txt"))
            .collect();
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        let found = ranked(&paths, "file1");
        assert_eq!(found.len(), LIMIT);
        // `file1.txt` is the shortest name starting with the word.
        assert_eq!(found[0], "dir/file1.txt");
    }
}

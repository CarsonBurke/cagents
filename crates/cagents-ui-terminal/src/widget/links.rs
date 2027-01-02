//! Hit testing reads only the hovered token, never the terminal history or disk.
use super::{RenderSnapshot, RowSnapshot};
use cagents::document_link::{RANGE_DASHES, line_fragment, names_file, range_start};
use std::{path::Path, sync::Arc};

const MAX_TOKEN_CELLS: usize = 4096;

#[derive(Clone)]
pub(super) struct Link {
    pub url: url::Url,
    pub spans: Vec<(usize, u16, u16)>,
    /// The program gave the address apart from the text it printed (OSC 8), so
    /// the text need not say where the link leads.
    pub labelled: bool,
}

/// Cache a hit (including misses) across drawing, pointer feedback and clicks.
/// A weak snapshot reference avoids retaining retired terminal history.
#[derive(Default)]
pub(super) struct Cache(Option<Cached>);

struct Cached {
    snapshot: std::sync::Weak<RenderSnapshot>,
    position: Position,
    cwd: std::path::PathBuf,
    link: Option<Link>,
}

impl Cache {
    pub fn at_cursor(
        &mut self,
        snapshot: &Arc<RenderSnapshot>,
        geometry: super::TerminalGeometry,
        cursor: super::mouse::Cursor,
        cwd: &Path,
    ) -> Option<Link> {
        let position = geometry.cursor_position(cursor)?;
        let (column, row) = geometry.cell_within(position, snapshot.columns, snapshot.rows);
        self.at(snapshot, usize::from(row), column, cwd)
    }

    pub fn at(
        &mut self,
        snapshot: &Arc<RenderSnapshot>,
        row: usize,
        column: u16,
        cwd: &Path,
    ) -> Option<Link> {
        let position = (row, usize::from(column));
        if let Some(cached) = &self.0
            && cached.position == position
            && cached.cwd == cwd
            && cached.snapshot.ptr_eq(&Arc::downgrade(snapshot))
        {
            return cached.link.clone();
        }
        let link = at(snapshot, row, column, cwd);
        self.0 = Some(Cached {
            snapshot: Arc::downgrade(snapshot),
            position,
            cwd: cwd.to_path_buf(),
            link: link.clone(),
        });
        link
    }
}

type Position = (usize, usize);

fn previous(rows: &[Arc<RowSnapshot>], (row, column): Position) -> Option<Position> {
    if column > 0 {
        Some((row, column - 1))
    } else if row > 0 && rows[row - 1].wrapped {
        rows[row - 1]
            .cells
            .len()
            .checked_sub(1)
            .map(|column| (row - 1, column))
    } else {
        None
    }
}

fn next(rows: &[Arc<RowSnapshot>], (row, column): Position) -> Option<Position> {
    if column + 1 < rows[row].cells.len() {
        Some((row, column + 1))
    } else if rows[row].wrapped && rows.get(row + 1).is_some_and(|row| !row.cells.is_empty()) {
        Some((row + 1, 0))
    } else {
        None
    }
}

fn boundary(row: &RowSnapshot, column: usize) -> bool {
    let cell = &row.cells[column];
    cell.style.invisible
        || (cell.text.is_empty()
            && !(column > 0
                && unicode_width::UnicodeWidthStr::width(row.cells[column - 1].text.as_str()) > 1))
        || cell
            .text
            .as_str()
            .chars()
            .any(|ch| ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '\'' | '`'))
}

/// A file URL opens only when it names the terminal's own machine, by no host
/// or `localhost`. The terminal host has already respelled links naming it by
/// its host name that way; this window cannot judge that name itself, since
/// it may be attached to a remote device.
fn safe_url(text: &str) -> Option<url::Url> {
    let url = url::Url::parse(text).ok()?;
    match url.scheme() {
        "http" | "https" if url.host_str().is_some() => Some(url),
        "file" if url.to_file_path().is_ok() => Some(url),
        _ => None,
    }
}

/// Where `text` leads, for a command run in `cwd` by someone whose home folder
/// is `home`. Both are on the terminal's own machine.
pub(super) fn parse(text: &str, cwd: &Path, home: Option<&Path>, quoted: bool) -> Option<url::Url> {
    if let Some(url) = safe_url(text) {
        return Some(url);
    }
    if text.starts_with("www.") {
        return safe_url(&format!("https://{text}"));
    }
    // Unsupported URL schemes must never become file paths.
    if text.contains("://") {
        return None;
    }
    // Bare shell shorthand is not a concrete file link. Explicit URLs and
    // quoted names can still name real files containing these characters.
    if !quoted
        && (text.contains(['*', '?', '[', ']'])
            || text.contains('{') && text.contains(',') && text.contains('}'))
    {
        return None;
    }
    let mut path = text;
    let mut position = None;
    if let Some((prefix, fragment)) = text.split_once('#')
        && let Some((line, column)) = line_fragment(fragment)
        && names_file(prefix)
    {
        path = prefix;
        position = Some(format!("L{line}:{column}"));
    } else if let Some((prefix, suffix)) = text.rsplit_once(':')
        && let Some(last) = range_start(suffix)
    {
        let (prefix, line, column) = match prefix.rsplit_once(':') {
            Some((prefix, line)) if line.parse::<u32>().is_ok() => {
                (prefix, line.parse::<u32>().ok()?, last)
            }
            _ => (prefix, last, 1),
        };
        // Verses, times, ports and versions have ranges too.
        if line == 0 || (suffix.contains(RANGE_DASHES) && !names_file(prefix)) {
            return None;
        }
        path = prefix;
        position = Some(format!("L{line}:{column}"));
    }
    // Slash paths and filenames with an extension are useful without a line
    // suffix. Ordinary prose and arbitrary URI schemes are not file links.
    if path.is_empty()
        || path.contains(':')
        || path.contains(['\0', '\n', '\r'])
        || !(position.is_some()
            || path.contains('/')
            || (path.starts_with('.')
                && path.as_bytes().get(1).is_some_and(u8::is_ascii_alphabetic))
            || Path::new(path)
                .extension()
                .is_some_and(|ext| !ext.is_empty()))
    {
        return None;
    }
    let path = if let Some(relative) = path.strip_prefix("~/") {
        home?.join(relative)
    } else {
        cwd.join(path)
    };
    let mut url = url::Url::from_file_path(path).ok()?;
    url.set_fragment(position.as_deref());
    Some(url)
}

/// The place at the start of `text` that what is said of it follows without a
/// space, as grep writes `src/app.rs:42:fn main()`.
fn before_message(text: &str) -> Option<&str> {
    let (path, rest) = text.split_once(':')?;
    if !names_file(path) {
        return None;
    }
    let number = |text: &str| {
        let (number, _) = text.split_once(':')?;
        number.parse::<u32>().ok().map(|_| number.len())
    };
    let mut end = path.len() + 1 + number(rest)?;
    if let Some(column) = number(&text[end + 1..]) {
        end += 1 + column;
    }
    Some(&text[..end])
}

fn from_positions(
    rows: &[Arc<RowSnapshot>],
    positions: &[Position],
    hovered: Position,
    cwd: &Path,
    quoted: bool,
) -> Option<Link> {
    let mut text = String::new();
    let mut offsets = Vec::with_capacity(positions.len());
    for &(row, column) in positions {
        let start = text.len();
        text.push_str(rows[row].cells[column].text.as_str());
        offsets.push(if start == text.len() {
            offsets.last().copied().unwrap_or((start, start))
        } else {
            (start, text.len())
        });
        if text.len() > MAX_TOKEN_CELLS * 4 {
            return None;
        }
    }
    if quoted && text.trim() != text {
        return None;
    }
    let (start, mut trimmed) = if quoted {
        (0, text.as_str())
    } else {
        let leading = text.trim_start_matches(['(', '[', '{']);
        (
            text.len() - leading.len(),
            // Compilers end a place with a colon, and then say what is there.
            leading.trim_end_matches(['.', ',', ';', '!', ':']),
        )
    };
    if !quoted {
        for (open, close) in [('(', ')'), ('[', ']'), ('{', '}')] {
            while trimmed.ends_with(close)
                && trimmed.matches(close).count() > trimmed.matches(open).count()
            {
                trimmed = &trimmed[..trimmed.len() - 1];
            }
        }
    }
    let home = cagents::device::home_folder();
    let (trimmed, url) = match parse(trimmed, cwd, home, quoted) {
        Some(url) => (trimmed, url),
        None if quoted => return None,
        None => {
            let place = before_message(trimmed)?;
            (place, parse(place, cwd, home, false)?)
        }
    };
    let end = start + trimmed.len();
    let hit = positions.iter().position(|position| *position == hovered)?;
    // Wide character continuation cells have no text, but belong to the glyph.
    let (hit_start, hit_end) = offsets[hit];
    if hit_end <= start || hit_start >= end {
        return None;
    }
    let mut spans: Vec<(usize, u16, u16)> = Vec::new();
    for (&(row, column), &(cell_start, cell_end)) in positions.iter().zip(&offsets) {
        if cell_end < start || cell_start >= end || (cell_end == start && cell_start != cell_end) {
            continue;
        }
        let column = u16::try_from(column).ok()?;
        let end = column.checked_add(1)?;
        if let Some(last) = spans
            .last_mut()
            .filter(|last| last.0 == row && last.2 == column)
        {
            last.2 = end;
        } else {
            spans.push((row, column, end));
        }
    }
    Some(Link {
        url,
        spans,
        labelled: false,
    })
}

fn quoted_position_suffix(rows: &[Arc<RowSnapshot>], quote: Position) -> Vec<Position> {
    let mut positions = Vec::new();
    let mut text = String::new();
    let mut position = quote;
    while let Some(next) = next(rows, position) {
        let cell = &rows[next.0].cells[next.1];
        let value = cell.text.as_str();
        if cell.style.invisible
            || !value
                .chars()
                .all(|ch| ch.is_ascii_digit() || ch == ':' || RANGE_DASHES.contains(&ch))
            || value.is_empty()
        {
            break;
        }
        if positions.len() >= 32 {
            return Vec::new();
        }
        positions.push(next);
        text.push_str(value);
        position = next;
    }
    // A dash with no number after it is the sentence's.
    while text.ends_with(RANGE_DASHES) {
        text.pop();
        positions.pop();
        position = positions.last().copied().unwrap_or(quote);
    }
    let Some(place) = text.strip_prefix(':') else {
        return Vec::new();
    };
    let (line, last) = place.split_once(':').unwrap_or(("1", place));
    if !matches!(line.parse::<u32>(), Ok(1..)) || range_start(last).is_none() {
        return Vec::new();
    }
    if let Some(after) = next(rows, position)
        && rows[after.0].cells[after.1]
            .text
            .as_str()
            .chars()
            .any(|ch| ch.is_alphanumeric() || ch == '_' || ch == '/')
    {
        return Vec::new();
    }
    positions
}

pub(super) fn at(snapshot: &RenderSnapshot, row: usize, column: u16, cwd: &Path) -> Option<Link> {
    let rows = &snapshot.lines;
    let line = rows.get(row)?;
    if let Some(span) = line
        .hyperlinks
        .iter()
        .find(|span| span.start <= column && column < span.end)
    {
        return Some(Link {
            url: safe_url(&span.uri)?,
            spans: vec![(row, span.start, span.end)],
            labelled: true,
        });
    }
    let hovered = (row, usize::from(column));
    line.cells.get(hovered.1)?;
    // A nearest opening quote may be on the preceding soft-wrapped row.
    // Walk a bounded local region; never concatenate the whole logical line.
    let mut position = hovered;
    let mut scanned = 0;
    while let Some(previous) = previous(rows, position) {
        scanned += 1;
        if scanned >= MAX_TOKEN_CELLS {
            break;
        }
        position = previous;
        let delimiter = rows[position.0].cells[position.1].text.as_str();
        if matches!(delimiter, "\"" | "'" | "`") {
            // A quote immediately followed by :line[:column] closes a path.
            // Continue backward to its opening quote when hovering the suffix.
            if next(rows, position)
                .is_some_and(|next| rows[next.0].cells[next.1].text.as_str() == ":")
            {
                continue;
            }
            let mut positions = Vec::new();
            let mut next_position = position;
            while let Some(next) = next(rows, next_position) {
                scanned += 1;
                if scanned > MAX_TOKEN_CELLS {
                    break;
                }
                next_position = next;
                let cell = &rows[next.0].cells[next.1];
                if cell.text.as_str() == delimiter {
                    positions.extend(quoted_position_suffix(rows, next));
                    if positions.contains(&hovered)
                        && let Some(link) = from_positions(rows, &positions, hovered, cwd, true)
                    {
                        return Some(link);
                    }
                    break;
                }
                if cell.style.invisible {
                    break;
                }
                positions.push(next);
            }
        }
    }
    if boundary(line, hovered.1) {
        return None;
    }
    let mut first = hovered;
    let mut length = 1;
    while let Some(position) = previous(rows, first) {
        if boundary(&rows[position.0], position.1) {
            break;
        }
        length += 1;
        if length > MAX_TOKEN_CELLS {
            return None;
        }
        first = position;
    }
    let mut positions = Vec::new();
    let mut position = first;
    loop {
        positions.push(position);
        if positions.len() > MAX_TOKEN_CELLS {
            return None;
        }
        match next(rows, position) {
            Some(next) if !boundary(&rows[next.0], next.1) => position = next,
            _ => break,
        }
    }
    from_positions(rows, &positions, hovered, cwd, false)
}

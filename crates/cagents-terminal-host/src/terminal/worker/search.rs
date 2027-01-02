//! Bounded scrollback search on the terminal-owner thread: the matcher the
//! live emulator and completed rows share, and Ghostty selection text.
use crate::terminal::SearchMatch;
use std::collections::VecDeque;

/// The matches one search reports. Past this many it keeps the newest, which
/// are nearest to where a terminal is read.
const MATCH_LIMIT: usize = 10_000;

/// Rows formatted at a time.
const ROWS_PER_BATCH: u64 = 512;

/// Streaming matching shared by the live emulator and immutable completed rows.
pub(super) struct Matcher {
    query: String,
    finder: memchr::memmem::Finder<'static>,
    case_sensitive: bool,
    query_is_ascii: bool,
    first_byte: u8,
    first_byte_alt: u8,
    text: String,
    starts: Vec<Option<(u64, u16)>>,
    ends: Vec<Option<(u64, u16)>>,
    matches: VecDeque<SearchMatch>,
    truncated: bool,
}

impl Matcher {
    pub(super) fn new(query: &str, case_sensitive: bool) -> Self {
        use unicode_casefold::UnicodeCaseFold;
        let query = if case_sensitive {
            query.to_owned()
        } else {
            query.case_fold().collect()
        };
        let finder = memchr::memmem::Finder::new(query.as_bytes()).into_owned();
        let query_is_ascii = query.is_ascii();
        let first_byte = query.as_bytes().first().copied().unwrap_or(0);
        let first_byte_alt = if !case_sensitive && first_byte.is_ascii_lowercase() {
            first_byte.to_ascii_uppercase()
        } else {
            first_byte
        };
        Self {
            query,
            finder,
            case_sensitive,
            query_is_ascii,
            first_byte,
            first_byte_alt,
            text: String::new(),
            starts: Vec::new(),
            ends: Vec::new(),
            matches: VecDeque::new(),
            truncated: false,
        }
    }

    fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    fn push_match(&mut self, found: SearchMatch) {
        if self.matches.len() == MATCH_LIMIT {
            self.truncated = true;
            self.matches.pop_front();
        }
        self.matches.push_back(found);
    }

    /// True if an ASCII row's trailing `query.len() - 1` bytes could start a
    /// match that continues across a wrap boundary onto the next row.
    fn ascii_row_can_start_wrapped(&self, bytes: &[u8]) -> bool {
        if self.query.len() <= 1 || self.first_byte >= 0x80 || bytes.is_empty() {
            return false;
        }
        let tail_start = bytes.len().saturating_sub(self.query.len() - 1);
        let tail = &bytes[tail_start..];
        if self.first_byte == self.first_byte_alt {
            memchr::memchr(self.first_byte, tail).is_some()
        } else {
            memchr::memchr2(self.first_byte, self.first_byte_alt, tail).is_some()
        }
    }

    /// Matches a single ASCII row that has no pending wrapped prefix and cannot
    /// start a match across the row's right boundary, avoiding all coordinate
    /// map allocations and (for misses) any text copying or lowercasing.
    fn match_standalone_ascii_row(&mut self, text: &str, row: u64) {
        debug_assert!(self.text.is_empty());
        debug_assert!(text.is_ascii() && text.len() <= usize::from(u16::MAX));
        let qlen = self.query.len();
        if qlen == 0 || !self.query_is_ascii || text.len() < qlen {
            return;
        }
        let bytes = text.as_bytes();
        if self.case_sensitive {
            let mut offset = 0;
            while let Some(found) = self.finder.find(&bytes[offset..]) {
                let start = offset + found;
                let end = start + qlen;
                self.push_match(SearchMatch {
                    start_row: row,
                    start_column: start as u16,
                    end_row: row,
                    end_column: end as u16,
                });
                offset = end;
            }
            return;
        }
        let first_hit = if self.first_byte == self.first_byte_alt {
            memchr::memchr(self.first_byte, bytes)
        } else {
            memchr::memchr2(self.first_byte, self.first_byte_alt, bytes)
        };
        let Some(first_hit) = first_hit else {
            return;
        };
        if first_hit + qlen > bytes.len() {
            return;
        }
        self.text.push_str(&text[first_hit..]);
        self.text.make_ascii_lowercase();
        let mut offset = 0;
        while let Some(found) = self.finder.find(&self.text.as_bytes()[offset..]) {
            let start = offset + found;
            let end = start + qlen;
            self.push_match(SearchMatch {
                start_row: row,
                start_column: (first_hit + start) as u16,
                end_row: row,
                end_column: (first_hit + end) as u16,
            });
            offset = end;
        }
        self.text.clear();
    }

    /// True if already-folded row bytes can either contain a match or start a
    /// match continuing across a wrap boundary onto the next row.
    fn folded_bytes_can_match_or_wrap(&self, folded: &[u8], may_wrap: bool) -> bool {
        if self.finder.find(folded).is_some() {
            return true;
        }
        if may_wrap && self.query.len() > 1 && !folded.is_empty() {
            let tail_start = folded.len().saturating_sub(self.query.len() - 1);
            if memchr::memchr(self.first_byte, &folded[tail_start..]).is_some() {
                return true;
            }
        }
        false
    }

    pub(super) fn append(&mut self, character: char, row: u64, column: u16, end_column: u16) {
        use unicode_casefold::UnicodeCaseFold;
        let start = self.text.len();
        if self.case_sensitive || character.is_ascii() {
            self.text.push(if self.case_sensitive {
                character
            } else {
                character.to_ascii_lowercase()
            });
        } else {
            self.text.extend(std::iter::once(character).case_fold());
        }
        self.starts.resize(self.text.len(), None);
        self.ends.resize(self.text.len(), None);
        self.starts[start] = Some((row, column));
        self.ends[self.text.len() - 1] = Some((row, end_column));
    }

    /// Formatter ASCII rows have exactly one byte per terminal column. Append
    /// and fold the whole row before extending its coordinate maps once.
    pub(super) fn append_ascii_row(&mut self, text: &str, row: u64) {
        debug_assert!(text.is_ascii() && text.len() <= usize::from(u16::MAX));
        let start = self.text.len();
        self.text.push_str(text);
        if !self.case_sensitive {
            self.text[start..].make_ascii_lowercase();
        }
        self.starts
            .extend((0..text.len()).map(|column| Some((row, column as u16))));
        self.ends
            .extend((0..text.len()).map(|column| Some((row, column as u16 + 1))));
    }

    pub(super) fn finish_row(&mut self, wrapped: bool) {
        if self.query.is_empty() {
            self.text.clear();
            self.starts.clear();
            self.ends.clear();
            return;
        }
        let qlen = self.query.len();
        let mut offset = 0;
        while offset + qlen <= self.text.len() {
            // Reject impossible source boundaries before scanning further.
            if self.starts[offset].is_none() || self.ends[offset + qlen - 1].is_none() {
                offset += self.text[offset..].chars().next().unwrap().len_utf8();
                continue;
            }
            let Some(found) = self.finder.find(&self.text.as_bytes()[offset..]) else {
                // Retain only the unresolved suffix for a wrapped next row,
                // just as if every remaining candidate had been examined.
                offset = self.text.len() - qlen + 1;
                break;
            };
            let start = offset + found;
            let end = start + qlen;
            if let (Some((start_row, start_column)), Some((end_row, end_column))) =
                (self.starts[start], self.ends[end - 1])
            {
                self.push_match(SearchMatch {
                    start_row,
                    start_column,
                    end_row,
                    end_column,
                });
                offset = end;
            } else {
                // A hit within a case-fold expansion is not a whole source
                // character. Keep overlapping candidates eligible, advancing
                // by one scalar so the next search starts on a UTF-8 boundary.
                offset = start + self.text[start..].chars().next().unwrap().len_utf8();
            }
        }
        if wrapped {
            while !self.text.is_char_boundary(offset) {
                offset -= 1;
            }
            self.text.drain(..offset);
            self.starts.drain(..offset);
            self.ends.drain(..offset);
        } else {
            self.text.clear();
            self.starts.clear();
            self.ends.clear();
        }
    }

    pub(super) fn results(self) -> (Vec<SearchMatch>, bool) {
        (self.matches.into(), self.truncated)
    }
}

pub(super) fn unavailable() -> String {
    "The selected terminal output is no longer available".to_owned()
}

pub(super) fn selected_text(
    terminal: &ghostty_vt::Terminal<'_>,
    range: SearchMatch,
) -> Result<String, String> {
    use ghostty_vt::{
        fmt::{Format, Formatter, FormatterOptions},
        selection::Selection,
        terminal::{Point, PointCoordinate},
    };
    let total = terminal
        .scrollbar()
        .map_err(|error| error.to_string())?
        .total;
    let columns = terminal.cols().map_err(|error| error.to_string())?;
    if range.start_row > range.end_row
        || range.end_row >= total
        || range.end_column == 0
        || range.start_column >= columns
        || range.end_column > columns
    {
        return Err(unavailable());
    }
    let point = |row, x| terminal.grid_ref(Point::Screen(PointCoordinate { x, y: row as u32 }));
    let selection = Selection::new(
        point(range.start_row, range.start_column).map_err(|e| e.to_string())?,
        point(range.end_row, range.end_column - 1).map_err(|e| e.to_string())?,
        false,
    );
    let mut formatter = Formatter::new(
        terminal,
        FormatterOptions::new()
            .with_format(Format::Plain)
            .with_unwrap(true)
            .with_trim(true)
            .with_selection(&selection),
    )
    .map_err(|e| e.to_string())?;
    let length = formatter.format_len().map_err(|e| e.to_string())?;
    if length > crate::terminal::ipc::MAX_FRAME_BYTES - 4096 {
        return Err(
            "The selection exceeds the clipboard transfer limit (8 MiB). Select a smaller range."
                .into(),
        );
    }
    let mut bytes = vec![0; length];
    let written = formatter
        .format_buf(&mut bytes)
        .map_err(|e| e.to_string())?;
    bytes.truncate(written);
    String::from_utf8(bytes).map_err(|e| e.to_string())
}

pub(super) fn search(
    terminal: &ghostty_vt::Terminal<'_>,
    query: &str,
    case_sensitive: bool,
    cancelled: impl Fn() -> bool,
) -> Result<Option<(Vec<SearchMatch>, bool)>, ghostty_vt::Error> {
    use ghostty_vt::{
        fmt::{Format, Formatter, FormatterOptions},
        selection::Selection,
        terminal::{Point, PointCoordinate},
    };
    use unicode_casefold::UnicodeCaseFold;
    if query.is_empty() {
        return Ok(Some((Vec::new(), false)));
    }
    let total = terminal.scrollbar()?.total;
    let columns = terminal.cols()?;
    if columns == 0 || total == 0 {
        return Ok(Some((Vec::new(), false)));
    }
    // Build an O(P) page index once so every row lookup is O(1)-amortized
    // instead of walking the page list from row 0 (O(N^2 / P)). Falls back to
    // Point::Screen after a failed resize whose pages may differ in width.
    let page_index = terminal.screen_pages(columns - 1).ok();
    let resolve_row = |row: u64| -> Result<ghostty_vt::screen::GridRef<'_>, ghostty_vt::Error> {
        if let Some(pages) = &page_index {
            pages.row(row)
        } else {
            terminal.grid_ref(Point::Screen(PointCoordinate {
                x: columns - 1,
                y: row as u32,
            }))
        }
    };
    let mut formatter = Formatter::new(
        terminal,
        FormatterOptions::new()
            .with_format(Format::Plain)
            .with_unwrap(false)
            .with_trim(false),
    )?;
    let mut matcher = Matcher::new(query, case_sensitive);
    let query_has_edge_space = matcher.query.starts_with(' ') || matcher.query.ends_with(' ');
    let mut batch_bytes = Vec::new();
    let mut graphemes = vec!['\0'; 32];
    let mut fold_scratch = String::new();
    for first in (0..total).step_by(ROWS_PER_BATCH as usize) {
        if cancelled() {
            return Ok(None);
        }
        let end = (first + ROWS_PER_BATCH).min(total);
        let batch_len = (end - first) as usize;
        let selection = Selection::new(
            resolve_row(first)?.at_column(0)?,
            resolve_row(end - 1)?,
            false,
        );
        formatter.set_selection(Some(&selection))?;
        if !formatter.format_into_vec(&mut batch_bytes, &cancelled)? {
            return Ok(None);
        }
        let mut emitted = 0usize;
        for line_bytes in batch_bytes.split(|&byte| byte == b'\n').take(batch_len) {
            let row = first + emitted as u64;
            emitted += 1;
            let may_wrap = row + 1 < total;
            if matcher.is_empty() && line_bytes.is_ascii() {
                // SAFETY: `is_ascii()` guarantees valid UTF-8.
                let line = unsafe { std::str::from_utf8_unchecked(line_bytes) };
                if !may_wrap || !matcher.ascii_row_can_start_wrapped(line_bytes) {
                    matcher.match_standalone_ascii_row(line, row);
                    continue;
                }
                let wrapped = resolve_row(row)?.row()?.is_wrapped()?;
                if !wrapped {
                    matcher.match_standalone_ascii_row(line, row);
                    continue;
                }
                matcher.append_ascii_row(line, row);
                matcher.finish_row(true);
                continue;
            }
            if matcher.is_empty() && !line_bytes.is_ascii() && !query_has_edge_space {
                let can_match = if case_sensitive {
                    matcher.folded_bytes_can_match_or_wrap(line_bytes, may_wrap)
                } else {
                    fold_scratch.clear();
                    for ch in String::from_utf8_lossy(line_bytes).chars() {
                        if ch.is_ascii() {
                            fold_scratch.push(ch.to_ascii_lowercase());
                        } else {
                            fold_scratch.extend(std::iter::once(ch).case_fold());
                        }
                    }
                    matcher.folded_bytes_can_match_or_wrap(fold_scratch.as_bytes(), may_wrap)
                };
                if !can_match {
                    continue;
                }
            }
            let last = resolve_row(row)?;
            let row_flags = last.row()?.flags()?;
            if line_bytes.is_ascii() {
                // SAFETY: `is_ascii()` guarantees valid UTF-8.
                let line = unsafe { std::str::from_utf8_unchecked(line_bytes) };
                matcher.append_ascii_row(line, row);
            } else {
                // Read the owner's real cells for Unicode rows. Width tables
                // cannot reproduce both grapheme and legacy terminal modes.
                for x in 0..columns {
                    let point = last.at_column(x)?;
                    let cell = point.cell()?;
                    let width = match cell.wide()? {
                        ghostty_vt::screen::CellWide::SpacerTail
                        | ghostty_vt::screen::CellWide::SpacerHead => continue,
                        ghostty_vt::screen::CellWide::Wide => 2,
                        ghostty_vt::screen::CellWide::Narrow => 1,
                    };
                    if !cell.has_text()? {
                        matcher.append(' ', row, x, x + width);
                        continue;
                    }
                    if !row_flags.grapheme {
                        if let Some(character) = cell.codepoint()? {
                            matcher.append(character, row, x, x + width);
                        } else {
                            matcher.append(' ', row, x, x + width);
                        }
                        continue;
                    }
                    let length = match point.graphemes(&mut graphemes) {
                        Err(ghostty_vt::Error::OutOfSpace { required }) => {
                            graphemes.resize(required, '\0');
                            point.graphemes(&mut graphemes)?
                        }
                        result => result?,
                    };
                    if length == 0 {
                        matcher.append(' ', row, x, x + width);
                    } else {
                        for character in &graphemes[..length] {
                            matcher.append(*character, row, x, x + width);
                        }
                    }
                }
            }
            matcher.finish_row(may_wrap && row_flags.wrapped);
        }
        // If the formatter omitted trailing blank rows in this batch while a
        // wrapped prefix is still pending, flush against those blank rows so
        // an unwrapped blank row does not join with the next batch.
        for blank_row in (first + emitted as u64)..end {
            if matcher.is_empty() {
                break;
            }
            let wrapped = blank_row + 1 < total && resolve_row(blank_row)?.row()?.is_wrapped()?;
            matcher.finish_row(wrapped);
        }
    }
    Ok(Some(matcher.results()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ghostty_vt::{Terminal, TerminalOptions};

    // Independent whole-logical-line oracle: deliberately scan each byte,
    // rather than sharing the streaming matcher's search or suffix handling.
    fn reference_matches(
        rows: &[(&str, bool)],
        query: &str,
        case_sensitive: bool,
    ) -> Vec<SearchMatch> {
        use unicode_casefold::UnicodeCaseFold;
        let query = if case_sensitive {
            query.to_owned()
        } else {
            query.case_fold().collect()
        };
        if query.is_empty() {
            return Vec::new();
        }
        let mut text = String::new();
        let mut starts = Vec::new();
        let mut ends = Vec::new();
        let mut matches = Vec::new();
        for (row, (line, wrapped)) in rows.iter().enumerate() {
            for (column, character) in line.chars().enumerate() {
                let start = text.len();
                if case_sensitive {
                    text.push(character);
                } else {
                    text.extend(std::iter::once(character).case_fold());
                }
                starts.resize(text.len(), None);
                ends.resize(text.len(), None);
                starts[start] = Some((row as u64, column as u16));
                ends[text.len() - 1] = Some((row as u64, column as u16 + 1));
            }
            if *wrapped && row + 1 < rows.len() {
                continue;
            }
            let mut offset = 0;
            while offset + query.len() <= text.len() {
                let end = offset + query.len();
                if let (Some((start_row, start_column)), Some((end_row, end_column))) =
                    (starts[offset], ends[end - 1])
                    && text.get(offset..end) == Some(query.as_str())
                {
                    matches.push(SearchMatch {
                        start_row,
                        start_column,
                        end_row,
                        end_column,
                    });
                    offset = end;
                } else {
                    offset += 1;
                }
            }
            text.clear();
            starts.clear();
            ends.clear();
        }
        matches
    }

    #[test]
    fn streaming_matches_whole_line_oracle_with_unicode_and_wraps() {
        let texts = [
            "", "a", "ß", "é", "日", "ﬃ", "İ", "aa", "sß", "ßs", "aé", "éa",
        ];
        let queries = [
            "", "a", "aa", "s", "ss", "sss", "é", "aé", "éa", "i", "\u{307}", "İ", "ffi", "fi",
            "日", "日a",
        ];
        for left in texts {
            for right in texts {
                for wrapped in [false, true] {
                    let rows = [(left, wrapped), (right, true), ("aßé日", false)];
                    for query in queries {
                        for case_sensitive in [false, true] {
                            let mut matcher = Matcher::new(query, case_sensitive);
                            for (row, (text, wrap)) in rows.iter().enumerate() {
                                for (column, character) in text.chars().enumerate() {
                                    matcher.append(
                                        character,
                                        row as u64,
                                        column as u16,
                                        column as u16 + 1,
                                    );
                                }
                                matcher.finish_row(*wrap);
                            }
                            assert_eq!(
                                matcher.results(),
                                (reference_matches(&rows, query, case_sensitive), false),
                                "rows={rows:?} query={query:?} case_sensitive={case_sensitive}"
                            );
                        }
                    }
                }
            }
        }
        let rows = [("日é", true), ("ß日", true), ("éß", false)];
        let mut matcher = Matcher::new("日éß日éß", false);
        for (row, (text, wrapped)) in rows.iter().enumerate() {
            for (column, character) in text.chars().enumerate() {
                matcher.append(character, row as u64, column as u16, column as u16 + 1);
            }
            matcher.finish_row(*wrapped);
        }
        assert_eq!(
            matcher.results().0,
            reference_matches(&rows, "日éß日éß", false)
        );
    }

    #[test]
    fn past_the_result_limit_the_newest_matches_are_kept() {
        for count in [10_000, 10_001, 10_500] {
            let mut matcher = Matcher::new("ss", false);
            for row in 0..count {
                matcher.append('ß', row, 0, 1);
                matcher.finish_row(false);
            }
            let (matches, truncated) = matcher.results();
            assert_eq!(matches.len(), 10_000);
            assert_eq!(matches[0].start_row, count - 10_000);
            assert_eq!(matches[9_999].start_row, count - 1);
            assert_eq!(truncated, count > 10_000);
        }
    }

    #[test]
    fn ascii_batch_preserves_maps_after_wrapped_unicode_and_case_folding() {
        for case_sensitive in [false, true] {
            for query in ["ssAB", "éAB", "AB", "ab", "BC日", "日ss"] {
                let mut batched = Matcher::new(query, case_sensitive);
                let mut scalar = Matcher::new(query, case_sensitive);
                for (row, text) in ["ßé", "ABC", "日ß", "", "AB"].iter().enumerate() {
                    if text.is_ascii() {
                        batched.append_ascii_row(text, row as u64);
                    } else {
                        for (column, character) in text.chars().enumerate() {
                            batched.append(character, row as u64, column as u16, column as u16 + 1);
                        }
                    }
                    for (column, character) in text.chars().enumerate() {
                        scalar.append(character, row as u64, column as u16, column as u16 + 1);
                    }
                    assert_eq!(batched.text, scalar.text);
                    assert_eq!(batched.starts, scalar.starts);
                    assert_eq!(batched.ends, scalar.ends);
                    batched.finish_row(true);
                    scalar.finish_row(true);
                }
                assert_eq!(batched.results(), scalar.results());
            }
        }
    }

    /// Opt-in, in-process owner-thread workload. Run in release mode; the
    /// formatter and cell lookups are included in the live measurements.
    #[test]
    #[ignore]
    fn benchmark_search() {
        use std::time::Instant;
        let workloads = [
            (
                "ascii-miss",
                "Build STEP completed successfully. ".repeat(4),
                "missing needle",
                false,
                false,
            ),
            (
                "ascii-hits",
                "Build STEP completed successfully. ".repeat(4),
                "step",
                false,
                false,
            ),
            (
                "wrapped-prefix",
                "a".repeat(128),
                &("a".repeat(512) + "b"),
                true,
                true,
            ),
            (
                "unicode",
                "日 Straße É 👩‍💻 completed. ".repeat(4),
                "STRASSE",
                false,
                false,
            ),
            (
                "unicode-expansion-miss",
                "ß".repeat(128),
                &"s".repeat(511),
                false,
                true,
            ),
            (
                "unicode-miss",
                "日 Straße É 👩‍💻 completed. ".repeat(4),
                "missing needle",
                false,
                false,
            ),
        ];
        for (name, text, query, case_sensitive, wrapped) in workloads {
            let mut samples = Vec::new();
            for _ in 0..5 {
                let started = Instant::now();
                let mut matcher = Matcher::new(query, case_sensitive);
                for row in 0..40_000 {
                    if text.is_ascii() {
                        matcher.append_ascii_row(&text, row);
                    } else {
                        for (column, character) in text.chars().enumerate() {
                            matcher.append(character, row, column as u16, column as u16 + 1);
                        }
                    }
                    matcher.finish_row(wrapped);
                }
                let (matches, truncated) = matcher.results();
                let count = matches.len();
                std::hint::black_box((matches, truncated));
                samples.push(started.elapsed().as_micros());
                assert_eq!(
                    (count, truncated),
                    if name == "ascii-hits" || name == "unicode" {
                        (10_000, true)
                    } else {
                        (0, false)
                    }
                );
            }
            samples.sort_unstable();
            println!(
                "matcher {name}: median_us={} samples_us={samples:?}",
                samples[2]
            );
        }
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 128,
            rows: 24,
            max_scrollback: 8 * 1024 * 1024,
        })
        .unwrap();
        for _ in 0..30_000 {
            terminal.vt_write(
                b"Build STEP completed successfully. Build STEP completed successfully.\r\n",
            );
        }
        let mut boxes = Terminal::new(TerminalOptions {
            cols: 128,
            rows: 24,
            max_scrollback: 64 * 1024 * 1024,
        })
        .unwrap();
        for _ in 0..60_000 {
            boxes.vt_write("│ Build completed. ─────────── │\r\n".as_bytes());
        }
        println!("live rows={}", terminal.scrollbar().unwrap().total);
        println!("live unicode rows={}", boxes.scrollbar().unwrap().total);
        assert!(terminal.scrollbar().unwrap().total > 5_000);
        for (terminal, name, query) in [
            (&terminal, "ascii", "missing needle"),
            (&terminal, "ascii", "STEP"),
            (&boxes, "unicode", "missing needle"),
        ] {
            let mut samples = Vec::new();
            for _ in 0..5 {
                let started = Instant::now();
                let (matches, truncated) =
                    search(terminal, query, false, || false).unwrap().unwrap();
                let count = matches.len();
                std::hint::black_box((matches, truncated));
                samples.push(started.elapsed().as_micros());
                assert_eq!(
                    (count, truncated),
                    if query == "STEP" {
                        (10_000, true)
                    } else {
                        (0, false)
                    }
                );
            }
            samples.sort_unstable();
            println!(
                "live {name} {query:?}: median_us={} samples_us={samples:?}",
                samples[2]
            );
        }
    }
    #[test]
    fn searches_history_wrapped_text_and_unicode_grid_columns() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 8,
            rows: 2,
            max_scrollback: 100,
        })
        .unwrap();
        terminal.vt_write("old hit\r\nhttps://example.org\r\n日hit\r\nlast".as_bytes());
        let (matches, truncated) = search(&terminal, "hit", false, || false).unwrap().unwrap();
        assert_eq!(matches.len(), 2);
        assert!(!truncated);
        assert_eq!(matches[1].start_column, 2);
        let (wrapped, _) = search(&terminal, "https://example.org", true, || false)
            .unwrap()
            .unwrap();
        assert_eq!(wrapped.len(), 1);
        assert!(wrapped[0].end_row > wrapped[0].start_row);
        assert!(
            search(&terminal, "HIT", true, || false)
                .unwrap()
                .unwrap()
                .0
                .is_empty()
        );
        assert!(search(&terminal, "hit", false, || true).unwrap().is_none());
        let total = terminal.scrollbar().unwrap().total;
        let copied = selected_text(
            &terminal,
            SearchMatch {
                start_row: 0,
                start_column: 0,
                end_row: total - 1,
                end_column: 8,
            },
        )
        .unwrap();
        assert!(copied.contains("old hit"), "{copied:?}");
        assert!(copied.contains("https://example.org"), "{copied:?}");
    }
    #[test]
    fn wide_combining_and_wrapped_rows_match_throughout_a_long_history() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 80,
            rows: 2,
            max_scrollback: 8 * 1024 * 1024,
        })
        .unwrap();
        // One column is left for the second wide character, so it starts the
        // next row and leaves a spacer behind.
        let line = format!("日e\u{301}hit{}日日x\r\n", "-".repeat(73));
        for _ in 0..1_000 {
            terminal.vt_write(line.as_bytes());
        }
        let last = terminal
            .grid_ref(ghostty_vt::terminal::Point::Screen(
                ghostty_vt::terminal::PointCoordinate { x: 0, y: 1_999 },
            ))
            .unwrap();
        assert!(last.page_row() < 1_999, "the history spans several pages");
        for (query, start, end) in [
            ("hit", (0, 3), (0, 6)),
            ("e\u{301}", (0, 2), (0, 3)),
            ("-日日x", (0, 78), (1, 5)),
        ] {
            let (matches, truncated) = search(&terminal, query, true, || false).unwrap().unwrap();
            let expected: Vec<_> = (0..1_000)
                .map(|line| SearchMatch {
                    start_row: line * 2 + start.0,
                    start_column: start.1,
                    end_row: line * 2 + end.0,
                    end_column: end.1,
                })
                .collect();
            assert_eq!(matches, expected, "{query}");
            assert!(!truncated);
        }
    }

    #[test]
    fn unicode_case_folding_uses_actual_grapheme_cell_columns() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 40,
            rows: 2,
            max_scrollback: 10,
        })
        .unwrap();
        terminal.vt_write("\u{1b}[?2027h👩‍💻hit É Straße".as_bytes());
        let find = |query, case| search(&terminal, query, case, || false).unwrap().unwrap().0;
        assert_eq!(find("hit", true)[0].start_column, 2);
        assert_eq!(find("é", false)[0].start_column, 6);
        assert!(find("é", true).is_empty());
        assert_eq!(find("STRASSE", false)[0].start_column, 8);
        // A partial case-fold expansion must not match half of one source cell.
        assert_eq!(find("s", false).len(), 1);
        assert_eq!(
            find("ss", false)[0].end_column - find("ss", false)[0].start_column,
            1
        );
    }

    #[test]
    fn searches_across_formatter_batches_and_copy_preserves_wrap_spaces() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 8,
            rows: 2,
            max_scrollback: 1024 * 1024,
        })
        .unwrap();
        // "nee" ends the first batch and "dle" begins the second.
        let before = ROWS_PER_BATCH as usize * 8 - 3;
        terminal.vt_write(format!("{}needle", "x".repeat(before)).as_bytes());
        let (matches, _) = search(&terminal, "needle", true, || false)
            .unwrap()
            .unwrap();
        assert_eq!(
            matches,
            [SearchMatch {
                start_row: ROWS_PER_BATCH - 1,
                start_column: 5,
                end_row: ROWS_PER_BATCH,
                end_column: 3,
            }]
        );
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 8,
            rows: 2,
            max_scrollback: 10,
        })
        .unwrap();
        terminal.vt_write(b"abc   deF");
        assert_eq!(
            selected_text(
                &terminal,
                SearchMatch {
                    start_row: 0,
                    start_column: 0,
                    end_row: 1,
                    end_column: 1
                }
            )
            .unwrap(),
            "abc   deF"
        );
    }

    // Brute-force terminal search oracle: reads every row and column through
    // Point::Screen with zero fast-skip, zero page indexing, and zero batching.
    fn brute_force_terminal_search(
        terminal: &Terminal<'_>,
        query: &str,
        case_sensitive: bool,
    ) -> (Vec<SearchMatch>, bool) {
        use ghostty_vt::terminal::{Point, PointCoordinate};
        if query.is_empty() {
            return (Vec::new(), false);
        }
        let total = terminal.scrollbar().unwrap().total;
        let columns = terminal.cols().unwrap();
        let mut matcher = Matcher::new(query, case_sensitive);
        let mut graphemes = vec!['\0'; 32];
        for row in 0..total {
            let last = terminal
                .grid_ref(Point::Screen(PointCoordinate {
                    x: columns - 1,
                    y: row as u32,
                }))
                .unwrap();
            for x in 0..columns {
                let point = last.at_column(x).unwrap();
                let cell = point.cell().unwrap();
                let width = match cell.wide().unwrap() {
                    ghostty_vt::screen::CellWide::SpacerTail
                    | ghostty_vt::screen::CellWide::SpacerHead => continue,
                    ghostty_vt::screen::CellWide::Wide => 2,
                    ghostty_vt::screen::CellWide::Narrow => 1,
                };
                let length = match point.graphemes(&mut graphemes) {
                    Err(ghostty_vt::Error::OutOfSpace { required }) => {
                        graphemes.resize(required, '\0');
                        point.graphemes(&mut graphemes).unwrap()
                    }
                    result => result.unwrap(),
                };
                if length == 0 {
                    matcher.append(' ', row, x, x + width);
                } else {
                    for character in &graphemes[..length] {
                        matcher.append(*character, row, x, x + width);
                    }
                }
            }
            let wrapped = last.row().unwrap().is_wrapped().unwrap() && row + 1 < total;
            matcher.finish_row(wrapped);
        }
        matcher.results()
    }

    #[test]
    fn fast_skip_matches_brute_force_oracle_across_pages_unicode_and_wraps() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 16,
            rows: 4,
            max_scrollback: 4 * 1024 * 1024,
        })
        .unwrap();
        // The row the cursor is on, counted from the oldest.
        let row = |terminal: &Terminal<'_>| {
            let total = terminal.scrollbar().unwrap().total;
            total - total.min(4) + u64::from(terminal.cursor_y().unwrap())
        };
        // Has the next line written begin `before` rows ahead of a batch.
        let approach = |terminal: &mut Terminal<'_>, before: u64| {
            while !(row(terminal) + before).is_multiple_of(ROWS_PER_BATCH) {
                terminal.vt_write(b"filler\r\n");
            }
        };
        // Mix ASCII, box-drawing Unicode, wide chars, combining marks,
        // case-fold expansions, blank rows, and wrapped lines across more rows
        // than a batch has (and several Ghostty pages).
        terminal.vt_write(b"\x1b[?2027h");
        for i in 0..420u32 {
            match i % 7 {
                0 => terminal.vt_write(format!("plain-{i:03}\r\n").as_bytes()),
                1 => terminal.vt_write(b"0123456789abcDEFwrapTarget\r\n"),
                2 => terminal.vt_write("│ box ─ STEP │\r\n".as_bytes()),
                3 => terminal.vt_write("aaaaaaaaaaaaaaß日wrap\r\n".as_bytes()),
                4 => terminal.vt_write("prefix_e\u{301}👩‍💻_endXYZ\r\n".as_bytes()),
                5 => terminal.vt_write(b"\r\n"),
                _ => terminal.vt_write("0123456789abﬃEnd\r\n".as_bytes()),
            }
        }
        assert!(row(&terminal) > ROWS_PER_BATCH);
        // Span a wrapped ASCII-to-Unicode match right across a batch boundary.
        approach(&mut terminal, 1);
        terminal.vt_write(b"zzzzzzzzzzzzzzz");
        terminal.vt_write("a日wrapAcross\r\n".as_bytes());
        // Wrapped ASCII match whose prefix starts at the very last column.
        approach(&mut terminal, 1);
        terminal.vt_write(b"...............M");
        terminal.vt_write(b"ATCH_BOUNDARY\r\n");
        // A batch that ends in blank rows, the first of which a wrapped line
        // ran on into before it was erased, and one that begins with some.
        approach(&mut terminal, 3);
        let wrapped = row(&terminal);
        terminal.vt_write(b"...............G");
        terminal.vt_write(b"one\r\x1b[2K\r\n\r\nONE_IN_NEXT\r\n");
        let is_wrapped = |row: u64| {
            use ghostty_vt::terminal::{Point, PointCoordinate};
            let point = Point::Screen(PointCoordinate {
                x: 0,
                y: row as u32,
            });
            terminal
                .grid_ref(point)
                .unwrap()
                .row()
                .unwrap()
                .is_wrapped()
                .unwrap()
        };
        assert!(is_wrapped(wrapped) && !is_wrapped(wrapped + 1));
        approach(&mut terminal, 1);
        terminal.vt_write(b"...............H");
        terminal.vt_write(b"alf\r\x1b[2K\r\n\r\nalf_IN_NEXT\r\n");

        let queries = [
            "missing",
            "plain",
            "STEP",
            "step",
            "defwrap",
            "DEFwrapTarget",
            "ss日wrap",
            "s",
            "ss",
            "ffiEnd",
            "e\u{301}",
            "a日wrap",
            "match_boundary",
            "MATCH_BOUNDARY",
            "gone",
            "one_in",
            "half",
            "box ─ STEP",
            "👩‍💻_end",
        ];
        for query in queries {
            for case_sensitive in [false, true] {
                let got = search(&terminal, query, case_sensitive, || false)
                    .unwrap()
                    .unwrap();
                let expected = brute_force_terminal_search(&terminal, query, case_sensitive);
                assert_eq!(
                    got, expected,
                    "fast-skip mismatch for query={query:?} case_sensitive={case_sensitive}"
                );
            }
        }
    }

    #[test]
    fn standalone_fast_path_caps_at_newest_10000_matches() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 32,
            rows: 4,
            max_scrollback: 16 * 1024 * 1024,
        })
        .unwrap();
        for i in 0..10_250u32 {
            terminal.vt_write(format!("line {i:05} HIT!\r\n").as_bytes());
        }
        for case_sensitive in [false, true] {
            let (matches, truncated) = search(&terminal, "HIT", case_sensitive, || false)
                .unwrap()
                .unwrap();
            assert!(truncated);
            assert_eq!(matches.len(), MATCH_LIMIT);
            assert_eq!(matches[0].start_row, 250);
            assert_eq!(matches[0].start_column, 11);
            assert_eq!(matches[MATCH_LIMIT - 1].start_row, 10_249);
            assert_eq!(matches[MATCH_LIMIT - 1].end_column, 14);
        }
    }
}

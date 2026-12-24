//! The selected lines of a comparison, as something to paste elsewhere: a
//! patch, or where they are.
use super::diff_selection::{OLD, UNIFIED, line};
use crate::diff_view::{DiffHunk, DiffMode, DiffModel, DiffRowKind, FOLD_CONTEXT};
use crate::text_selection::document::Side;
use std::fmt::Write as _;
use std::ops::Range;
use std::path::Path;

/// How much of a selection a message quotes; an agent reads the rest from the
/// file, whose lines the quote names.
const QUOTED_LINES: usize = 200;
const QUOTED_BYTES: usize = 16 * 1024;

/// The whole lines a selection takes from a comparison. In the split layout a
/// row is a change with both its lines, whichever side was selected.
pub(super) struct Lines<'a> {
    model: &'a DiffModel,
    mode: DiffMode,
    rows: Range<usize>,
}

impl<'a> Lines<'a> {
    pub(super) fn new(model: &'a DiffModel, mode: DiffMode, rows: Range<usize>) -> Self {
        let count = model.row_count(mode);
        Self {
            model,
            mode,
            rows: rows.start.min(count)..rows.end.min(count),
        }
    }

    /// The 1-based old and new line of each row, and whether the row changes
    /// them.
    fn numbers(&self) -> impl Iterator<Item = (Option<u32>, Option<u32>, bool)> + '_ {
        self.rows.clone().map(|row| match self.mode {
            DiffMode::Inline => {
                let row = &self.model.inline_rows[row];
                (row.old_line, row.new_line, row.kind != DiffRowKind::Context)
            }
            DiffMode::Split => {
                let row = &self.model.split_rows[row];
                (row.old_line, row.new_line, row.kind != DiffRowKind::Context)
            }
        })
    }

    /// Whether any of them was added or removed.
    pub(super) fn has_change(&self) -> bool {
        self.numbers().any(|(_, _, changed)| changed)
    }

    /// The lines as a message to an agent begins, with room below for the
    /// question: where they are, of which `comparison`, and what they say. A
    /// long selection gives its first lines and says how many there are.
    pub(super) fn quote(
        &self,
        old_path: &Path,
        path: &Path,
        side: Side,
        comparison: &str,
    ) -> Option<String> {
        let reference = self.reference(old_path, path, side == OLD)?;
        let texts = || {
            self.rows
                .clone()
                .filter_map(|row| Some((row, line(self.model, side, row)?)))
        };
        // Removed lines beside others need their signs to be told apart.
        let signs = side == UNIFIED && {
            let removed = |row: usize| self.model.inline_rows[row].kind == DiffRowKind::Deletion;
            self.rows.clone().any(removed) && !self.rows.clone().all(removed)
        };
        let count = texts().count();
        let mut code = String::new();
        let mut shown = 0;
        for (row, text) in texts().take(QUOTED_LINES) {
            if shown > 0 && code.len() + text.len() > QUOTED_BYTES {
                break;
            }
            if signs {
                code.push(match self.model.inline_rows[row].kind {
                    DiffRowKind::Deletion => '-',
                    DiffRowKind::Addition => '+',
                    _ => ' ',
                });
            }
            code.push_str(text);
            code.push('\n');
            shown += 1;
        }
        let language = if signs {
            "diff"
        } else {
            path.extension()
                .and_then(|extension| extension.to_str())
                .filter(|extension| extension.chars().all(char::is_alphanumeric))
                .unwrap_or("")
        };
        // Longer than any run of backticks in the code, which would end it.
        let ticks = code
            .split(|character| character != '`')
            .map(str::len)
            .max()
            .unwrap_or(0);
        let fence = "`".repeat((ticks + 1).max(3));
        let mut quote = format!("About {reference}, in {comparison}:\n\n");
        let _ = write!(quote, "{fence}{language}\n{code}{fence}\n");
        if shown < count {
            let _ = writeln!(quote, "(The first {shown} of {count} lines.)");
        }
        quote.push('\n');
        Some(quote)
    }

    /// Where the lines are, as `path:12` or `path:12-18`: in the new version,
    /// or in the old one when only that has them or `old` asks for it.
    pub(super) fn reference(&self, old_path: &Path, path: &Path, old: bool) -> Option<String> {
        let span = |of: fn((Option<u32>, Option<u32>, bool)) -> Option<u32>| {
            let mut lines = self.numbers().filter_map(of);
            let first = lines.next()?;
            Some((first, lines.last().unwrap_or(first)))
        };
        let new = (!old).then(|| span(|(_, new, _)| new)).flatten();
        let (path, (first, last), version) = match new {
            Some(lines) => (path, lines, ""),
            None => (old_path, span(|(old, _, _)| old)?, " (old)"),
        };
        let mut text = format!("{}:{first}", path.display());
        if last != first {
            let _ = write!(text, "-{last}");
        }
        text.push_str(version);
        Some(text)
    }

    /// A patch that makes only the selected changes to the old version. A
    /// removal that isn't selected is context, and an addition that isn't is
    /// left out. `None` when the selection changes nothing.
    pub(super) fn patch(&self, old_path: &Path, path: &Path) -> Option<String> {
        let mut removed = Vec::new();
        let mut added = Vec::new();
        for (old, new, changed) in self.numbers() {
            if changed {
                removed.extend(old.map(|line| line - 1));
                added.extend(new.map(|line| line - 1));
            }
        }
        if removed.is_empty() && added.is_empty() {
            return None;
        }
        let old_lines: Vec<&str> = self.model.before.split_inclusive('\n').collect();
        let new_lines: Vec<&str> = self.model.after.split_inclusive('\n').collect();
        let changes: Vec<Vec<Edit<'_>>> = self
            .model
            .hunks
            .iter()
            .filter_map(|hunk| edits(hunk, &removed, &added, &old_lines, &new_lines))
            .collect();
        let starts: Vec<Range<usize>> = self
            .model
            .hunks
            .iter()
            .filter(|hunk| touches(hunk, &removed, &added))
            .map(|hunk| hunk.before.start as usize..hunk.before.end as usize)
            .collect();

        let creates = self.model.absent[0];
        let deletes = self.model.absent[1] && removed.len() == old_lines.len();
        // A rename is a change of its own, which no selected line asks for.
        let name = if creates { path } else { old_path };
        let mode = if self.model.executable[usize::from(creates)] {
            "100755"
        } else {
            "100644"
        };
        let mut patch = header(name, mode, creates, deletes);

        // Blocks whose context would meet are one, as `git diff` writes them.
        let mut blocks: Vec<Range<usize>> = Vec::new();
        for (index, start) in starts.iter().enumerate() {
            match blocks.last_mut() {
                Some(block) if start.start <= starts[block.end - 1].end + 2 * FOLD_CONTEXT => {
                    block.end = index + 1;
                }
                _ => blocks.push(index..index + 1),
            }
        }
        let mut shift = 0isize;
        for block in blocks {
            let lead = starts[block.start].start.saturating_sub(FOLD_CONTEXT);
            let tail = (starts[block.end - 1].end + FOLD_CONTEXT).min(old_lines.len());
            let mut at = lead;
            let mut lines = Vec::new();
            for index in block {
                lines.extend(
                    old_lines[at..starts[index].start]
                        .iter()
                        .map(|line| Edit::Keep(line)),
                );
                lines.extend(changes[index].iter().copied());
                at = starts[index].end;
            }
            lines.extend(old_lines[at..tail].iter().map(|line| Edit::Keep(line)));
            write_block(&mut patch, &lines, lead, &mut shift);
        }
        Some(patch)
    }
}

#[derive(Clone, Copy)]
enum Edit<'a> {
    Keep(&'a str),
    Remove(&'a str),
    Add(&'a str),
}

fn within(lines: &[u32], range: &Range<u32>) -> Range<usize> {
    lines.partition_point(|line| *line < range.start)
        ..lines.partition_point(|line| *line < range.end)
}

fn touches(hunk: &DiffHunk, removed: &[u32], added: &[u32]) -> bool {
    !within(removed, &hunk.before).is_empty() || !within(added, &hunk.after).is_empty()
}

/// What the selected part of `hunk` does to its old lines. New lines go where
/// the last selected old one was, or after them all when none was selected.
fn edits<'a>(
    hunk: &DiffHunk,
    removed: &[u32],
    added: &[u32],
    old_lines: &[&'a str],
    new_lines: &[&'a str],
) -> Option<Vec<Edit<'a>>> {
    if !touches(hunk, removed, added) {
        return None;
    }
    let removed = &removed[within(removed, &hunk.before)];
    let added = added[within(added, &hunk.after)]
        .iter()
        .map(|line| Edit::Add(new_lines[*line as usize]));
    let mut edits: Vec<_> = hunk
        .before
        .clone()
        .map(|line| {
            let text = old_lines[line as usize];
            if removed.binary_search(&line).is_ok() {
                Edit::Remove(text)
            } else {
                Edit::Keep(text)
            }
        })
        .collect();
    let place = removed
        .last()
        .map_or(edits.len(), |line| (line - hunk.before.start) as usize + 1);
    edits.splice(place..place, added);
    Some(edits)
}

/// One `@@` block, whose first old line is `lead`. `shift` is how many lines
/// the blocks before it added.
fn write_block(patch: &mut String, lines: &[Edit<'_>], lead: usize, shift: &mut isize) {
    let old = lines
        .iter()
        .filter(|line| !matches!(line, Edit::Add(_)))
        .count();
    let new = lines
        .iter()
        .filter(|line| !matches!(line, Edit::Remove(_)))
        .count();
    // A side without lines names the line it follows.
    let first = |lead: usize, count: usize| if count == 0 { lead } else { lead + 1 };
    let _ = writeln!(
        patch,
        "@@ -{},{old} +{},{new} @@",
        first(lead, old),
        first(lead.saturating_add_signed(*shift), new),
    );
    *shift += new as isize - old as isize;

    let last_new = lines
        .iter()
        .rposition(|line| !matches!(line, Edit::Remove(_)));
    let mut put = |marker: char, line: &str, ended: bool| {
        patch.push(marker);
        patch.push_str(line);
        if !line.ends_with('\n') {
            patch.push('\n');
            if !ended {
                patch.push_str("\\ No newline at end of file\n");
            }
        }
    };
    for (index, line) in lines.iter().enumerate() {
        // Only the result's last line can be without its newline.
        let last = last_new == Some(index);
        match line {
            Edit::Remove(line) => put('-', line, false),
            Edit::Add(line) => put('+', line, !last),
            Edit::Keep(line) if last || line.ends_with('\n') => put(' ', line, false),
            Edit::Keep(line) => {
                put('-', line, false);
                put('+', line, true);
            }
        }
    }
}

/// `mode` is that of the file that comes or goes.
fn header(path: &Path, mode: &str, creates: bool, deletes: bool) -> String {
    let (old, new) = (named("a", path), named("b", path));
    let mut header = format!("diff --git {old} {new}\n");
    if creates {
        let _ = writeln!(header, "new file mode {mode}");
    } else if deletes {
        let _ = writeln!(header, "deleted file mode {mode}");
    }
    // Without the tab, a name with a space would end at it.
    let ended = |name: &str| {
        if name.contains(' ') && !name.starts_with('"') {
            format!("{name}\t")
        } else {
            name.to_owned()
        }
    };
    let side = |name: &str, absent: bool| {
        if absent {
            "/dev/null".to_owned()
        } else {
            ended(name)
        }
    };
    let _ = write!(
        header,
        "--- {}\n+++ {}\n",
        side(&old, creates),
        side(&new, deletes)
    );
    header
}

/// `path` under `prefix` as Git writes it, quoted when it has a character
/// that would end or change the name.
fn named(prefix: &str, path: &Path) -> String {
    let bytes = path.as_os_str().as_encoded_bytes();
    let plain = std::str::from_utf8(bytes)
        .ok()
        .filter(|path| !path.contains(|c: char| c.is_control() || c == '"' || c == '\\'));
    if let Some(path) = plain {
        return format!("{prefix}/{path}");
    }
    let mut name = format!("\"{prefix}/");
    for byte in bytes {
        match byte {
            b'"' => name.push_str("\\\""),
            b'\\' => name.push_str("\\\\"),
            b'\n' => name.push_str("\\n"),
            b'\t' => name.push_str("\\t"),
            b'\r' => name.push_str("\\r"),
            0x20..=0x7e => name.push(char::from(*byte)),
            _ => {
                let _ = write!(name, "\\{byte:03o}");
            }
        }
    }
    name.push('"');
    name
}

#[cfg(test)]
mod tests;

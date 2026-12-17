//! The gist of an agent's edit to a file: how much it changed and the first
//! lines it changed, as the desktop's edit card and the phone's show them.
//!
//! [`Preview`] keeps only a few lines however large the patch, so whoever
//! holds one walks what it kept, never the patch.

use crate::unified_diff;

/// The changed lines a card shows of each file.
pub const PREVIEW_LINES: usize = 4;
/// How much of a changed line a preview keeps. A card shows one line of
/// each, which fades where the card ends, so a minified line is not carried
/// whole into every frame that draws it.
pub const LINE_CHARS: usize = 240;
/// A changed line: added, or removed when not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub added: bool,
    pub text: Box<str>,
    /// Whether it is the first line shown of its hunk, which a card sets
    /// apart from the lines before it: they lie elsewhere in the file, or
    /// in another edit.
    pub opens: bool,
    /// Whether it starts a run of changed lines: the first shown of its
    /// hunk, or the first after an unchanged one. Lines removed in a run
    /// were replaced, if by anything, by the lines added in the same run.
    pub starts_run: bool,
}

/// What a card shows of one file's change, read from its patch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Preview {
    /// The lines the patch adds and removes, as the conversation's list of
    /// changed files counts them ([`unified_diff::counts`]), so a card and
    /// that list never disagree. `None` where they can't be counted.
    pub counts: Option<(u64, u64)>,
    /// Its first [`PREVIEW_LINES`] changed lines, in order.
    pub lines: Vec<Line>,
    /// Every changed line the patch shows, however its hunks add up.
    changed: u64,
}

/// A hunk's `@@ -start,count +start,count @@` line counts.
fn hunk_counts(line: &str) -> Option<(u64, u64)> {
    let ranges = line.strip_prefix("@@ -")?;
    let (old, rest) = ranges.split_once(" +")?;
    let (new, _) = rest.split_once(" @@")?;
    let count = |range: &str| -> Option<u64> {
        let (start, count) = range.split_once(',').unwrap_or((range, "1"));
        start.parse::<u64>().ok()?;
        count.parse().ok()
    };
    Some((count(old)?, count(new)?))
}

/// `text` as a preview keeps it: tabs as spaces, without its line ending,
/// cut to [`LINE_CHARS`].
fn kept(text: &str) -> Box<str> {
    let text = text.strip_suffix('\r').unwrap_or(text);
    let mut kept = String::with_capacity(text.len().min(LINE_CHARS));
    for (index, character) in text.chars().enumerate() {
        if index == LINE_CHARS {
            kept.push('…');
            break;
        }
        match character {
            '\t' => kept.push_str("    "),
            character => kept.push(character),
        }
    }
    kept.into_boxed_str()
}

impl Preview {
    /// Reads `diff`, the patch a provider reported for one file.
    ///
    /// The lines shown are read leniently: a hunk runs for as many lines as
    /// its header declares, so a file header after it is not taken for a
    /// removed line, and one whose header can't be read runs to the next.
    /// Where the patch can be counted, reading stops at the last line shown;
    /// only one that can't be is read to its end for what the card leaves
    /// out.
    pub fn read(diff: &str) -> Self {
        let mut preview = Self {
            counts: unified_diff::counts(diff),
            ..Self::default()
        };
        if let Some((added, removed)) = preview.counts {
            preview.changed = added.saturating_add(removed);
        }
        let start = if diff.starts_with("@@") {
            0
        } else {
            match diff.find("\n@@") {
                Some(at) => at + 1,
                None => return preview,
            }
        };
        // What the open hunk still has to show of each side, or `None` for
        // one whose header gave no counts, which runs to the next header.
        let mut remaining: Option<(u64, u64)> = Some((0, 0));
        let mut changed = 0_u64;
        // Whether the next line shown is the first of its hunk, and the
        // first after an unchanged line.
        let mut opens = true;
        let mut starts_run = true;
        for line in diff[start..].lines() {
            if line.starts_with("@@") {
                remaining = hunk_counts(line);
                opens = true;
                starts_run = true;
                continue;
            }
            if remaining == Some((0, 0)) {
                // Between hunks: a file's header or a note, not its lines.
                continue;
            }
            let (sign, text) = match line.as_bytes().first() {
                Some(b'+') => (Some(true), &line[1..]),
                Some(b'-') => (Some(false), &line[1..]),
                Some(b'\\') => continue,
                // A context line, or a blank one with its space trimmed.
                _ => (None, ""),
            };
            if let Some(added) = sign {
                changed = changed.saturating_add(1);
                if preview.lines.len() < PREVIEW_LINES {
                    preview.lines.push(Line {
                        added,
                        text: kept(text),
                        opens: std::mem::take(&mut opens),
                        starts_run: std::mem::take(&mut starts_run),
                    });
                } else if preview.counts.is_some() {
                    return preview;
                }
            }
            if sign.is_none() {
                starts_run = true;
            }
            if let Some((old, new)) = &mut remaining {
                if sign != Some(true) {
                    *old = old.saturating_sub(1);
                }
                if sign != Some(false) {
                    *new = new.saturating_sub(1);
                }
            }
        }
        if preview.counts.is_none() {
            preview.changed = changed;
        }
        preview
    }

    /// Every changed line the patch shows, the preview's and the rest.
    pub fn changed(&self) -> u64 {
        self.changed
    }

    /// The changed lines the patch shows that the preview leaves out.
    pub fn hidden(&self) -> u64 {
        self.changed.saturating_sub(self.lines.len() as u64)
    }

    /// The heap it keeps.
    pub fn retained_bytes(&self) -> usize {
        self.lines.capacity() * std::mem::size_of::<Line>()
            + self.lines.iter().map(|line| line.text.len()).sum::<usize>()
    }
}

/// Takes off each hunk's common indentation, which says nothing in a few
/// lines lifted out of their file and would push them toward the card's
/// edge. Hunks are dedented apart, as they lie in different places.
pub fn dedent(lines: &mut [Line]) {
    let cuts = cuts(lines);
    for (line, cut) in lines.iter_mut().zip(cuts) {
        if cut > 0 {
            line.text = line.text[cut..].into();
        }
    }
}

/// How many leading bytes [`dedent`] takes off each of `lines`, for a
/// caller that keeps the lines whole, such as one whose styling is measured
/// in the line's own bytes.
pub fn cuts<T: std::borrow::Borrow<Line>>(lines: &[T]) -> Vec<usize> {
    let indent = |line: &Line| line.text.len() - line.text.trim_start_matches(' ').len();
    let mut cuts = Vec::with_capacity(lines.len());
    for hunk in lines.chunk_by(|_, next| !next.borrow().opens) {
        let common = hunk
            .iter()
            .map(std::borrow::Borrow::borrow)
            .filter(|line: &&Line| !line.text.trim().is_empty())
            .map(&indent)
            .min()
            .unwrap_or(0);
        cuts.extend(hunk.iter().map(|line| common.min(indent(line.borrow()))));
    }
    cuts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(diff: &str) -> Preview {
        Preview::read(diff)
    }

    fn shown(preview: &Preview) -> Vec<String> {
        preview
            .lines
            .iter()
            .map(|line| format!("{}{}", if line.added { '+' } else { '-' }, line.text))
            .collect()
    }

    #[test]
    fn a_patch_is_counted_by_its_hunks_and_shows_its_first_changes() {
        let preview = read(
            "--- a/src/auth.rs\n+++ b/src/auth.rs\n@@ -1,4 +1,4 @@\n use std::sync::Arc;\n-let token = slot.read();\n+let mut slot = slot.lock();\n \n context\n",
        );
        assert_eq!(preview.counts, Some((1, 1)));
        assert_eq!(
            shown(&preview),
            ["-let token = slot.read();", "+let mut slot = slot.lock();"]
        );
        assert_eq!(preview.hidden(), 0);
    }

    #[test]
    fn a_long_patch_keeps_its_first_lines_and_counts_every_hunk() {
        let mut diff = String::new();
        for hunk in 0..5 {
            diff.push_str(&format!(
                "@@ -{0},3 +{0},4 @@\n ctx\n-old {hunk}\n+new {hunk}\n+more {hunk}\n ctx\n",
                hunk * 20 + 1
            ));
        }
        let preview = read(&diff);
        assert_eq!(preview.counts, Some((10, 5)));
        assert_eq!(shown(&preview), ["-old 0", "+new 0", "+more 0", "-old 1"]);
        assert_eq!(preview.hidden(), 11);
    }

    #[test]
    fn headers_after_a_finished_hunk_are_not_changed_lines() {
        let preview = read(
            "@@ -1 +1 @@\n-a\n+b\ndiff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1,2 @@\n x\n+y\n",
        );
        assert_eq!(preview.counts, Some((2, 1)));
        assert_eq!(shown(&preview), ["-a", "+b", "+y"]);
    }

    #[test]
    fn a_patch_with_no_hunk_shows_and_counts_nothing() {
        // Such as a turn's diff of a binary file, or a new file's mode.
        let preview = read("new file mode 100644\nBinary files /dev/null and b/x differ\n");
        assert_eq!(preview.counts, None);
        assert!(preview.lines.is_empty());
        assert_eq!(preview.hidden(), 0);
    }

    #[test]
    fn a_patch_that_does_not_add_up_shows_its_lines_without_counting_them() {
        let preview = read("@@ edit @@\n-a\n+b\n\\ No newline at end of file\n+c\n");
        assert_eq!(
            preview.counts, None,
            "counted as the list of changed files counts it"
        );
        assert_eq!(shown(&preview), ["-a", "+b", "+c"]);
        assert_eq!(preview.changed(), 3);
    }

    #[test]
    fn shown_lines_lose_only_their_common_indentation() {
        let line = |text: &str| Line {
            added: true,
            text: text.into(),
            opens: false,
            starts_run: false,
        };
        let mut lines = vec![
            line("        let a = 1;"),
            line(""),
            line("            run(a);"),
        ];
        dedent(&mut lines);
        let texts: Vec<_> = lines.iter().map(|line| &*line.text).collect();
        assert_eq!(texts, ["let a = 1;", "", "    run(a);"]);
        let mut flush = vec![line("fn main() {"), line("    run();")];
        dedent(&mut flush);
        assert_eq!(&*flush[1].text, "    run();");
    }

    #[test]
    fn each_hunk_is_set_apart_and_dedented_by_itself() {
        let preview = read(
            "@@ -10,2 +10,2 @@\n-        let a = 1;\n+        let a = 2;\n@@ -40 +40 @@\n-const RETRIES: u32 = 1;\n+const RETRIES: u32 = 3;\n",
        );
        let opens: Vec<_> = preview.lines.iter().map(|line| line.opens).collect();
        assert_eq!(opens, [true, false, true, false]);
        let mut lines = preview.lines;
        dedent(&mut lines);
        let texts: Vec<_> = lines.iter().map(|line| &*line.text).collect();
        assert_eq!(
            texts,
            [
                "let a = 1;",
                "let a = 2;",
                "const RETRIES: u32 = 1;",
                "const RETRIES: u32 = 3;"
            ],
            "the flush hunk keeps the deep one from losing its indentation"
        );
    }

    #[test]
    fn a_run_of_changes_starts_after_unchanged_lines_and_at_each_hunk() {
        let preview = read("@@ -1,3 +1,3 @@\n-a\n+b\n context\n-c\n+d\n@@ -40 +40 @@\n-e\n");
        let runs: Vec<_> = preview.lines.iter().map(|line| line.starts_run).collect();
        assert_eq!(runs, [true, false, true, false]);
        let lines = |texts: &[(&str, bool)]| -> Vec<Line> {
            texts
                .iter()
                .map(|&(text, opens)| Line {
                    added: false,
                    text: text.into(),
                    opens,
                    starts_run: opens,
                })
                .collect()
        };
        assert_eq!(
            cuts(&lines(&[
                ("    a", true),
                ("      b", false),
                ("  c", true)
            ])),
            [4, 4, 2],
            "each hunk is cut by its own indentation"
        );
    }

    #[test]
    fn a_long_line_is_cut_and_its_tabs_widened() {
        let line = format!("+\t{}\n", "x".repeat(LINE_CHARS * 2));
        let preview = read(&format!("@@ -0,0 +1 @@\n{line}"));
        let text = &preview.lines[0].text;
        assert!(text.starts_with("    x"));
        assert_eq!(text.chars().count(), LINE_CHARS + 1 + 3);
        assert!(text.ends_with('…'));
    }
}

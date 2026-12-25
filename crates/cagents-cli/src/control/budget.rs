//! How much a command prints by default. Agents read most of this CLI's
//! output, each line at the cost of their context, so a listing shows a
//! bounded number of rows, each on one line, and ends by saying what it left
//! out and which command shows the rest.

pub(super) use cagents::control::grammar::DEFAULT_ROWS;
use cagents::control::grammar::JSON_PAGE;

/// The columns a line takes when standard output is not a terminal and
/// `$COLUMNS` is unset, as when an agent reads it.
pub(super) const LINE_WIDTH: usize = 120;

/// The narrowest and widest a terminal's width is taken to be: narrower, a
/// row would have no room for what it says; wider, a row would still be
/// more than anyone reads at a glance.
const TERMINAL_WIDTHS: std::ops::RangeInclusive<usize> = 60..=240;

/// The columns a listing's line may take: the terminal's width when standard
/// output is one, otherwise `$COLUMNS` when set to a positive integer, and
/// otherwise [`LINE_WIDTH`]. Detected widths are clamped to
/// [`TERMINAL_WIDTHS`].
pub(super) fn line_width() -> usize {
    line_width_from(terminal_columns(), std::env::var("COLUMNS").ok().as_deref())
}

fn line_width_from(terminal: Option<usize>, env_columns: Option<&str>) -> usize {
    terminal
        .or_else(|| env_columns.and_then(parse_columns))
        .map_or(LINE_WIDTH, |columns| {
            columns.clamp(*TERMINAL_WIDTHS.start(), *TERMINAL_WIDTHS.end())
        })
}

fn parse_columns(raw: &str) -> Option<usize> {
    raw.trim()
        .parse::<usize>()
        .ok()
        .filter(|&columns| columns > 0)
}

#[cfg(unix)]
fn terminal_columns() -> Option<usize> {
    use std::io::IsTerminal;
    if !std::io::stdout().is_terminal() {
        return None;
    }
    // SAFETY: an all-zero `winsize` is valid, and TIOCGWINSZ only writes one
    // to the pointer it is given.
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    let read = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) } == 0;
    (read && size.ws_col > 0).then_some(usize::from(size.ws_col))
}

#[cfg(not(unix))]
fn terminal_columns() -> Option<usize> {
    None
}

/// How many rows a listing given `--limit` shows: that many, every row for
/// 0, and [`DEFAULT_ROWS`] when none was given.
pub(super) fn rows(limit: Option<usize>) -> usize {
    match limit {
        Some(0) => usize::MAX,
        Some(rows) => rows,
        None => DEFAULT_ROWS,
    }
}

/// The first of `rows` a listing given `--limit` shows, and how many it
/// leaves out.
pub(super) fn page<T>(mut rows: Vec<T>, limit: Option<usize>) -> (Vec<T>, usize) {
    let shown = self::rows(limit).min(rows.len());
    let omitted = rows.len() - shown;
    rows.truncate(shown);
    (rows, omitted)
}

/// The page a listing the daemon or a service reads a page at a time asks
/// for when given `--limit`: that many, or [`DEFAULT_ROWS`] for text and
/// [`JSON_PAGE`] for a script reading `--json`.
pub(super) fn page_size(limit: Option<usize>) -> usize {
    limit.unwrap_or(if super::human_output() {
        DEFAULT_ROWS
    } else {
        JSON_PAGE
    })
}

/// The fewest columns a table's flexible column is cut to, however wide the
/// others.
const MIN_FLEX_WIDTH: usize = 24;

/// The fewest columns a path column is cut to, enough for a directory's
/// name and its parent's.
const MIN_PATH_WIDTH: usize = 20;

/// Which columns of a [`fitted_table`] give way when its rows are too wide
/// for the line: `flex`, such as a title, is cut from the end first; then
/// `paths` are cut from the start, so each keeps its last directories.
#[derive(Debug, Clone, Copy)]
pub(super) struct Fit<'a> {
    pub flex: usize,
    pub paths: &'a [usize],
}

impl Fit<'_> {
    /// A table where only the `flex` column gives way.
    pub(super) const fn flex(flex: usize) -> Fit<'static> {
        Fit { flex, paths: &[] }
    }
}

/// A [`super::format::sparse_table`] whose lines fit in `width` columns as
/// far as `fit` lets them: the flexible column is cut down to
/// [`MIN_FLEX_WIDTH`], then path columns from the left down to
/// [`MIN_PATH_WIDTH`], and only then does the flexible column take what
/// remains.
pub(super) fn fitted_table<const N: usize>(
    headers: [&str; N],
    rows: Vec<[String; N]>,
    fit: Fit<'_>,
    width: usize,
    empty: &str,
) -> String {
    let kept = super::format::columns_in_use(&rows);
    fitted_table_of(headers, rows, kept, fit, width, empty)
}

/// Like [`fitted_table`], keeping only the columns `kept` marks so several
/// tables in one listing share the same columns.
pub(super) fn fitted_table_of<const N: usize>(
    headers: [&str; N],
    rows: Vec<[String; N]>,
    kept: [bool; N],
    fit: Fit<'_>,
    width: usize,
    empty: &str,
) -> String {
    use unicode_width::UnicodeWidthStr;
    if rows.is_empty() {
        return empty.into();
    }
    let mut rows: Vec<[String; N]> = rows
        .into_iter()
        .map(|row| row.map(|cell| super::format::plain(&cell)))
        .collect();
    let column = |rows: &[[String; N]], index: usize| {
        rows.iter()
            .map(|row| row[index].width())
            .chain(std::iter::once(headers[index].width()))
            .max()
            .unwrap_or(0)
    };
    let others = |rows: &[[String; N]]| -> usize {
        (0..N)
            .filter(|&index| index != fit.flex && kept[index])
            .map(|index| column(rows, index) + 2)
            .sum()
    };
    let paths: Vec<usize> = fit
        .paths
        .iter()
        .copied()
        .filter(|&index| index != fit.flex && kept[index])
        .collect();
    let flex_min = if kept[fit.flex] {
        MIN_FLEX_WIDTH.min(column(&rows, fit.flex))
    } else {
        0
    };
    let excess = (others(&rows).saturating_sub(if kept[fit.flex] { 0 } else { 2 }) + flex_min)
        .saturating_sub(width);
    if excess > 0 && !paths.is_empty() {
        // The widest a path may be so the paths give up `excess` columns
        // between them, the widest giving way first.
        let widths: Vec<usize> = paths.iter().map(|&index| column(&rows, index)).collect();
        let floor = |index: usize| MIN_PATH_WIDTH.max(headers[index].width());
        let saved = |cap: usize| -> usize {
            paths
                .iter()
                .zip(&widths)
                .map(|(&index, &wide)| wide.saturating_sub(cap.max(floor(index))))
                .sum()
        };
        let mut cap = widths.iter().copied().max().unwrap_or(0);
        while cap > MIN_PATH_WIDTH && saved(cap) < excess {
            cap -= 1;
        }
        for row in &mut rows {
            for &index in &paths {
                row[index] = super::format::clip_start(&row[index], cap.max(floor(index)));
            }
        }
    }
    if kept[fit.flex] {
        let room = width.saturating_sub(others(&rows)).max(MIN_FLEX_WIDTH);
        for row in &mut rows {
            row[fit.flex] = super::format::clip(&row[fit.flex], room);
        }
    }
    super::format::table_of(headers, rows, kept, empty)
}

/// [`super::format::hint`]'s line of `steps`, broken between steps onto
/// lines of at most `width` columns, each after the first indented under
/// the first step. A step wider than that has a line of its own.
pub(super) fn hint<S: AsRef<str>>(steps: &[(S, &str)], width: usize) -> String {
    use unicode_width::UnicodeWidthStr;
    const INDENT: &str = "      ";
    let mut lines: Vec<String> = Vec::new();
    for (index, (command, does)) in steps.iter().enumerate() {
        let step = format!(
            "`{}` {does}{}",
            command.as_ref(),
            if index + 1 < steps.len() { ";" } else { "" }
        );
        match lines.last_mut() {
            Some(line) if line.width() + 1 + step.width() <= width => {
                line.push(' ');
                line.push_str(&step);
            }
            Some(_) => lines.push(format!("{INDENT}{step}")),
            None => lines.push(format!("hint: {step}")),
        }
    }
    lines.join("\n")
}

/// `line`, broken onto lines of at most `width` columns, at a space or tab where it
/// has one, which stays at the end of its line. Each after the first is
/// indented, so text that runs past the width can't pass for a line of its own.
/// A tab counts up to the terminal's next stop.
pub(super) fn folded(line: &str, width: usize) -> String {
    use unicode_width::UnicodeWidthChar;
    const INDENT: &str = "  ";
    const TAB_STOP: usize = 8;
    let after = |columns: usize, character: char| match character {
        '\t' => (columns / TAB_STOP + 1) * TAB_STOP,
        // Many terminals draw what it follows as an emoji, a column wider.
        '\u{fe0f}' => columns + 1,
        character => columns + character.width().unwrap_or(0),
    };
    let mut folded = String::with_capacity(line.len());
    let mut row = String::new();
    let mut columns = 0;
    for character in line.chars() {
        if after(columns, character) > width {
            let rest = match row.rfind([' ', '\t']) {
                Some(blank) if blank > INDENT.len() => row.split_off(blank + 1),
                _ => String::new(),
            };
            folded.push_str(&row);
            folded.push('\n');
            row = format!("{INDENT}{rest}");
            columns = row.chars().fold(0, after);
        }
        row.push(character);
        columns = after(columns, character);
    }
    folded + &row
}

/// How many of `counts` a summary names before it gives the rest as a
/// number: "repositories 22, notes 21, … and 3 more projects".
const NAMED: usize = 4;

/// `counts`, the largest first, as a phrase: "idle 40, exited 2". At most
/// [`NAMED`] are named; the rest are `others`, as in "and 3 more projects".
pub(super) fn tally(mut counts: Vec<(String, usize)>, others: &str) -> String {
    counts.sort_by(|(a, count_a), (b, count_b)| count_b.cmp(count_a).then_with(|| a.cmp(b)));
    let mut phrase = counts
        .iter()
        .take(NAMED)
        .map(|(name, count)| format!("{name} {count}"))
        .collect::<Vec<_>>()
        .join(", ");
    if counts.len() > NAMED {
        phrase.push_str(&format!(" and {} more {others}", counts.len() - NAMED));
    }
    phrase
}

/// What [`more`] calls the rows of a listing of chats and terminals.
pub(super) const CHATS_AND_TERMINALS: [&str; 2] = ["chat or terminal", "chats and terminals"];

/// The line that ends a listing which left out `omitted` of what it lists,
/// such as "+12 more chats and terminals (idle 10, exited 2)"; None when it left out
/// nothing. `what` names one of them, then several.
pub(super) fn more(omitted: usize, [one, several]: [&str; 2], detail: &str) -> Option<String> {
    (omitted > 0).then(|| {
        let what = if omitted == 1 { one } else { several };
        if detail.is_empty() {
            format!("+{omitted} more {what}")
        } else {
            format!("+{omitted} more {what} ({detail})")
        }
    })
}

/// The lines that end a listing which left out `omitted` of its rows: the
/// line saying so, then a hint that `again --limit 0` lists them all.
/// `again` is the command that printed it, with its filters.
pub(super) fn ending(omitted: usize, what: [&str; 2], again: &str) -> Option<String> {
    more(omitted, what, "").map(|more| {
        format!(
            "{more}\n{}",
            super::format::hint(&[(format!("{again} --limit 0"), "lists them all")])
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folded_line_stays_within_its_width_and_indented() {
        assert_eq!(folded("Name: short", 20), "Name: short");
        assert_eq!(
            folded("Name: one two three four", 14),
            "Name: one two \n  three four"
        );
        assert_eq!(folded("  abcdefgh", 6), "  abcd\n  efgh");
        assert_eq!(folded("  a\tb\tc", 10), "  a\t\n  b\tc");
        let hearts = folded(&"❤\u{fe0f}".repeat(20), 10);
        assert!(
            hearts.lines().all(|line| line.matches('❤').count() <= 5),
            "{hearts}"
        );
        let padded = folded(&format!("  a{}Account: b", " ".repeat(50)), 20);
        assert!(padded.lines().skip(1).all(|line| line.starts_with("  ")));
        assert!(padded.ends_with("  Account: b"), "{padded}");
    }

    #[test]
    fn the_help_states_the_default_limit() {
        assert!(
            cagents::control::grammar::LIMIT_HELP.contains(&format!("[default: {DEFAULT_ROWS}]"))
        );
    }

    #[test]
    fn a_limit_of_zero_shows_every_row_and_none_shows_the_default() {
        assert_eq!(rows(None), DEFAULT_ROWS);
        assert_eq!(rows(Some(0)), usize::MAX);
        assert_eq!(rows(Some(3)), 3);
    }

    #[test]
    fn a_tally_names_the_largest_and_counts_the_rest() {
        let counts = |names: &[(&str, usize)]| {
            names
                .iter()
                .map(|(name, count)| ((*name).to_owned(), *count))
                .collect()
        };
        assert_eq!(
            tally(counts(&[("exited", 2), ("idle", 40)]), "states"),
            "idle 40, exited 2"
        );
        assert_eq!(
            tally(
                counts(&[("a", 1), ("b", 5), ("c", 5), ("d", 2), ("e", 3), ("f", 1)]),
                "projects"
            ),
            "b 5, c 5, e 3, d 2 and 2 more projects"
        );
    }

    #[test]
    fn a_page_keeps_the_first_rows_and_counts_the_rest() {
        assert_eq!(page(vec![1, 2, 3], Some(2)), (vec![1, 2], 1));
        assert_eq!(page(vec![1, 2, 3], Some(0)), (vec![1, 2, 3], 0));
        assert_eq!(page((0..30).collect::<Vec<_>>(), None).1, 30 - DEFAULT_ROWS);
    }

    #[test]
    fn a_fitted_table_cuts_only_its_flexible_column() {
        let rows = vec![
            ["a1".to_owned(), "x".repeat(200), "/somewhere".to_owned()],
            ["b2".to_owned(), "short".to_owned(), String::new()],
        ];
        let table = fitted_table(["ID", "TITLE", "PATH"], rows, Fit::flex(1), 60, "none");
        let lines: Vec<&str> = table.lines().collect();
        assert!(
            lines
                .iter()
                .all(|line| unicode_width::UnicodeWidthStr::width(*line) <= 60),
            "{table}"
        );
        assert!(lines[1].starts_with("a1  xxx"), "{table}");
        assert!(lines[1].ends_with("…  /somewhere"), "{table}");
        assert!(lines[2].starts_with("b2  short"), "{table}");
        assert_eq!(
            fitted_table(["ID"], Vec::new(), Fit::flex(0), 60, "none"),
            "none"
        );
    }

    /// #7395: a deep path no longer pushes a row past the line. Titles give
    /// way first; then paths, from the start, the widest first.
    #[test]
    fn deep_paths_are_cut_from_the_start_once_titles_give_way() {
        let deep = format!("~/{}notes", "nested/".repeat(20));
        let rows = vec![
            [
                "a1".to_owned(),
                "a title long enough to be cut".repeat(3),
                deep.clone(),
                "~/repositories/cagents/.worktrees/fix-the-flaky-login-test".to_owned(),
            ],
            [
                "b2".to_owned(),
                "short".to_owned(),
                "~/src".to_owned(),
                String::new(),
            ],
        ];
        let fit = Fit {
            flex: 1,
            paths: &[2, 3],
        };
        let table = fitted_table(
            ["ID", "TITLE", "DIRECTORY", "CHECKOUT"],
            rows.clone(),
            fit,
            120,
            "none",
        );
        let lines: Vec<&str> = table.lines().collect();
        assert!(
            lines
                .iter()
                .all(|line| unicode_width::UnicodeWidthStr::width(*line) <= 120),
            "{table}"
        );
        // The title is at its fewest columns and each path keeps its leaf.
        assert!(
            lines[1].contains("  …/nested/") && lines[1].contains("/nested/notes  "),
            "{table}"
        );
        assert!(lines[1].ends_with("/fix-the-flaky-login-test"), "{table}");
        assert!(lines[2].contains("  ~/src"), "{table}");
        // With room, nothing is cut.
        let wide = fitted_table(
            ["ID", "TITLE", "DIRECTORY", "CHECKOUT"],
            rows,
            fit,
            400,
            "none",
        );
        assert!(wide.contains(&deep) && !wide.contains('…'), "{wide}");
    }

    /// #7395: a hint breaks between its steps to keep to the line.
    #[test]
    fn a_long_hint_breaks_between_its_steps() {
        let steps = [
            ("cagents ls --limit 0", "lists them all"),
            ("cagents ls --project NAME", "lists one project's"),
            ("cagents transcript SESSION", "reads one"),
            ("cagents send SESSION MESSAGE", "messages one"),
        ];
        assert_eq!(
            hint(&steps, 400),
            super::super::format::hint(&steps),
            "a hint with room is the one line it was"
        );
        let wrapped = hint(&steps, 80);
        assert_eq!(
            wrapped,
            "hint: `cagents ls --limit 0` lists them all;\n      \
             `cagents ls --project NAME` lists one project's;\n      \
             `cagents transcript SESSION` reads one;\n      \
             `cagents send SESSION MESSAGE` messages one"
        );
        assert_eq!(hint::<&str>(&[], 80), "");
    }

    #[test]
    fn line_width_prefers_terminal_size_then_columns_env_then_default() {
        assert_eq!(line_width_from(Some(100), Some("200")), 100);
        assert_eq!(line_width_from(Some(40), Some("200")), 60);
        assert_eq!(line_width_from(Some(320), None), 240);

        assert_eq!(line_width_from(None, Some("80")), 80);
        assert_eq!(line_width_from(None, Some("200")), 200);
        assert_eq!(line_width_from(None, Some(" 140 ")), 140);
        assert_eq!(line_width_from(None, Some("20")), 60);
        assert_eq!(line_width_from(None, Some("500")), 240);

        for invalid in [
            None,
            Some(""),
            Some("   "),
            Some("0"),
            Some("-80"),
            Some("bogus"),
            Some("80px"),
            Some("999999999999999999999999999999999999"),
        ] {
            assert_eq!(
                line_width_from(None, invalid),
                LINE_WIDTH,
                "COLUMNS={invalid:?}"
            );
        }
    }

    #[test]
    fn only_a_listing_cut_short_says_what_it_left_out() {
        assert_eq!(more(0, CHATS_AND_TERMINALS, "idle 3"), None);
        assert_eq!(
            more(3, CHATS_AND_TERMINALS, "idle 3").as_deref(),
            Some("+3 more chats and terminals (idle 3)")
        );
        assert_eq!(
            more(1, CHATS_AND_TERMINALS, "").as_deref(),
            Some("+1 more chat or terminal")
        );
    }
}

//! How much a command prints by default. Agents read most of this CLI's
//! output, each line at the cost of their context, so a listing shows a
//! bounded number of rows, each on one line, and ends by saying what it left
//! out and which command shows the rest.

pub(super) use cagents::control::grammar::DEFAULT_ROWS;

/// The columns a line takes when standard output is not a terminal, as when
/// an agent reads it.
pub(super) const LINE_WIDTH: usize = 120;

/// The narrowest and widest a terminal's width is taken to be: narrower, a
/// row would have no room for what it says; wider, a row would still be
/// more than anyone reads at a glance.
const TERMINAL_WIDTHS: std::ops::RangeInclusive<usize> = 60..=240;

/// The columns a listing's line may take: the terminal's width when standard
/// output is one, and otherwise [`LINE_WIDTH`].
pub(super) fn line_width() -> usize {
    terminal_columns().map_or(LINE_WIDTH, |columns| {
        columns.clamp(*TERMINAL_WIDTHS.start(), *TERMINAL_WIDTHS.end())
    })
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

/// The fewest columns a table's flexible column is cut to, however wide the
/// others.
const MIN_FLEX_WIDTH: usize = 24;

/// A [`super::format::sparse_table`] whose `flex` column, such as a title,
/// is cut so each line fits in `width` columns where the others leave room.
pub(super) fn fitted_table<const N: usize>(
    headers: [&str; N],
    mut rows: Vec<[String; N]>,
    flex: usize,
    width: usize,
    empty: &str,
) -> String {
    use unicode_width::UnicodeWidthStr;
    let kept = super::format::columns_in_use(&rows);
    let others: usize = (0..N)
        .filter(|&index| index != flex && kept[index])
        .map(|index| {
            rows.iter()
                .map(|row| super::format::plain(&row[index]).width())
                .chain(std::iter::once(headers[index].width()))
                .max()
                .unwrap_or(0)
                + 2
        })
        .sum();
    let room = width.saturating_sub(others).max(MIN_FLEX_WIDTH);
    for row in &mut rows {
        row[flex] = super::format::clip(&super::format::plain(&row[flex]), room);
    }
    super::format::table_of(headers, rows, kept, empty)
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

/// The line that ends a listing which left out `omitted` of what it lists,
/// such as "+12 more sessions (idle 10, exited 2)"; None when it left out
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
        let table = fitted_table(["ID", "TITLE", "PATH"], rows, 1, 60, "none");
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
        assert_eq!(fitted_table(["ID"], Vec::new(), 0, 60, "none"), "none");
    }

    #[test]
    fn only_a_listing_cut_short_says_what_it_left_out() {
        const SESSIONS: [&str; 2] = ["session", "sessions"];
        assert_eq!(more(0, SESSIONS, "idle 3"), None);
        assert_eq!(
            more(3, SESSIONS, "idle 3").as_deref(),
            Some("+3 more sessions (idle 3)")
        );
        assert_eq!(more(1, SESSIONS, "").as_deref(), Some("+1 more session"));
    }
}

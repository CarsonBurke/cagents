//! How much a command prints by default. Agents read most of this CLI's
//! output, each line at the cost of their context, so a listing shows a
//! bounded number of rows, each on one line, and ends by saying what it left
//! out and which command shows the rest.

/// The rows a listing shows unless `--limit` says otherwise.
pub(super) const DEFAULT_ROWS: usize = 20;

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

#[cfg(test)]
mod tests {
    use super::*;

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

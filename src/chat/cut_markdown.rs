//! Cutting Markdown short without showing its syntax as words.

use std::borrow::Cow;

/// `text` up to `end`, a character boundary, as Markdown that reads as the
/// whole does up to there.
///
/// A code span or a link that `end` falls within would lose its closing
/// marker, and a parser then takes the opening one for a word. That marker
/// is left out, and a link's address with it. Only what `text` goes on to
/// close is a marker: a backtick or bracket nothing closes stays a word.
/// Emphasis and HTML are cut as they stand.
pub fn cut(text: &str, end: usize) -> Cow<'_, str> {
    let head = &text[..end];
    if end == text.len() {
        return Cow::Borrowed(head);
    }
    // Neither runs past a blank line.
    let start = head.rfind("\n\n").map_or(0, |at| at + 2);
    let last = text[end..]
        .find("\n\n")
        .map_or(text.len(), |blank| end + blank);
    let block = &text[..last];
    let bytes = block.as_bytes();
    // The brackets open before `at`. A link's words hold none left open, so
    // only the last of them can be a link's.
    let mut brackets = Vec::new();
    let mut at = start;
    while at < end {
        match bytes[at] {
            b'\\' => at += 1,
            b'`' => {
                let run = run_at(bytes, at);
                let words = at + run;
                match closing_run(bytes, words, run) {
                    Some(close) if close + run <= end => at = close + run - 1,
                    // An unclosed fence is code to the end as it stands.
                    Some(_) if run >= 3 && starts_line(block, at) => return Cow::Borrowed(head),
                    Some(close) => return without(block, at..words.min(end), close.min(end)),
                    None => at = words - 1,
                }
            }
            b'[' => brackets.push(at),
            b']' => {
                if let Some(open) = brackets.pop()
                    && let Some(close) = address_end(block, at + 1)
                {
                    if close >= end {
                        return without(block, open..open + 1, at);
                    }
                    at = close;
                }
            }
            _ => {}
        }
        at += 1;
    }
    if let Some(open) = brackets.pop()
        && let Some(close) = closing_bracket(bytes, end.max(open + 1))
        && address_end(block, close + 1).is_some()
    {
        return without(block, open..open + 1, end);
    }
    Cow::Borrowed(head)
}

/// `text` up to `end`, without the marker at `marker`.
fn without(text: &str, marker: std::ops::Range<usize>, end: usize) -> Cow<'_, str> {
    Cow::Owned([&text[..marker.start], &text[marker.end..end]].concat())
}

/// How many backticks there are at `at`.
fn run_at(bytes: &[u8], at: usize) -> usize {
    bytes[at..].iter().take_while(|byte| **byte == b'`').count()
}

/// Where the next run of exactly `run` backticks from `at` is.
fn closing_run(bytes: &[u8], mut at: usize, run: usize) -> Option<usize> {
    loop {
        at += bytes[at..].iter().position(|byte| *byte == b'`')?;
        let found = run_at(bytes, at);
        if found == run {
            return Some(at);
        }
        at += found;
    }
}

fn starts_line(text: &str, at: usize) -> bool {
    let line = text[..at].rfind('\n').map_or(0, |end| end + 1);
    text[line..at].trim().is_empty()
}

/// Where the bracket open at `at` closes.
fn closing_bracket(bytes: &[u8], mut at: usize) -> Option<usize> {
    let mut open = 1;
    while let Some(byte) = bytes.get(at) {
        match byte {
            b'\\' => at += 1,
            b'[' => open += 1,
            b']' => {
                open -= 1;
                if open == 0 {
                    return Some(at);
                }
            }
            _ => {}
        }
        at += 1;
    }
    None
}

/// Where the address in parentheses from `at` closes, if one is there: one
/// word, with any parentheses in it paired, and perhaps a title after it.
fn address_end(text: &str, at: usize) -> Option<usize> {
    let address = text.get(at..)?.strip_prefix('(')?;
    let mut open = 1;
    for (offset, ch) in address.char_indices() {
        match ch {
            '(' => open += 1,
            ')' => open -= 1,
            _ if ch.is_whitespace() => {
                let title = address[offset..].trim_start();
                let quote = title.chars().next().filter(|ch| matches!(ch, '"' | '\''))?;
                let rest = text.len() - title.len() + 1;
                let close = title[1..].find(&format!("{quote})"))?;
                return Some(rest + close + 1);
            }
            _ => {}
        }
        if open == 0 {
            return Some(at + 1 + offset);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cuts `text` where it says `|`.
    fn cut_at_bar(text: &str) -> String {
        let end = text.find('|').unwrap();
        cut(&text.replace('|', ""), end).into_owned()
    }

    #[test]
    fn a_marker_the_cut_leaves_open_is_left_out() {
        for (text, shown) in [
            ("Run `cargo te|st` now", "Run cargo te"),
            ("Run ``a ` b|`` now", "Run a ` b"),
            ("Run ``a ` b`|` now", "Run a ` b"),
            ("Read [the gu|ide](https://a.test)", "Read the gu"),
            ("Read [the guide]|(https://a.test)", "Read the guide"),
            ("Read [the guide](https://a.te|st)", "Read the guide"),
            ("Read [a](b(c)|) now", "Read a"),
            ("Read [a](b \"The| title\") now", "Read a"),
            ("Run `a`, then `b| c`", "Run `a`, then b"),
            ("See [a](b) [c [d] e| f](g)", "See [a](b) c [d] e"),
            ("One\n\nRun `a| b`", "One\n\nRun a"),
        ] {
            assert_eq!(cut_at_bar(text), shown, "{text:?}");
        }
    }

    #[test]
    fn what_no_marker_is_left_open_in_is_cut_as_it_stands() {
        for text in [
            "Run `a` and| go on",
            "Read [a](b)| and go on",
            // Nothing closes these.
            "Press the ` key| and go on",
            "Take [0, 1) of| it, see [the guide](https://a.test)",
            "Tick [ ] each| one",
            "Tick [x] each| one (or not)",
            "Run \\`make| check\\`",
            // Not in the same block.
            "Press the ` key| now\n\nand `run` it",
            "Press ` now\n\nand go| on `",
            // A fence is code to its end, closed or not.
            "```sh\nprintf `a|`\n```",
            "思考`思考`思|考",
        ] {
            let end = text.find('|').unwrap();
            assert_eq!(cut_at_bar(text), text[..end], "{text:?}");
        }
        let whole = "Run `make";
        assert_eq!(cut(whole, whole.len()), whole);
    }

    /// Every cut of a text is at worst its own words short of a marker.
    #[test]
    fn every_place_can_be_cut() {
        let text = "é `a``b` [x [y] `z]`](u(v) 't)') \\` ``` [w](q\n\n[`é`](é \"é\") `";
        for (end, _) in text.char_indices().chain([(text.len(), ' ')]) {
            let shown = cut(text, end);
            assert!(shown.len() <= end, "{end}: {shown:?}");
        }
    }
}

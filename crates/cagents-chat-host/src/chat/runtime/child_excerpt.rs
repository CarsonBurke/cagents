//! What a subagent's transcript shows of an item too large to keep: how it
//! starts and how it ends, with a line between them saying so.
use super::{Item, ItemContent, MAX_SUBAGENT_HISTORY_BYTES, Phase};

const HEAD: usize = 16 * 1024;
const TAIL: usize = 24 * 1024;
/// A step's input, or the command it ran, beside its output.
const INPUT: usize = 4 * 1024;
/// The most past what is kept that a cut must save, and that it looks through
/// for a line to fall on.
const LINE: usize = 4 * 1024;
/// Read by [`crate::chat::is_excerpt`]. It gives no size: an answer still
/// being written is cut again as it grows.
const GAP: &str = "\u{22ef} The middle is not shown \u{22ef}";

/// Cuts `item` down to what a subagent's transcript can hold, or to about one
/// part in `share` of that, and says whether it cut anything.
pub(super) fn shorten(item: &mut Item, share: usize) -> bool {
    let mut limit = MAX_SUBAGENT_HISTORY_BYTES;
    let cut = match &mut item.content {
        ItemContent::Text { text, .. } | ItemContent::Delivery { body: text, .. } => {
            prose(text, HEAD / share, TAIL / share)
        }
        ItemContent::Command {
            command, output, ..
        } => {
            printed(command, INPUT / share, INPUT / share)
                | printed(output, HEAD / share, TAIL / share)
        }
        ItemContent::Tool { input, output, .. } => {
            printed(input, INPUT / share, INPUT / share)
                | printed(output, HEAD / share, TAIL / share)
        }
        // Nothing of it can be cut.
        _ => {
            limit /= share;
            false
        }
    };
    if item.content.byte_len() > limit {
        item.content = ItemContent::Text {
            text: "This step is too long to show here.".into(),
            thinking: false,
            phase: Phase::Commentary,
        };
        return true;
    }
    cut
}

/// How far from a cut to look for the line it can fall between, so that one
/// enormous line doesn't cost what is kept.
fn reach(kept: usize) -> usize {
    LINE.min(kept / 4)
}

/// Where `text` was cut before, if it was, and otherwise where it is to be
/// cut; and where its end begins.
fn ends(text: &str, head: usize, tail: usize) -> Option<(usize, bool, usize)> {
    let past = LINE.min((head + tail) / 2);
    if text.len() <= head + tail + past {
        return None;
    }
    // The cut may close code it falls within, past where it was made.
    let near = text.ceil_char_boundary(head + past);
    let (start, cut) = match text[..near].find(&format!("\n{GAP}\n")) {
        Some(at) => (at, true),
        None => (text.floor_char_boundary(head), false),
    };
    let from = text.ceil_char_boundary(text.len() - tail);
    let line = text.ceil_char_boundary(from + reach(tail));
    let end = text[from..line]
        .find('\n')
        .map_or(from, |newline| from + newline + 1);
    Some((start, cut, end))
}

/// `text` without the part of a line it ends in, unless that is long.
fn whole_lines(text: &str) -> &str {
    match text.rfind('\n') {
        Some(newline) if text.len() - newline <= reach(text.len()) => &text[..newline],
        _ => text,
    }
}

/// A step's input or output, cut between lines where it has any.
fn printed(text: &mut String, head: usize, tail: usize) -> bool {
    let Some((start, cut, end)) = ends(text, head, tail) else {
        return false;
    };
    let kept = &text[..start];
    let kept = if cut { kept } else { whole_lines(kept) };
    *text = format!("{kept}\n{GAP}\n{}", &text[end..]);
    true
}

/// Markdown, cut so that what is left of it reads as it did.
fn prose(text: &mut String, head: usize, tail: usize) -> bool {
    let Some((start, cut, end)) = ends(text, head, tail) else {
        return false;
    };
    let (kept, rest) = (&text[..start], &text[end..]);
    let before = open_fence(kept);
    let after = open_fence(&text[..end]);
    if let Some((opened, fence)) = before {
        let kept = if cut { kept } else { whole_lines(kept) };
        *text = if after.is_some_and(|(at, _)| at == opened) {
            // All of what is left out is in one block of code, which the
            // line then stands in.
            format!("{kept}\n{GAP}\n{rest}")
        } else {
            let mark = fence.trim_start();
            let indent = &fence[..fence.len() - mark.len()];
            let run = mark.len() - mark.trim_start_matches(&mark[..1]).len();
            format!(
                "{kept}\n{indent}{}\n\n{GAP}\n\n{}{rest}",
                &mark[..run],
                reopened(after)
            )
        };
        return true;
    }
    let kept = if cut {
        kept.into()
    } else {
        crate::chat::cut_markdown::cut(text, start)
    };
    *text = format!("{}\n\n{GAP}\n\n{}{rest}", kept.trim_end(), reopened(after));
    true
}

/// The line that opens again the code the end begins within.
fn reopened(fence: Option<(usize, &str)>) -> String {
    fence.map_or(String::new(), |(_, line)| format!("{line}\n"))
}

/// The line that opened the fenced code `text` ends within, and where it is.
fn open_fence(text: &str) -> Option<(usize, &str)> {
    let mut open: Option<(usize, &str)> = None;
    let mut at = 0;
    for whole in text.split_inclusive('\n') {
        let start = at;
        at += whole.len();
        let line = whole.trim_end_matches(['\n', '\r']);
        let mark = line.trim_start();
        let Some(kind) = mark.chars().next().filter(|mark| matches!(mark, '`' | '~')) else {
            continue;
        };
        let run = |line: &str| line.len() - line.trim_start_matches(kind).len();
        let length = run(mark);
        if length < 3 {
            continue;
        }
        match open {
            None if kind == '~' || !mark[length..].contains('`') => open = Some((start, line)),
            Some((_, fence))
                if mark[length..].trim().is_empty()
                    && (3..=length).contains(&run(fence.trim_start())) =>
            {
                open = None;
            }
            _ => {}
        }
    }
    open
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::is_excerpt;

    fn answer(text: String) -> Item {
        Item {
            id: "answer".into(),
            role: crate::chat::Role::Assistant,
            content: ItemContent::Text {
                text,
                thinking: false,
                phase: Phase::Final,
            },
            started_at: None,
            at: None,
        }
    }

    fn text(item: &Item) -> &str {
        let ItemContent::Text { text, .. } = &item.content else {
            panic!("{item:?}");
        };
        text
    }

    fn lines(from: usize, to: usize) -> String {
        (from..to).map(|line| format!("Line {line} é\n")).collect()
    }

    #[test]
    fn a_long_answer_keeps_its_start_and_end() {
        let mut item = answer(lines(0, 20_000));
        shorten(&mut item, 1);
        let shown = text(&item);
        assert!(shown.len() < MAX_SUBAGENT_HISTORY_BYTES * 3 / 4);
        assert!(shown.starts_with("Line 0 é\nLine 1 é\n"));
        assert!(shown.ends_with("\nLine 19999 é\n"));
        assert!(is_excerpt(shown));
        assert_eq!(shown.matches(GAP).count(), 1);
    }

    #[test]
    fn an_answer_still_being_written_is_cut_once() {
        let mut item = answer(String::new());
        for line in 0..30_000 {
            let ItemContent::Text { text, .. } = &mut item.content else {
                unreachable!()
            };
            text.push_str(&lines(line, line + 1));
            if text.len() > MAX_SUBAGENT_HISTORY_BYTES {
                shorten(&mut item, 1);
            }
        }
        let shown = text(&item);
        assert!(shown.starts_with("Line 0 é\n") && shown.ends_with("Line 29999 é\n"));
        assert_eq!(shown.matches(GAP).count(), 1);
        // Nothing but the middle is missing.
        let (_, end) = shown.split_once(GAP).unwrap();
        let first = end.trim_start().lines().next().unwrap();
        let first: usize = first.split(' ').nth(1).unwrap().parse().unwrap();
        assert_eq!(end.trim_start(), lines(first, 30_000));
    }

    #[test]
    fn a_smaller_share_is_cut_out_of_a_larger_one() {
        let mut item = answer(lines(0, 20_000));
        for share in [1, 2, 4, 8, 16, 32, 64] {
            shorten(&mut item, share);
            let shown = text(&item);
            assert!(shown.len() < MAX_SUBAGENT_HISTORY_BYTES / share);
            assert!(shown.starts_with("Line 0 é\n") && shown.ends_with("\nLine 19999 é\n"));
            assert_eq!(shown.matches(GAP).count(), 1);
        }
    }

    #[test]
    fn code_the_cut_falls_within_stays_code() {
        // Indented as in a list, whose code an unindented fence would end.
        for indent in ["", "    "] {
            let fence = format!("{indent}```");
            let code = lines(0, 20_000).replace("Line", &format!("{indent}Line"));
            let mut item = answer(format!("1. Here:\n\n{fence}rust\n{code}{fence}\n\nDone.\n"));
            shorten(&mut item, 1);
            let shown = text(&item);
            assert_eq!(
                shown.matches("```").count(),
                2,
                "one block, with the gap in it"
            );
            assert!(shown.contains(&format!("é\n{GAP}\n{indent}Line ")));
            assert!(shown.ends_with(&format!("{fence}\n\nDone.\n")));
        }
    }

    #[test]
    fn separate_blocks_of_code_are_closed_and_opened() {
        let block = |line: usize| format!("  ```rust\n{}  ```\n\n", lines(line, line + 900));
        let whole: String = (0..20).map(|block_at| block(block_at * 900)).collect();
        let mut item = answer(whole);
        shorten(&mut item, 1);
        let (start, end) = text(&item).split_once(GAP).unwrap();
        assert!(start.ends_with("é\n  ```\n\n"));
        assert!(end.starts_with("\n\n  ```rust\nLine "));
        assert_eq!(open_fence(start), None);
        assert_eq!(open_fence(text(&item)), None);
    }

    #[test]
    fn one_enormous_line_does_not_cost_what_is_kept() {
        let mut input = format!("{}\nEOF\n", "x".repeat(200_000));
        printed(&mut input, INPUT, INPUT);
        assert!(input.len() > 2 * INPUT - 100 && input.ends_with("x\nEOF\n"));
    }

    #[test]
    fn a_step_keeps_what_it_ran_and_an_edit_says_it_is_too_long() {
        let mut item = answer(String::new());
        item.content = ItemContent::Tool {
            name: "Read".into(),
            input: "{}".into(),
            output: lines(0, 20_000),
            status: crate::chat::ToolStatus::Succeeded,
        };
        shorten(&mut item, 1);
        let ItemContent::Tool { input, output, .. } = &item.content else {
            panic!("{item:?}");
        };
        assert_eq!(input, "{}");
        assert!(is_excerpt(output) && output.ends_with("Line 19999 é\n"));

        item.content = ItemContent::WebSearch {
            query: "x".repeat(MAX_SUBAGENT_HISTORY_BYTES + 1),
            results: Vec::new(),
        };
        shorten(&mut item, 1);
        assert_eq!(text(&item), "This step is too long to show here.");
    }
}

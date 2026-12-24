//! What a subagent's transcript shows of an item too large to keep: how it
//! starts and how it ends, with a line between them saying so.
use super::{Item, ItemContent, MAX_SUBAGENT_HISTORY_BYTES, Phase};

const HEAD: usize = 16 * 1024;
const TAIL: usize = 24 * 1024;
/// A step's input, or the command it ran, beside its output.
const INPUT: usize = 4 * 1024;
/// How far past where the end would begin to look for a line that starts one.
const LINE: usize = 4 * 1024;
/// Read by [`crate::chat::is_excerpt`]. It gives no size: an answer still
/// being written is cut again as it grows.
const GAP: &str = "\u{22ef} The middle is not shown \u{22ef}";

/// Cuts `item` down to what a subagent's transcript can hold.
pub(super) fn shorten(item: &mut Item) {
    match &mut item.content {
        ItemContent::Text { text, .. } | ItemContent::Delivery { body: text, .. } => {
            prose(text);
        }
        ItemContent::Command {
            command, output, ..
        } => {
            printed(command, INPUT, INPUT);
            printed(output, HEAD, TAIL);
        }
        ItemContent::Tool { input, output, .. } => {
            printed(input, INPUT, INPUT);
            printed(output, HEAD, TAIL);
        }
        _ => {}
    }
    if item.content.byte_len() > MAX_SUBAGENT_HISTORY_BYTES {
        item.content = ItemContent::Text {
            text: "This step is too long to show here.".into(),
            thinking: false,
            phase: Phase::Commentary,
        };
    }
}

/// Where `text` was cut before, if it was, and otherwise where it is to be
/// cut; and where its end begins.
fn ends(text: &str, head: usize, tail: usize) -> Option<(usize, bool, usize)> {
    if text.len() <= head + tail + LINE {
        return None;
    }
    let gap = format!("\n{GAP}\n");
    // The cut may close code it falls within, past where it was made.
    let near = text.ceil_char_boundary(head + LINE);
    let (start, cut) = match text[..near].find(&gap) {
        Some(at) => (at, true),
        None => (text.floor_char_boundary(head), false),
    };
    let from = text.ceil_char_boundary(text.len() - tail);
    let line = text.ceil_char_boundary(from + LINE);
    let end = text[from..line]
        .find('\n')
        .map_or(from, |newline| from + newline + 1);
    Some((start, cut, end))
}

/// A step's input or output, cut between lines where it has any.
fn printed(text: &mut String, head: usize, tail: usize) {
    let Some((start, cut, end)) = ends(text, head, tail) else {
        return;
    };
    let kept = &text[..start];
    let kept = match kept.rfind('\n') {
        Some(newline) if !cut && start - newline <= LINE => &kept[..newline],
        _ => kept,
    };
    *text = format!("{kept}\n{GAP}\n{}", &text[end..]);
}

/// Markdown, cut so that what is left of it reads as it did.
fn prose(text: &mut String) {
    let Some((start, cut, end)) = ends(text, HEAD, TAIL) else {
        return;
    };
    let kept = if cut {
        text[..start].trim_end().to_owned()
    } else {
        let mut kept = crate::chat::cut_markdown::cut(text, start).into_owned();
        if let Some(fence) = open_fence(&kept) {
            let mark = fence.trim_start();
            let run = mark.len() - mark.trim_start_matches(&mark[..1]).len();
            let close = format!("\n{}", &mark[..run]);
            kept.push_str(&close);
        }
        kept
    };
    // Code the end begins within is opened again as it was.
    let reopened = open_fence(&text[..end]).map_or(String::new(), |fence| format!("{fence}\n"));
    *text = format!("{kept}\n\n{GAP}\n\n{reopened}{}", &text[end..]);
}

/// The line that opened the fenced code `text` ends within.
fn open_fence(text: &str) -> Option<&str> {
    let mut open: Option<&str> = None;
    for line in text.lines() {
        let mark = line.trim_start();
        let Some(kind) = mark.chars().next().filter(|mark| matches!(mark, '`' | '~')) else {
            continue;
        };
        let run = mark.len() - mark.trim_start_matches(kind).len();
        if run < 3 {
            continue;
        }
        match open {
            None if kind == '~' || !mark[run..].contains('`') => open = Some(line),
            Some(fence)
                if mark[run..].trim().is_empty()
                    && fence.trim_start().starts_with(&mark[..run.min(3)])
                    && fence.trim_start().len()
                        - fence.trim_start().trim_start_matches(kind).len()
                        <= run =>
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
        shorten(&mut item);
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
                shorten(&mut item);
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
    fn code_the_cut_falls_within_stays_code() {
        let mut item = answer(format!(
            "Here:\n\n```rust\n{}```\n\nDone.\n",
            lines(0, 20_000)
        ));
        shorten(&mut item);
        let (start, end) = text(&item).split_once(GAP).unwrap();
        assert!(start.trim_end().ends_with("\n```"));
        assert!(end.trim_start().starts_with("```rust\nLine "));
        assert!(end.ends_with("```\n\nDone.\n"));
        assert_eq!(open_fence(text(&item)), None);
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
        shorten(&mut item);
        let ItemContent::Tool { input, output, .. } = &item.content else {
            panic!("{item:?}");
        };
        assert_eq!(input, "{}");
        assert!(is_excerpt(output) && output.ends_with("Line 19999 é\n"));

        item.content = ItemContent::WebSearch {
            query: "x".repeat(MAX_SUBAGENT_HISTORY_BYTES + 1),
            results: Vec::new(),
        };
        shorten(&mut item);
        assert_eq!(text(&item), "This step is too long to show here.");
    }
}

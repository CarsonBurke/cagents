//! Cutting Markdown short without showing its syntax as words.

use pulldown_cmark::{Event, LinkType, Options, Parser, Tag, TagEnd};
use std::borrow::Cow;

/// How far past a cut the markers open at it may close. Longer spans and
/// addresses are rare, and an opening marker one leaves shows as a word.
const AHEAD: usize = 4096;

/// `text` up to `end`, a character boundary, as Markdown that reads as the
/// whole does up to there.
///
/// Code, a link or emphasis that `end` falls within would lose its closing
/// marker, and a parser then takes the opening one for a word. Code is closed
/// where it is cut, so that what it holds stays code, which can make the
/// result that marker longer than `end`. A link is cut to its words and
/// emphasis to what it stresses, without their markers.
pub fn cut(text: &str, end: usize) -> Cow<'_, str> {
    let head = &text[..end];
    if end == text.len() || !head.contains(['`', '[', '<', '*', '_', '~']) {
        return Cow::Borrowed(head);
    }
    let mut last = text.len().min(end.saturating_add(AHEAD));
    while !text.is_char_boundary(last) {
        last -= 1;
    }
    let source = &text[..last];

    // Where the words shown end, the markers left out before that, and the
    // one that closes code after it.
    let mut shown = end;
    let mut dropped = Vec::new();
    let mut closing = String::new();
    // The links and images open at `end`, and where the words of each end.
    let mut links = Vec::new();
    for (event, range) in Parser::new_ext(source, Options::ENABLE_STRIKETHROUGH).into_offset_iter()
    {
        if range.start >= end {
            break;
        }
        if matches!(event, Event::End(TagEnd::Link | TagEnd::Image))
            && let Some((_, words)) = links.pop_if(|(link, _)| *link == range)
        {
            shown = shown.min(words);
        }
        if let Some((_, words)) = links.last_mut() {
            *words = range.end.max(*words);
        }
        if range.end <= end {
            continue;
        }
        let marker = match event {
            Event::Code(_) => {
                let run = source[range.clone()]
                    .find(|ch| ch != '`')
                    .unwrap_or_default();
                shown = shown.min(range.end - run);
                let words = source.get(range.start + run..shown).unwrap_or_default();
                if !words.trim().is_empty() {
                    // A backtick the words end in would join the marker's.
                    closing.push_str(if words.ends_with('`') { " " } else { "" });
                    closing.push_str(&source[range.start..range.start + run]);
                    continue;
                }
                run
            }
            Event::Start(Tag::Link { link_type, .. }) => {
                if matches!(link_type, LinkType::Autolink | LinkType::Email) {
                    shown = shown.min(range.end - 1);
                } else {
                    links.push((range.clone(), range.start + 1));
                }
                1
            }
            Event::Start(Tag::Image { .. }) => {
                links.push((range.clone(), range.start + 2));
                2
            }
            Event::Start(style @ (Tag::Emphasis | Tag::Strong | Tag::Strikethrough)) => {
                let marker = match style {
                    Tag::Strong => 2,
                    Tag::Strikethrough if source[range.start..].starts_with("~~") => 2,
                    _ => 1,
                };
                shown = shown.min(range.end - marker);
                marker
            }
            _ => continue,
        };
        dropped.push(range.start..range.start + marker);
    }
    if dropped.is_empty() && closing.is_empty() {
        return Cow::Borrowed(head);
    }
    let mut words = String::with_capacity(shown + closing.len());
    let mut from = 0;
    for marker in dropped {
        words.push_str(&source[from..marker.start]);
        from = marker.end.min(shown);
    }
    words.push_str(&source[from..shown]);
    words.push_str(&closing);
    Cow::Owned(words)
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
    fn a_marker_the_cut_leaves_open_does_not_show() {
        for (text, shown) in [
            // What is cut out of code stays code.
            ("Run `cargo te|st` now", "Run `cargo te`"),
            ("Run `grep __init__ s|rc` now", "Run `grep __init__ s`"),
            ("Run ``a ` b|`` now", "Run ``a ` b``"),
            ("Run ``a ` b`|` now", "Run ``a ` b``"),
            ("Run ``a `|b`` now", "Run ``a ` ``"),
            ("Run `|cargo` now", "Run "),
            ("Run `a`, then `b| c`", "Run `a`, then `b`"),
            ("One\n\nRun `a| b`", "One\n\nRun `a`"),
            ("- Press ` key\n- Run `ma|ke`", "- Press ` key\n- Run `ma`"),
            // A link is cut to its words.
            ("Read [the gu|ide](https://a.test)", "Read the gu"),
            ("Read [the guide]|(https://a.test)", "Read the guide"),
            ("Read [the guide](https://a.te|st)", "Read the guide"),
            ("Read [a](b(c)|) now", "Read a"),
            ("Read [a](b \"The| title\") now", "Read a"),
            ("Read [a](b (The| title)) now", "Read a"),
            ("Read [the `ma|ke` guide](b)", "Read the `ma`"),
            ("Read [the `make`](b|)", "Read the `make`"),
            ("See [a](b) [c [d] e| f](g)", "See [a](b) c [d] e"),
            ("See [a [b| c] d](e)", "See a [b"),
            ("See ![a pic](http|://a.test)", "See a pic"),
            ("See [![a pic](b)](c|)", "See ![a pic](b)"),
            ("See [![a pic](b|)](c)", "See a pic"),
            ("See <https://a.te|st> now", "See https://a.te"),
            // Emphasis to what it stresses.
            ("Do **not st|op** now", "Do not st"),
            ("Do **not stop*|* now", "Do not stop"),
            ("Do ***not st|op*** now", "Do not st"),
            ("Do **not *st|op* it** now", "Do not st"),
            ("Do ~~not st|op~~ now", "Do not st"),
            ("Do *|*not** now", "Do "),
        ] {
            assert_eq!(cut_at_bar(text), shown, "{text:?}");
        }
    }

    #[test]
    fn what_no_marker_is_left_open_in_is_cut_as_it_stands() {
        for text in [
            "Run it| now",
            "Run `a` and| go on",
            "Read [a](b)| and go on",
            // Nothing closes these.
            "Press the ` key| and go on",
            "Take [0, 1) of| it, see [the guide](https://a.test)",
            "Tick [ ] each| one",
            "Tick [x] each| one (or not)",
            "Take 2 * 3| * 4 of snake_case names",
            "Run \\`make| check\\`",
            // Not in the same block.
            "Press the ` key| now\n\nand `run` it",
            "Press ` now\n\nand go| on `",
            "- Press ` ke|y\n- Run `make`",
            // A fence is code to its end, closed or not, and past a blank line.
            "```sh\nprintf `a|`\n```",
            "```sh\nset -e\n\nprintf `da|te`\n```",
            "~~~\nh[i](a|)\n\n~~~",
            "思考`思考`思|考",
        ] {
            let end = text.find('|').unwrap();
            assert_eq!(cut_at_bar(text), text[..end], "{text:?}");
        }
        let whole = "Run `make";
        assert_eq!(cut(whole, whole.len()), whole);
    }

    /// The words of `markdown`.
    fn words(markdown: &str) -> String {
        Parser::new_ext(markdown, Options::ENABLE_STRIKETHROUGH)
            .filter_map(|event| match event {
                Event::Text(text) | Event::Code(text) => Some(text.into_string()),
                _ => None,
            })
            .collect()
    }

    /// Wherever a text is cut, it says a start of what the whole says.
    #[test]
    fn every_cut_says_a_start_of_the_whole() {
        let text = "é **bold _é ``a ` b`` x_** [the ![pic](é) `make` *way*](u(v) 'é') \
                    ~~old~~ <https://é.test> ***both*** `last é` end";
        let whole = words(text);
        for (end, _) in text.char_indices() {
            let shown = words(&cut(text, end));
            assert!(
                whole.starts_with(shown.trim_end()),
                "{end}: {shown:?} of {:?}",
                &text[..end]
            );
        }
    }

    /// A span that closes far past the cut isn't looked for.
    #[test]
    fn only_so_much_is_read_past_the_cut() {
        let text = format!("Run `cargo {}` now", "é".repeat(AHEAD));
        assert_eq!(cut(&text, 8), "Run `car");
    }
}

use cosmic_text::BidiParagraphs;
use unicode_bidi::{BidiClass, BidiInfo, bidi_class};

/// The paragraphs `BidiInfo` finds, each without its separator.
fn expected(text: &str) -> Vec<&str> {
    BidiInfo::new(text, None)
        .paragraphs
        .iter()
        .map(|paragraph| {
            let paragraph = &text[paragraph.range.clone()];
            match paragraph.char_indices().next_back() {
                Some((end, last)) if bidi_class(last) == BidiClass::B => &paragraph[..end],
                _ => paragraph,
            }
        })
        .collect()
}

// Each holds a character outside ASCII or a control character, as plain ASCII
// is split another way.
#[test]
fn paragraphs_end_where_bidi_analysis_ends_them() {
    for text in [
        "é",
        "é\n",
        "\né",
        "é\n\nb",
        "é\r\nb\r\n",
        "é\rb\n\rc",
        "é\u{85}b\u{85}",
        "é\u{2029}b\u{2029}\u{2029}c",
        "é\u{1c}b\u{1d}c\u{1e}d",
        "a\u{1c}b",
        // Neither ends a paragraph.
        "é\u{2028}b\u{1f}c",
        "\u{5d0}\u{5d1}\u{2029}ab\n\u{2067}\u{5d2}\n\u{2069}c",
    ] {
        let found: Vec<_> = BidiParagraphs::new(text).collect();
        assert_eq!(found, expected(text), "{text:?}");
    }
}

/// The separators are listed, as looking up every character's class is slow.
#[test]
fn every_paragraph_separator_is_known_and_nothing_else_is_one() {
    let text: String = ('\0'..=char::MAX).collect();
    let expected: Vec<_> = text
        .split(|c| bidi_class(c) == BidiClass::B)
        .map(str::len)
        .collect();
    let found: Vec<_> = BidiParagraphs::new(&text).map(str::len).collect();
    assert_eq!(found, expected);
}

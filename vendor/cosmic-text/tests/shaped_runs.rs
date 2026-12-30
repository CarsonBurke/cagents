// A run of text is shaped once and its glyphs are kept for the next time, so
// these compare what comes of kept glyphs with what comes of shaping anew.

use cosmic_text::{
    Attrs, AttrsList, CacheKeyFlags, Color, Family, FontSystem, Metrics, ShapeGlyph, ShapeLine,
    Shaping, Style, UnderlineStyle, Weight, fontdb,
};
use unicode_bidi::{BidiClass, BidiInfo, Level, bidi_class};
use unicode_segmentation::UnicodeSegmentation;

const FIRA: &[u8] = include_bytes!("../fonts/FiraMono-Medium.ttf");
const INTER: &[u8] = include_bytes!("../fonts/InterVariable.ttf");
const ITALIC: &[u8] = include_bytes!("../fonts/InterVariable-Italic.ttf");
const ARABIC: &[u8] = include_bytes!("../fonts/NotoSansArabic.ttf");
const HEBREW: &[u8] = include_bytes!("../fonts/NotoSansHebrew.ttf");

const TEXTS: &[&str] = &[
    "",
    " ",
    "The quick brown fox jumps over the lazy dog, and the dog is not amused.",
    "fn main() { let x: Vec<u8> = vec![0; 16]; x.iter().map(|b| b + 1); }",
    "a->b => c != d |> e || f && g ?? h --i ++j <!-- k -->",
    "\ttabs\tand  several   spaces ",
    "na\u{ef}ve cafe\u{301} \u{2014} \u{201c}quoted\u{201d}\u{2026} \u{2116}5",
    "\u{5e9}\u{5dc}\u{5d5}\u{5dd} and \u{645}\u{631}\u{62d}\u{628}\u{627} 123 (abc)",
    "\u{645}\u{631}\u{62d}\u{628}\u{627} \u{645}\u{631}\u{62d}\u{628}\u{627} one two",
    "\u{1f469}\u{200d}\u{1f467} \u{1f44d}\u{1f3fd} \u{6f22}\u{5b57}\u{304b}\u{306a}",
    "one paragraph\u{2029}another \u{5e9}\u{2029}and a third",
    "a_name_that_is_longer_than_any_text_whose_glyphs_are_kept_for_the_next_time_it_is_set",
];

fn fonts(files: &[&[u8]]) -> FontSystem {
    let mut db = fontdb::Database::new();
    for file in files {
        db.load_font_data(file.to_vec());
    }
    db.set_sans_serif_family("Inter Variable");
    db.set_monospace_family("Fira Mono");
    FontSystem::new_with_locale_and_db("en-US".into(), db)
}

fn all_fonts() -> FontSystem {
    fonts(&[FIRA, INTER, ITALIC, ARABIC, HEBREW])
}

fn looks() -> [Attrs<'static>; 9] {
    let plain = Attrs::new();
    [
        plain.clone(),
        plain.clone().color(Color::rgb(1, 2, 3)).metadata(1),
        plain.clone().weight(Weight::BOLD),
        plain.clone().family(Family::Monospace).metadata(3),
        plain.clone().style(Style::Italic).letter_spacing(0.25),
        // Fira Mono has no italic, so this one is slanted.
        plain
            .clone()
            .family(Family::Monospace)
            .style(Style::Italic)
            .metrics(Metrics::new(9.0, 12.0)),
        plain.clone().cache_key_flags(CacheKeyFlags::PIXEL_FONT),
        plain.clone().family(Family::Monospace).inline_padding(0.5),
        plain.clone().underline(UnderlineStyle::Single).metadata(8),
    ]
}

/// Ways to style `text`: not at all, in one look, and in one look after the
/// other, each for `length` characters, whatever they are.
fn styles(text: &str) -> Vec<AttrsList> {
    let looks = looks();
    let mut lists: Vec<_> = looks.iter().map(AttrsList::new).collect();
    for length in [1, 2, 3, 7] {
        for skipped in 0..2 {
            let mut list = AttrsList::new(&Attrs::new());
            let starts: Vec<_> = text.char_indices().map(|(at, _)| at).collect();
            for (index, piece) in starts.chunks(length).enumerate() {
                // Every other list leaves some of the text to the defaults.
                if skipped == 1 && index % 3 == 1 {
                    continue;
                }
                let end = starts.get((index + 1) * length).copied();
                list.add_span(
                    piece[0]..end.unwrap_or(text.len()),
                    &looks[index % looks.len()],
                );
            }
            lists.push(list);
        }
    }
    lists
}

fn shaped(fonts: &mut FontSystem, text: &str, list: &AttrsList, shaping: Shaping) -> ShapeLine {
    ShapeLine::new(fonts, text, list, shaping, 8)
}

fn glyphs(line: &ShapeLine) -> impl Iterator<Item = &ShapeGlyph> {
    let words = line.spans.iter().flat_map(|span| &span.words);
    words.flat_map(|word| &word.glyphs)
}

#[test]
fn text_set_again_has_the_glyphs_it_had_at_first() {
    let mut fonts = all_fonts();
    let mut first = Vec::new();
    for text in TEXTS {
        for list in styles(text) {
            for shaping in [Shaping::Advanced, Shaping::Basic] {
                // Another font might serve any text, so nothing is kept.
                fonts.db_mut();
                let line = shaped(&mut fonts, text, &list, shaping);
                first.push((text, list.clone(), shaping, format!("{:?}", line.spans)));
            }
        }
    }

    // Once with some of it kept, once with all, and once after so much else
    // that none is.
    for round in 0..3 {
        if round == 2 {
            for number in 0..8_000 {
                let other = format!("other{number}");
                shaped(
                    &mut fonts,
                    &other,
                    &AttrsList::new(&Attrs::new()),
                    Shaping::Advanced,
                );
            }
        }
        for (text, list, shaping, spans) in &first {
            let line = shaped(&mut fonts, text, list, *shaping);
            assert_eq!(
                &format!("{:?}", line.spans),
                spans,
                "{text:?} {list:?} {shaping:?} in round {round}"
            );
        }
    }
}

#[test]
fn each_glyph_has_what_its_own_span_asks_for() {
    let mut fonts = all_fonts();
    for text in TEXTS {
        for list in styles(text) {
            for shaping in [Shaping::Advanced, Shaping::Basic] {
                let line = shaped(&mut fonts, text, &list, shaping);
                for glyph in glyphs(&line) {
                    let context = format!("{text:?} {list:?} {glyph:?}");
                    // What makes up one character is in one font.
                    let (whole, _) = text
                        .grapheme_indices(true)
                        .rfind(|(at, _)| *at <= glyph.start)
                        .unwrap();
                    let weight = list.get_span(whole).weight;
                    assert_eq!(glyph.font_weight, weight, "{context}");

                    let attrs = list.get_span(glyph.start);
                    assert_eq!(glyph.color_opt, attrs.color_opt, "{context}");
                    assert_eq!(glyph.metadata, attrs.metadata, "{context}");
                    assert_eq!(
                        glyph.metrics_opt.map(|metrics| metrics.font_size),
                        attrs.metrics_opt.map(|metrics| {
                            let metrics: Metrics = metrics.into();
                            metrics.font_size
                        }),
                        "{context}"
                    );
                    assert_eq!(
                        glyph.cache_key_flags - CacheKeyFlags::FAKE_ITALIC,
                        attrs.cache_key_flags,
                        "{context}"
                    );
                }
            }
        }
    }
}

#[test]
fn letters_are_spaced_only_where_that_is_asked_for() {
    let mut fonts = all_fonts();
    let text = "kept apart";
    let spaced = Attrs::new().letter_spacing(0.25);
    for shaping in [Shaping::Advanced, Shaping::Basic] {
        let mut advances = |list: &AttrsList| -> Vec<f32> {
            let line = shaped(&mut fonts, text, list, shaping);
            glyphs(&line).map(|glyph| glyph.x_advance).collect()
        };
        let mut list = AttrsList::new(&Attrs::new());
        let close = advances(&list);
        list.add_span(2..7, &spaced);
        let some = advances(&list);
        let all = advances(&AttrsList::new(&spaced));
        assert_eq!(advances(&AttrsList::new(&Attrs::new())), close);

        for (at, advance) in close.iter().enumerate() {
            assert_eq!(all[at], advance + 0.25);
            let spacing = if (2..7).contains(&at) { 0.25 } else { 0.0 };
            assert_eq!(some[at], advance + spacing);
        }
    }
}

#[test]
fn a_font_loaded_later_draws_text_that_had_none() {
    let mut fonts = fonts(&[FIRA]);
    let list = AttrsList::new(&Attrs::new());
    let text = "\u{5e9}\u{5dc}\u{5d5}\u{5dd}";
    for _ in 0..2 {
        let line = shaped(&mut fonts, text, &list, Shaping::Advanced);
        assert!(glyphs(&line).all(|glyph| glyph.glyph_id == 0));
    }

    fonts.db_mut().load_font_data(HEBREW.to_vec());
    let line = shaped(&mut fonts, text, &list, Shaping::Advanced);
    assert_eq!(glyphs(&line).count(), 4);
    assert!(glyphs(&line).all(|glyph| glyph.glyph_id != 0));
}

#[test]
fn a_word_partly_in_another_font_goes_back_to_its_own() {
    let mut fonts = all_fonts();
    let mut list = AttrsList::new(&Attrs::new());
    list.add_span(0..2, &Attrs::new().family(Family::Monospace));
    let line = shaped(&mut fonts, "word", &list, Shaping::Advanced);
    let used: Vec<_> = glyphs(&line).map(|glyph| glyph.font_id).collect();
    assert_eq!(used.len(), 4);
    assert_eq!(used[0], used[1]);
    assert_ne!(used[1], used[2]);
    assert_eq!(used[2], used[3]);
}

#[test]
fn a_line_does_not_break_between_marks_its_font_joins() {
    let mut fonts = all_fonts();
    // Inter draws "->" as an arrow. Fira Mono has a glyph for each.
    let mut words = |family| {
        let list = AttrsList::new(&Attrs::new().family(family));
        let mut count = || {
            let line = shaped(&mut fonts, "a->b", &list, Shaping::Advanced);
            line.spans[0].words.len()
        };
        (count(), count())
    };
    assert_eq!(words(Family::SansSerif), (1, 1));
    assert_eq!(words(Family::Monospace), (2, 2));
}

/// Whether `text` is one paragraph with all of it from left to right.
fn runs_one_way(text: &str) -> bool {
    let bidi = BidiInfo::new(text, None);
    bidi.paragraphs.len() == 1 && bidi.levels.iter().all(|level| *level == Level::ltr())
}

#[test]
fn a_line_is_analysed_wherever_its_direction_may_change() {
    let mut fonts = fonts(&[FIRA]);
    let list = AttrsList::new(&Attrs::new());
    let others = (char::MIN..=char::MAX).filter(|c| bidi_class(*c) != BidiClass::L);
    let mut seen = 0;
    for c in ('\0'..'\u{600}').chain(others) {
        seen += 1;
        let text = format!("a{c}1{c}b");
        let line = shaped(&mut fonts, &text, &list, Shaping::Basic);
        let one_way = line.spans.len() == 1 && line.spans[0].level == Level::ltr() && !line.rtl;
        assert_eq!(one_way, runs_one_way(&text), "{c:?}");
    }
    assert!(seen > 10_000, "only {seen} characters");
}

/// Numbers that look random and are the same in every run.
struct Dice(u64);

impl Dice {
    fn below(&mut self, most: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % most
    }
}

#[test]
fn spans_hold_what_each_byte_was_last_given() {
    const LENGTH: usize = 40;
    const NONE: usize = 9;

    fn check(list: &AttrsList, bytes: &[usize]) {
        for (at, metadata) in bytes.iter().enumerate() {
            assert_eq!(list.get_span(at).metadata, *metadata, "{at} of {list:?}");
        }
        assert_eq!(list.get_span(LENGTH + 1).metadata, NONE);
        let spans = list.spans();
        assert!(spans.iter().all(|(range, _)| range.start < range.end));
        for pair in spans.windows(2) {
            let [(before, attrs), (after, others)] = pair else {
                unreachable!()
            };
            // Those that touch and are alike are one.
            assert!(
                before.end < after.start || before.end == after.start && attrs != others,
                "{list:?}"
            );
        }
    }

    let mut dice = Dice(0x9e37_79b9_7f4a_7c15);
    for _ in 0..500 {
        let mut list = AttrsList::new(&Attrs::new().metadata(NONE));
        let mut bytes = vec![NONE; LENGTH];
        for _ in 0..20 {
            let (one, other) = (dice.below(LENGTH + 1), dice.below(LENGTH + 1));
            let (start, end) = (one.min(other), one.max(other));
            let metadata = dice.below(3);
            list.add_span(start..end, &Attrs::new().metadata(metadata));
            bytes[start..end].fill(metadata);
            check(&list, &bytes);

            if dice.below(6) == 0 {
                let at = dice.below(LENGTH + 1);
                let rest = list.split_off(at);
                let mut rest_bytes = bytes.split_off(at);
                rest_bytes.resize(LENGTH, NONE);
                bytes.resize(LENGTH, NONE);
                check(&list, &bytes);
                check(&rest, &rest_bytes);
                if dice.below(2) == 0 {
                    (list, bytes) = (rest, rest_bytes);
                }
            }
        }
    }
}

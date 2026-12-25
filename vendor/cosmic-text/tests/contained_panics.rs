// Text comes from files and messages nobody has checked, and is shaped where a
// panic would take the application down. These make the steps that shape and
// rasterize it panic: the fallback list while shaping, the font's own data
// while drawing plainly or rasterizing.

use cosmic_text::{
    fontdb, is_containing_panics, Attrs, AttrsList, Buffer, BufferLine, Fallback, Family,
    FontSystem, LayoutGlyph, LineEnding, Metrics, PlatformFallback, Shaping, SwashCache,
};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
        Arc,
    },
    time::{Duration, Instant},
};
use unicode_script::Script;

const LATIN: &[u8] = include_bytes!("../fonts/FiraMono-Medium.ttf");
const ARABIC: &[u8] = include_bytes!("../fonts/NotoSansArabic.ttf");
const HEBREW: &[u8] = include_bytes!("../fonts/NotoSansHebrew.ttf");

const WORD: &str = "سلام";

/// A step that panics while it is set to, and counts how often it did.
#[derive(Clone, Default)]
struct Fault {
    set: Arc<AtomicBool>,
    hits: Arc<AtomicUsize>,
}

impl Fault {
    fn set(&self, set: bool) {
        self.set.store(set, SeqCst);
    }

    fn hits(&self) -> usize {
        self.hits.load(SeqCst)
    }

    fn step(&self) {
        if self.set.load(SeqCst) {
            // A panic hook relies on this to tell these from a crash.
            if is_containing_panics() {
                self.hits.fetch_add(1, SeqCst);
            }
            panic!("a fault in a library");
        }
    }
}

struct Data(&'static [u8], Fault);

impl AsRef<[u8]> for Data {
    fn as_ref(&self) -> &[u8] {
        self.1.step();
        self.0
    }
}

struct Fallbacks(Fault);

impl Fallback for Fallbacks {
    fn common_fallback(&self) -> &[&'static str] {
        PlatformFallback.common_fallback()
    }

    fn forbidden_fallback(&self) -> &[&'static str] {
        PlatformFallback.forbidden_fallback()
    }

    fn script_fallback(&self, script: Script, locale: &str) -> &[&'static str] {
        if script == Script::Arabic {
            self.0.step();
        }
        PlatformFallback.script_fallback(script, locale)
    }
}

/// Fonts whose fallback list, and whose data, can be made to panic.
fn fonts() -> (FontSystem, Fault, Fault) {
    let (shaping, data) = (Fault::default(), Fault::default());
    let mut db = fontdb::Database::new();
    for font in [LATIN, ARABIC, HEBREW] {
        db.load_font_source(fontdb::Source::Binary(Arc::new(Data(font, data.clone()))));
    }
    db.set_sans_serif_family("Fira Mono");
    db.set_monospace_family("Fira Mono");
    let fonts = FontSystem::new_with_locale_and_db_and_fallback(
        "en-US".into(),
        db,
        Fallbacks(shaping.clone()),
    );
    (fonts, shaping, data)
}

/// The glyphs on each line of `text`.
fn draw(fonts: &mut FontSystem, text: &str) -> Vec<Vec<LayoutGlyph>> {
    let mut buffer = Buffer::new(fonts, Metrics::new(16.0, 20.0));
    let mut buffer = buffer.borrow_with(fonts);
    buffer.set_size(Some(500.0), Some(500.0));
    buffer.set_text(text, &Attrs::new(), Shaping::Advanced, None);
    buffer.shape_until_scroll(true);
    buffer
        .layout_runs()
        .map(|run| {
            assert_eq!(run.line_height, 20.0);
            run.glyphs.to_vec()
        })
        .collect()
}

#[test]
fn text_the_shaper_panics_on_is_drawn_plainly() {
    let (mut fonts, shaping, _) = fonts();
    shaping.set(true);
    let text = format!("before\n{WORD}\nafter");

    let lines = draw(&mut fonts, &text);
    let counts: Vec<_> = lines.iter().map(Vec::len).collect();
    assert_eq!(counts, [6, WORD.chars().count(), 5]);
    assert_eq!(shaping.hits(), 1);

    // Drawing it again, as every frame may, does not panic again.
    assert_eq!(draw(&mut fonts, &text).len(), 3);
    assert_eq!(shaping.hits(), 1);

    // Other text in that script gets its own chance.
    shaping.set(false);
    let glyphs = draw(&mut fonts, "مرحبا").remove(0);
    assert!(glyphs.iter().all(|glyph| glyph.glyph_id != 0));
}

#[test]
fn text_that_cannot_be_drawn_at_all_leaves_its_line_blank() {
    let (mut fonts, shaping, data) = fonts();
    draw(&mut fonts, "before after");
    shaping.set(true);
    data.set(true);

    let text = format!("before\n{WORD}\nafter");
    let counts: Vec<_> = draw(&mut fonts, &text).iter().map(Vec::len).collect();
    assert_eq!(counts, [6, 0, 5]);
    assert_eq!((shaping.hits(), data.hits()), (1, 1));

    assert_eq!(draw(&mut fonts, &text).len(), 3);
    assert_eq!((shaping.hits(), data.hits()), (1, 1));
}

#[test]
fn a_glyph_the_rasterizer_panics_on_is_left_out() {
    let (mut fonts, _, data) = fonts();
    let glyphs = draw(&mut fonts, "ab").remove(0);
    let [a, b] = [0, 1].map(|index: usize| glyphs[index].physical((0.0, 0.0), 1.0).cache_key);
    let mut cache = SwashCache::new();

    data.set(true);
    assert!(cache.get_image_uncached(&mut fonts, a).is_none());
    assert!(cache.get_image_uncached(&mut fonts, a).is_none());
    assert!(cache.get_outline_commands_uncached(&mut fonts, a).is_none());
    assert_eq!(data.hits(), 1, "asking again does not panic again");

    data.set(false);
    assert!(cache.get_image_uncached(&mut fonts, b).is_some());
    assert!(!is_containing_panics());
}

/// The offsets and fonts of `text` shaped as one line in Fira Mono.
fn shape(fonts: &mut FontSystem, text: &str) -> Vec<(usize, u16, fontdb::ID)> {
    let attrs = Attrs::new().family(Family::Name("Fira Mono"));
    let mut line = BufferLine::new(
        text,
        LineEnding::None,
        AttrsList::new(&attrs),
        Shaping::Advanced,
    );
    line.shape(fonts, 8)
        .spans
        .iter()
        .flat_map(|span| &span.words)
        .flat_map(|word| &word.glyphs)
        .map(|glyph| (glyph.start, glyph.glyph_id, glyph.font_id))
        .collect()
}

#[test]
fn glyphs_from_several_fallback_fonts_keep_their_places() {
    let (mut fonts, ..) = fonts();
    // Hebrew and Arabic letters in turn, in one run from right to left, with a
    // character no font has between them. Each is two or three bytes.
    let text = "אدב\u{e123}رג";
    let glyphs = shape(&mut fonts, text);
    let mut starts: Vec<_> = glyphs.iter().map(|glyph| glyph.0).collect();
    let mut expected: Vec<_> = text.char_indices().map(|(start, _)| start).collect();
    // Only the private character may part the run.
    starts.sort_unstable();
    expected.sort_unstable();
    assert_eq!(starts, expected);

    let run = shape(&mut fonts, "אدבرג");
    let starts: Vec<_> = run.iter().map(|glyph| glyph.0).collect();
    assert_eq!(starts, [8, 6, 4, 2, 0]);
    assert!(run.iter().all(|glyph| glyph.1 != 0));
    assert_eq!((run[0].2, run[1].2), (run[2].2, run[3].2));
    assert_ne!(run[0].2, run[1].2);
}

#[test]
fn a_long_word_no_font_has_does_not_stall() {
    let (mut fonts, ..) = fonts();
    let text = "\u{e123}".repeat(400_000);
    let started = Instant::now();
    assert_eq!(shape(&mut fonts, &text).len(), 400_000);
    // Well under a second; it took minutes when each character searched the
    // whole word.
    assert!(started.elapsed() < Duration::from_secs(30));
}

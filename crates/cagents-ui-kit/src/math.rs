//! LaTeX math in chats and Markdown previews: formulas typeset by RaTeX, a
//! Rust port of KaTeX, and drawn in KaTeX's fonts.
//!
//! The parser typesets a formula when it reads one, which is on the
//! preparation worker for a transcript's messages. Typesetting turns the TeX
//! into a display list in em: glyphs, rules and paths, with the formula's
//! width, its height above the baseline and its depth below. That is all
//! layout needs: an inline formula is laid out as a box that wide in its
//! paragraph (see `Span::inline_box`), and the text around it flows past.
//! Formulas are cached by their source, so a paragraph parsed again as an
//! answer streams in does not typeset its formulas again.
//!
//! Pixels are made later, off the UI thread too. Drawing asks [`draw_all`] for a
//! formula at the size, pixel density and color it is shown at; a raster
//! already made is drawn at once, and one that is not is queued for the
//! rasterizer thread, which wakes the application through [`rendered`] when
//! it has made it. Until then a raster of the same formula at another size or
//! color stands in, so a theme or zoom change does not blank the formulas on
//! screen. Rasters are kept up to a byte budget, least recently drawn first
//! out, but those on screen stay even when they alone are over it.
//!
//! A formula RaTeX cannot parse, or one needing a glyph KaTeX's fonts do not
//! have, is not typeset: the parser shows its source as code instead, so
//! nothing that was written is lost.

use cosmic::iced::advanced::image::{self as image_renderer, Image};
use cosmic::iced::{Color, Rectangle, Size};
use ratex_font::FontId;
use ratex_types::display_item::{DisplayItem, DisplayList};
use ratex_types::path_command::PathCommand;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, OnceLock};
use std::time::Instant;

mod block;
mod laid_out;
mod written;

pub use block::{Room, block, centered, measured};
pub use laid_out::{draw_all, whole};
pub use written::{Delimiters, lines, on_one_line};

/// A formula's em as a multiple of the text's around it.
///
/// KaTeX's fonts are Computer Modern, whose x-height is small beside a
/// sans-serif interface font's; KaTeX sets math 1.21 times the size of the
/// text around it so the two read as one size, and this does the same.
pub const SCALE: f32 = 1.2;

/// The smallest scale a display formula shrinks to before scrolling
/// horizontally instead of becoming too small to read.
pub const DISPLAY_MIN_SCALE: f32 = 0.75;

/// Sources longer than this are shown as written rather than typeset.
const MAX_SOURCE: usize = 4096;
/// Drawing commands one formula may produce.
const MAX_ITEMS: usize = 8192;
/// The largest formula typeset, in its em: wider or taller ones are shown
/// as source, since no chat column could show them legibly.
const MAX_WIDTH: f64 = 400.0;
const MAX_HEIGHT: f64 = 120.0;
/// Typeset formulas kept by source.
const TYPESET_ENTRIES: usize = 4096;
/// Raster bytes kept, about a hundred screens of formulas.
const RASTER_BYTES: usize = 48 << 20;
/// The largest raster made, in pixels; a formula that would be larger is
/// rasterized smaller and drawn scaled up.
const MAX_PIXELS: u64 = 4096 * 1024;

/// A typeset formula.
#[derive(Debug)]
pub struct Formula {
    /// The TeX between the delimiters, as written.
    pub source: Arc<str>,
    /// Whether this is display math, `$$…$$`, rather than inline math.
    pub display: bool,
    /// Width, height above the baseline and depth below it, in math em.
    pub width: f32,
    pub height: f32,
    pub depth: f32,
    items: Box<[Mark]>,
    id: u64,
}

/// Formulas are the same when they are one typesetting: the cache hands the
/// same formula to every paragraph that writes the same source.
impl PartialEq for Formula {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}
impl Eq for Formula {}

/// One drawing command of a typeset formula, in math em from its top left.
#[derive(Debug)]
enum Mark {
    Glyph {
        font: FontId,
        glyph: ab_glyph::GlyphId,
        x: f32,
        y: f32,
        scale: f32,
        color: Ink,
    },
    /// A rule centered on `y`, at least a device pixel thick.
    Line {
        x: f32,
        y: f32,
        width: f32,
        thickness: f32,
        color: Ink,
    },
    Rect {
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        color: Ink,
    },
    Path {
        x: f32,
        y: f32,
        commands: Box<[PathCommand]>,
        fill: bool,
        color: Ink,
    },
}

/// The color a mark is drawn in: the text's, unless the TeX set one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ink {
    Text,
    Set([u8; 4]),
}

impl Formula {
    /// The room the formula takes in its line, in em of the text around it.
    pub fn advance(&self) -> f32 {
        self.width * SCALE
    }

    /// How much the formula scales down to fit inside `room` pixels when the
    /// surrounding text is `text_size` pixels tall.
    ///
    /// Inline formulas scale as far as needed to stay in their line; display
    /// formulas clamp at [`DISPLAY_MIN_SCALE`] and scroll horizontally when
    /// they are still wider than `room`.
    pub fn fit_scale(&self, room: f32, text_size: f32) -> f32 {
        let natural = self.advance() * text_size;
        if natural > room && room > 0.0 && room.is_finite() {
            let fit = room / natural;
            if self.display {
                fit.max(DISPLAY_MIN_SCALE)
            } else {
                fit
            }
        } else {
            1.0
        }
    }

    /// The width the formula occupies in pixels inside `room`, matching
    /// [`Self::fit_scale`].
    pub fn fitted_width(&self, room: f32, text_size: f32) -> f32 {
        self.advance() * text_size * self.fit_scale(room, text_size)
    }

    /// The line height, relative to the text's size, that a line holding
    /// this formula needs so that the formula stays inside it, given the
    /// paragraph's own relative line height.
    ///
    /// Lines center their text's ascent and descent in their height, so the
    /// height grows by twice what the formula reaches past either. Those are
    /// taken low, as an interface font's least, which can only make the line
    /// a little taller than it needs to be. Display math is given half an em
    /// of room above and below as well.
    pub fn line_height(&self, line: f32) -> f32 {
        self.line_height_scaled(line, 1.0)
    }

    /// [`Self::line_height`] when the formula is drawn at `scale` (from
    /// [`Self::fit_scale`]).
    pub fn line_height_scaled(&self, line: f32, scale: f32) -> f32 {
        const ASCENT: f32 = 0.85;
        const DESCENT: f32 = 0.2;
        let scaled = SCALE * scale;
        let over = (self.height * scaled - ASCENT)
            .max(self.depth * scaled - DESCENT)
            .max(0.0);
        let margin = if self.display { 1.0 } else { 0.0 };
        line.max(ASCENT + DESCENT + 2.0 * over + margin)
    }
}

/// `source` typeset as inline or display math, or `None` when it cannot be.
///
/// Results are cached by source, failures included.
pub fn typeset(source: &str, display: bool) -> Option<Arc<Formula>> {
    static CACHE: LazyLock<Mutex<Typeset>> = LazyLock::new(Mutex::default);
    let key = (display, Box::<str>::from(source));
    if let Some(found) = lock(&CACHE).entries.get(&key) {
        return found.clone();
    }
    let formula = typeset_uncached(source, display).map(Arc::new);
    let mut cache = lock(&CACHE);
    if cache.order.len() >= TYPESET_ENTRIES
        && let Some(oldest) = cache.order.pop_front()
    {
        cache.entries.remove(&oldest);
    }
    if cache.entries.insert(key.clone(), formula.clone()).is_none() {
        cache.order.push_back(key);
    }
    formula
}

#[derive(Default)]
struct Typeset {
    entries: HashMap<(bool, Box<str>), Option<Arc<Formula>>>,
    order: VecDeque<(bool, Box<str>)>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Whether `source` defines macros. A formula in an answer has no use for
/// them, and a definition expanding into itself is the one way a short
/// source makes typesetting slow, which streaming does on the UI thread.
fn defines_macros(source: &str) -> bool {
    const DEFINING: [&str; 10] = [
        "def",
        "gdef",
        "edef",
        "xdef",
        "let",
        "futurelet",
        "newcommand",
        "renewcommand",
        "providecommand",
        "global",
    ];
    source.match_indices('\\').any(|(at, _)| {
        let name = source[at + 1..]
            .split(|character: char| !character.is_ascii_alphabetic())
            .next()
            .unwrap_or_default();
        DEFINING.contains(&name)
    })
}

fn typeset_uncached(source: &str, display: bool) -> Option<Formula> {
    if source.len() > MAX_SOURCE || source.trim().is_empty() || defines_macros(source) {
        return None;
    }
    // A layout failure the engine does not report as an error must show the
    // source, not take the preparation worker down with it.
    let list = std::panic::catch_unwind(|| {
        let nodes = ratex_parser::parse(source).ok()?;
        let options = ratex_layout::LayoutOptions {
            style: if display {
                ratex_types::math_style::MathStyle::Display
            } else {
                ratex_types::math_style::MathStyle::Text
            },
            ..Default::default()
        };
        let tree = ratex_layout::layout(&nodes, &options);
        ratex_layout::validate_layout(&tree).ok()?;
        Some(ratex_layout::to_display_list(&tree))
    })
    .ok()??;
    prepared(source, display, &list)
}

/// The display list as marks in fonts this module has, or `None` when it
/// is out of bounds or needs a glyph none of them have.
fn prepared(source: &str, display: bool, list: &DisplayList) -> Option<Formula> {
    let finite = |value: f64| value.is_finite() && value.abs() < 1e4;
    if list.items.len() > MAX_ITEMS
        || !finite(list.width)
        || !finite(list.height)
        || !finite(list.depth)
        || list.width > MAX_WIDTH
        || list.height + list.depth > MAX_HEIGHT
    {
        return None;
    }
    let ink = |color: &ratex_types::color::Color| {
        let channel = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
        let rgba = [
            channel(color.r),
            channel(color.g),
            channel(color.b),
            channel(color.a),
        ];
        // Layout colors what the TeX leaves alone black.
        if rgba == [0, 0, 0, 255] {
            Ink::Text
        } else {
            Ink::Set(rgba)
        }
    };
    let mut items = Vec::with_capacity(list.items.len());
    for item in &list.items {
        items.push(match item {
            DisplayItem::GlyphPath {
                x,
                y,
                scale,
                font,
                char_code,
                color,
            } => {
                if !finite(*x) || !finite(*y) || !finite(*scale) {
                    return None;
                }
                let (font, glyph) = glyph(font, *char_code)?;
                Mark::Glyph {
                    font,
                    glyph,
                    x: *x as f32,
                    y: *y as f32,
                    scale: *scale as f32,
                    color: ink(color),
                }
            }
            DisplayItem::Line {
                x,
                y,
                width,
                thickness,
                color,
                ..
            } => Mark::Line {
                x: *x as f32,
                y: *y as f32,
                width: *width as f32,
                thickness: *thickness as f32,
                color: ink(color),
            },
            DisplayItem::Rect {
                x,
                y,
                width,
                height,
                color,
            } => Mark::Rect {
                x: *x as f32,
                y: *y as f32,
                width: *width as f32,
                height: *height as f32,
                color: ink(color),
            },
            DisplayItem::Path {
                x,
                y,
                commands,
                fill,
                color,
            } => Mark::Path {
                x: *x as f32,
                y: *y as f32,
                commands: commands.clone().into_boxed_slice(),
                fill: *fill,
                color: ink(color),
            },
        });
    }
    static NEXT: AtomicU64 = AtomicU64::new(1);
    Some(Formula {
        source: Arc::from(source),
        display,
        width: list.width as f32,
        height: list.height as f32,
        depth: list.depth as f32,
        items: items.into_boxed_slice(),
        id: NEXT.fetch_add(1, Ordering::Relaxed),
    })
}

/// The KaTeX font and glyph that draw `char_code` for a glyph laid out in
/// `font`, as KaTeX does: from that font, else from its main roman.
fn glyph(font: &str, char_code: u32) -> Option<(FontId, ab_glyph::GlyphId)> {
    use ab_glyph::Font as _;
    let fonts = fonts();
    let font = FontId::parse(font)?;
    let find = |font: FontId| {
        let face = fonts.get(&font)?;
        let glyph = face.glyph_id(ratex_font::katex_ttf_glyph_char(font, char_code));
        (glyph.0 != 0).then_some((font, glyph))
    };
    find(font).or_else(|| find(FontId::MainRegular))
}

/// KaTeX's fonts, parsed once. The fonts ship inside the executable.
fn fonts() -> &'static HashMap<FontId, ab_glyph::FontRef<'static>> {
    static FONTS: OnceLock<HashMap<FontId, ab_glyph::FontRef<'static>>> = OnceLock::new();
    FONTS.get_or_init(|| {
        use FontId::*;
        [
            AmsRegular,
            CaligraphicRegular,
            FrakturRegular,
            FrakturBold,
            MainBold,
            MainBoldItalic,
            MainItalic,
            MainRegular,
            MathBoldItalic,
            MathItalic,
            SansSerifBold,
            SansSerifItalic,
            SansSerifRegular,
            ScriptRegular,
            Size1Regular,
            Size2Regular,
            Size3Regular,
            Size4Regular,
            TypewriterRegular,
        ]
        .into_iter()
        .filter_map(|id| {
            let file = format!("KaTeX_{}.ttf", id.as_str());
            let std::borrow::Cow::Borrowed(bytes) = ratex_katex_fonts::ttf_bytes(&file)? else {
                return None;
            };
            Some((id, ab_glyph::FontRef::try_from_slice(bytes).ok()?))
        })
        .collect()
    })
}

/// The color a formula's own text is laid out in: clear, so that only the
/// typeset formula shows, carrying the color the formula is drawn in when it
/// is not the text's, such as a link's. See [`ink`].
pub fn clear(ink: Option<Color>) -> Color {
    ink.map_or(Color::TRANSPARENT, |ink| Color { a: 0.0, ..ink })
}

/// The color a formula laid out in `span` color is drawn in, given the
/// text's.
pub fn ink(span: Option<Color>, text: Color) -> Color {
    match span {
        Some(Color { r, g, b, .. }) if r > 0.0 || g > 0.0 || b > 0.0 => Color { r, g, b, a: 1.0 },
        _ => text,
    }
}

/// Draws `formula` with its left edge at `left` and its baseline at
/// `baseline`, its em `text_size * SCALE` logical pixels, scaled down to fit
/// `room` when it is wider, in `color` where the TeX sets none. Its raster is
/// made for `scale` device pixels to a logical one, so that it is drawn one
/// texel to a pixel.
///
/// Draws nothing until the formula has a raster at any size or color.
fn draw(
    renderer: &mut cosmic::Renderer,
    formula: &Arc<Formula>,
    left: f32,
    baseline: f32,
    room: f32,
    text_size: f32,
    color: Color,
    clip: Rectangle,
    scale: f32,
) {
    let natural = text_size * SCALE;
    let fit = formula.fit_scale(room, text_size);
    let em = natural * fit;
    // Nothing is rasterized for a formula out of sight.
    let reach = em * 0.5;
    let extent = Rectangle::new(
        cosmic::iced::Point::new(left - reach, baseline - formula.height * em - reach),
        Size::new(
            formula.width * em + 2.0 * reach,
            (formula.height + formula.depth) * em + 2.0 * reach,
        ),
    );
    if extent.intersection(&clip).is_none() {
        return;
    }
    let wanted = Key {
        formula: formula.id,
        quarter_ppem: ((em * scale * 4.0).round() as u32).max(1),
        color: color.into_rgba8(),
    };
    let Some(raster) = Rasters::get(formula, wanted) else {
        return;
    };
    // A stand-in raster made at another size is scaled to this one.
    let ratio = (wanted.quarter_ppem as f32) / (raster.quarter_ppem as f32);
    let pad = raster.pad * ratio / scale;
    let snap = |value: f32| (value * scale).round() / scale;
    let bounds = Rectangle::new(
        cosmic::iced::Point::new(snap(left - pad), snap(baseline - formula.height * em - pad)),
        Size::new(
            raster.width as f32 * ratio / scale,
            raster.height as f32 * ratio / scale,
        ),
    );
    image_renderer::Renderer::draw_image(
        renderer,
        Image::new(raster.handle.clone()).snap(true),
        bounds,
        clip,
    );
}

/// Tells the rasterizer that the frame drawn at `now` begins, so that it keeps
/// what the frame draws. Every formula in view may say so of one frame.
pub fn frame(now: Instant) {
    lock(&RASTERS.state).begin_frame(now);
}

/// Increments each time the rasterizer has made rasters, which drawing them
/// may now show.
pub fn rendered() -> tokio::sync::watch::Receiver<u64> {
    RASTERS.wake.subscribe()
}

/// An item each time the rasterizer has made rasters, for the application to
/// draw again.
pub fn updates() -> impl cosmic::iced::futures::Stream<Item = ()> + Send + 'static {
    cosmic::iced::futures::stream::unfold(rendered(), |mut receiver| async move {
        receiver.changed().await.ok()?;
        receiver.borrow_and_update();
        Some(((), receiver))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    formula: u64,
    quarter_ppem: u32,
    color: [u8; 4],
}

struct Raster {
    handle: cosmic::iced::advanced::image::Handle,
    width: u32,
    height: u32,
    /// The room around the formula's box, in device pixels, which glyphs
    /// overhanging its edges and anti-aliasing draw in.
    pad: f32,
    quarter_ppem: u32,
}

struct Rasters {
    state: Mutex<RasterState>,
    work: Condvar,
    wake: tokio::sync::watch::Sender<u64>,
}

#[derive(Default)]
struct RasterState {
    made: HashMap<Key, (Arc<Raster>, u64)>,
    /// The raster most recently made of each formula, which stands in for
    /// it at other sizes and colors.
    latest: HashMap<u64, Key>,
    bytes: usize,
    clock: u64,
    /// The frame being drawn, by the time it is drawn at.
    frame: Option<Instant>,
    /// The clock as the frame before that one began, and as that one did.
    frames_began: [u64; 2],
    /// When each raster in `queue` was last asked for.
    queued: HashMap<Key, u64>,
    /// Newest last: what was asked for last is on screen now.
    queue: Vec<(Key, Arc<Formula>)>,
    worker: bool,
    /// Rasters made since the application was last woken.
    unseen: u32,
    /// Rasters that could not be made.
    failed: HashSet<Key>,
}

static RASTERS: LazyLock<Rasters> = LazyLock::new(|| Rasters {
    state: Mutex::default(),
    work: Condvar::new(),
    wake: tokio::sync::watch::channel(0).0,
});

impl Rasters {
    fn get(formula: &Arc<Formula>, key: Key) -> Option<Arc<Raster>> {
        let rasters = &*RASTERS;
        let mut state = lock(&rasters.state);
        state.clock += 1;
        let clock = state.clock;
        if let Some((raster, used)) = state.made.get_mut(&key) {
            *used = clock;
            return Some(raster.clone());
        }
        if !state.failed.contains(&key) && state.queued.insert(key, clock).is_none() {
            state.queue.push((key, formula.clone()));
            // The rasterizer serves what is on screen: a long scroll leaves
            // a backlog that no longer is, so the oldest requests go first.
            if state.queue.len() > 512 {
                let stale = state.queue.remove(0).0;
                state.queued.remove(&stale);
            }
            if !state.worker {
                state.worker = std::thread::Builder::new()
                    .name("chat-math".into())
                    .spawn(Self::work)
                    .is_ok();
            }
            rasters.work.notify_one();
        }
        let stand_in = state.latest.get(&key.formula).copied()?;
        let (raster, used) = state.made.get_mut(&stand_in)?;
        *used = clock;
        Some(raster.clone())
    }

    fn work() {
        let rasters = &*RASTERS;
        loop {
            let (key, formula) = {
                let mut state = lock(&rasters.state);
                loop {
                    if let Some(job) = state.queue.pop() {
                        break job;
                    }
                    state = rasters
                        .work
                        .wait(state)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
            };
            let raster = std::panic::catch_unwind(|| rasterize(&formula, key))
                .ok()
                .flatten();
            let mut state = lock(&rasters.state);
            let asked = state.queued.remove(&key).unwrap_or_default();
            match raster {
                Some(raster) => {
                    let bytes = raster.width as usize * raster.height as usize * 4;
                    state.bytes += bytes;
                    state.made.insert(key, (Arc::new(raster), asked));
                    state.latest.insert(key.formula, key);
                    if state.bytes > RASTER_BYTES {
                        state.evict();
                    }
                    state.unseen += 1;
                }
                // Not asked for again on every frame it is in sight.
                None => {
                    if state.failed.len() >= 4096 {
                        state.failed.clear();
                    }
                    state.failed.insert(key);
                }
            }
            // Wake the application once the backlog is drained, or now and
            // then while it is long, rather than once for every formula.
            let wake = state.queue.is_empty() || state.unseen >= 16;
            if wake {
                state.unseen = 0;
            }
            drop(state);
            if wake {
                rasters.wake.send_modify(|count| *count += 1);
            }
        }
    }
}

impl RasterState {
    fn begin_frame(&mut self, now: Instant) {
        if self.frame.replace(now) != Some(now) {
            self.frames_began = [self.frames_began[1], self.clock];
        }
    }

    /// Drops the least recently drawn rasters until a quarter of the budget
    /// is free, or only what is on screen is left: dropped, that would be
    /// made again at once, in place of something else on screen.
    fn evict(&mut self) {
        // The current frame may not have drawn all of its formulas yet, so
        // those of the frame before count as on screen too.
        let [on_screen_since, _] = self.frames_began;
        let mut ages = self
            .made
            .iter()
            .filter(|(_, (_, used))| *used <= on_screen_since)
            .map(|(key, (_, used))| (*used, *key))
            .collect::<Vec<_>>();
        ages.sort_unstable_by_key(|(used, _)| *used);
        for (_, key) in ages {
            if self.bytes <= RASTER_BYTES / 4 * 3 {
                break;
            }
            if let Some((raster, _)) = self.made.remove(&key) {
                self.bytes -= raster.width as usize * raster.height as usize * 4;
            }
            if self.latest.get(&key.formula) == Some(&key) {
                self.latest.remove(&key.formula);
            }
        }
    }
}

/// `formula` drawn into straight-alpha RGBA at `key`'s size and color.
fn rasterize(formula: &Formula, key: Key) -> Option<Raster> {
    use ab_glyph::Font as _;
    use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Rect, Stroke, Transform};
    // A raster larger than the cap is made smaller, and drawn scaled up.
    let size = |ppem: f32| {
        let pad = (ppem * 0.25).ceil() + 1.0;
        let width = (formula.width * ppem + 2.0 * pad).ceil().max(1.0);
        let height = ((formula.height + formula.depth) * ppem + 2.0 * pad)
            .ceil()
            .max(1.0);
        (pad, width, height)
    };
    let mut quarter_ppem = key.quarter_ppem;
    let (mut pad, mut width, mut height) = size(quarter_ppem as f32 / 4.0);
    let pixels = width as f64 * height as f64;
    if pixels > MAX_PIXELS as f64 {
        let shrink = (MAX_PIXELS as f64 / pixels).sqrt() * 0.95;
        quarter_ppem = ((quarter_ppem as f64 * shrink).floor() as u32).max(1);
        (pad, width, height) = size(quarter_ppem as f32 / 4.0);
    }
    let ppem = quarter_ppem as f32 / 4.0;
    if !width.is_finite() || !height.is_finite() || width as f64 * height as f64 > MAX_PIXELS as f64
    {
        return None;
    }
    let mut pixmap = Pixmap::new(width as u32, height as u32)?;
    let paint = |ink: Ink| {
        let [r, g, b, a] = match ink {
            Ink::Text => key.color,
            Ink::Set(color) => color,
        };
        let mut paint = Paint::default();
        paint.set_color_rgba8(r, g, b, a);
        paint.anti_alias = true;
        paint
    };
    let at = |x: f32, y: f32| (pad + x * ppem, pad + y * ppem);
    let fonts = fonts();
    for mark in &formula.items {
        match mark {
            Mark::Glyph {
                font,
                glyph,
                x,
                y,
                scale,
                color,
            } => {
                let Some(face) = fonts.get(font) else {
                    continue;
                };
                let Some(outline) = face.outline(*glyph) else {
                    continue;
                };
                let units = face.units_per_em().unwrap_or(1000.0);
                let size = ppem * scale / units;
                let (left, base) = at(*x, *y);
                let point = |p: ab_glyph::Point| (left + p.x * size, base - p.y * size);
                let mut path = PathBuilder::new();
                let mut last: Option<(f32, f32)> = None;
                for curve in &outline.curves {
                    use ab_glyph::OutlineCurve::*;
                    let (start, end) = match curve {
                        Line(a, b) | Quad(a, _, b) | Cubic(a, _, _, b) => (point(*a), point(*b)),
                    };
                    if last.is_none_or(|(x, y)| {
                        (x - start.0).abs() > 0.01 || (y - start.1).abs() > 0.01
                    }) {
                        if last.is_some() {
                            path.close();
                        }
                        path.move_to(start.0, start.1);
                    }
                    match curve {
                        Line(..) => path.line_to(end.0, end.1),
                        Quad(_, control, _) => {
                            let control = point(*control);
                            path.quad_to(control.0, control.1, end.0, end.1);
                        }
                        Cubic(_, first, second, _) => {
                            let (first, second) = (point(*first), point(*second));
                            path.cubic_to(first.0, first.1, second.0, second.1, end.0, end.1);
                        }
                    }
                    last = Some(end);
                }
                if last.is_some() {
                    path.close();
                }
                if let Some(path) = path.finish() {
                    pixmap.fill_path(
                        &path,
                        &paint(*color),
                        FillRule::Winding,
                        Transform::identity(),
                        None,
                    );
                }
            }
            Mark::Line {
                x,
                y,
                width,
                thickness,
                color,
            } => {
                // A fraction bar thinner than a pixel would be a faint
                // smear; TeX's rules are drawn a whole pixel at least, on
                // the pixel grid.
                let thickness = (thickness * ppem).max(1.0).round();
                let (left, middle) = at(*x, *y);
                let top = (middle - thickness / 2.0).round();
                if let Some(rect) = Rect::from_xywh(left, top, width * ppem, thickness) {
                    pixmap.fill_rect(rect, &paint(*color), Transform::identity(), None);
                }
            }
            Mark::Rect {
                x,
                y,
                width,
                height,
                color,
            } => {
                let (left, top) = at(*x, *y);
                if let Some(rect) = Rect::from_xywh(left, top, width * ppem, height * ppem) {
                    pixmap.fill_rect(rect, &paint(*color), Transform::identity(), None);
                }
            }
            Mark::Path {
                x,
                y,
                commands,
                fill,
                color,
            } => {
                let (left, top) = at(*x, *y);
                let point = |x: f64, y: f64| (left + x as f32 * ppem, top + y as f32 * ppem);
                // Stretchy symbols are built from several subpaths whose
                // windings can oppose; each is filled on its own, as KaTeX's
                // even-odd SVG paths are.
                let starts = commands
                    .iter()
                    .enumerate()
                    .filter(|(index, command)| {
                        *index == 0 || matches!(command, PathCommand::MoveTo { .. })
                    })
                    .map(|(index, _)| index)
                    .chain([commands.len()])
                    .collect::<Vec<_>>();
                for part in starts.windows(2) {
                    let mut path = PathBuilder::new();
                    for command in &commands[part[0]..part[1]] {
                        match *command {
                            PathCommand::MoveTo { x, y } => {
                                let (x, y) = point(x, y);
                                path.move_to(x, y);
                            }
                            PathCommand::LineTo { x, y } => {
                                let (x, y) = point(x, y);
                                path.line_to(x, y);
                            }
                            PathCommand::QuadTo { x1, y1, x, y } => {
                                let ((x1, y1), (x, y)) = (point(x1, y1), point(x, y));
                                path.quad_to(x1, y1, x, y);
                            }
                            PathCommand::CubicTo {
                                x1,
                                y1,
                                x2,
                                y2,
                                x,
                                y,
                            } => {
                                let ((x1, y1), (x2, y2), (x, y)) =
                                    (point(x1, y1), point(x2, y2), point(x, y));
                                path.cubic_to(x1, y1, x2, y2, x, y);
                            }
                            PathCommand::Close => path.close(),
                        }
                    }
                    let Some(path) = path.finish() else {
                        continue;
                    };
                    if *fill {
                        pixmap.fill_path(
                            &path,
                            &paint(*color),
                            FillRule::EvenOdd,
                            Transform::identity(),
                            None,
                        );
                    } else {
                        let stroke = Stroke {
                            width: (0.04 * ppem).max(1.0),
                            ..Stroke::default()
                        };
                        pixmap.stroke_path(
                            &path,
                            &paint(*color),
                            &stroke,
                            Transform::identity(),
                            None,
                        );
                    }
                }
            }
        }
    }
    let pixels = pixmap
        .pixels()
        .iter()
        .flat_map(|pixel| {
            let straight = pixel.demultiply();
            [
                straight.red(),
                straight.green(),
                straight.blue(),
                straight.alpha(),
            ]
        })
        .collect::<Vec<u8>>();
    Some(Raster {
        handle: cosmic::iced::advanced::image::Handle::from_rgba(
            pixmap.width(),
            pixmap.height(),
            pixels,
        ),
        width: pixmap.width(),
        height: pixmap.height(),
        pad,
        quarter_ppem,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typesets_fractions_scripts_greek_operators_matrices_text_and_ams_environments() {
        for source in [
            r"\frac{a}{b} + x^2_i + \alpha\beta\gamma",
            r"\sum_{i=1}^n i = \frac{n(n+1)}{2}",
            r"\int_0^\infty e^{-x^2}\,dx = \frac{\sqrt{\pi}}{2}",
            r"\begin{pmatrix} 1 & 2 \\ 3 & 4 \end{pmatrix}",
            r"f(x) = \begin{cases} x & x > 0 \\ -x & \text{otherwise} \end{cases}",
            r"\begin{aligned} a &= b + c \\ d &= \frac{e}{f} \end{aligned}",
            r"\max_\Phi \; \mathbb{E}\!\left[\sum_{t=1}^{T_{\text{life}}} r_t\right], \qquad a_t \sim \pi_\Phi(\mathcal{H}_{1:t})",
        ] {
            let formula = typeset(source, true).unwrap_or_else(|| panic!("{source} typesets"));
            assert!(formula.width > 0.0 && formula.height > 0.0, "{source}");
            assert!(!formula.items.is_empty(), "{source}");
        }
    }

    #[test]
    fn invalid_or_unsupported_tex_is_not_typeset() {
        for source in [r"\frac{1}{", r"\notacommand{x}", "", "   ", r"\text{汉字}"] {
            assert!(
                typeset(source, false).is_none(),
                "{source:?} is shown as source"
            );
        }
        assert!(typeset(&"x+".repeat(MAX_SOURCE), false).is_none());
        for source in [r"\def\a{x}\a", r"\newcommand{\b}{y}\b", r"\let\c=\alpha \c"] {
            assert!(
                typeset(source, false).is_none(),
                "{source:?} defines macros"
            );
        }
        assert!(typeset(r"\delta + \left( x \right)", false).is_some());
    }

    #[test]
    fn typesetting_is_cached_by_source_and_style() {
        let first = typeset("x^2", false).expect("typesets");
        assert!(Arc::ptr_eq(&first, &typeset("x^2", false).expect("cached")));
        let display = typeset("x^2", true).expect("typesets");
        assert!(!Arc::ptr_eq(&first, &display));
        assert!(display.display && !first.display);
    }

    #[test]
    fn inline_math_is_text_style_and_display_math_display_style() {
        let inline = typeset(r"\sum_{i=1}^n \frac{1}{i}", false).expect("typesets");
        let display = typeset(r"\sum_{i=1}^n \frac{1}{i}", true).expect("typesets");
        assert!(inline.height + inline.depth < display.height + display.depth);
    }

    #[test]
    fn a_tall_formula_raises_its_line_height_and_a_short_one_keeps_it() {
        let short = typeset("x", false).expect("typesets");
        assert_eq!(short.line_height(1.3), 1.3);
        let tall =
            typeset(r"\left(\frac{\frac{a}{b}}{\frac{c}{d}}\right)", false).expect("typesets");
        let line = tall.line_height(1.3);
        assert!(line > 1.3);
        // The line's centered text box reaches past the formula on both sides.
        let ascent = (line - 1.05) / 2.0 + 0.85;
        let descent = (line - 1.05) / 2.0 + 0.2;
        assert!(ascent >= tall.height * SCALE - 1e-4);
        assert!(descent >= tall.depth * SCALE - 1e-4);
    }

    #[test]
    fn rasters_cover_the_box_in_the_requested_color() {
        let formula = typeset(r"\frac{a}{b}", false).expect("typesets");
        let key = Key {
            formula: formula.id,
            quarter_ppem: 4 * 40,
            color: [10, 200, 30, 255],
        };
        let raster = rasterize(&formula, key).expect("rasterizes");
        assert!(raster.width as f32 >= formula.width * 40.0);
        assert!(raster.height as f32 >= (formula.height + formula.depth) * 40.0);
        let cosmic::iced::advanced::image::Handle::Rgba { pixels, .. } = &raster.handle else {
            panic!("an RGBA handle");
        };
        let inked = pixels
            .chunks_exact(4)
            .filter(|pixel| pixel[3] == 255)
            .collect::<Vec<_>>();
        assert!(!inked.is_empty());
        assert!(inked.iter().all(|pixel| pixel[..3] == [10, 200, 30]));
    }

    /// What a formula costs: typesetting it once and again, rasterizing it,
    /// and finding its raster while drawing, which is all the UI thread does.
    #[test]
    #[ignore = "performance measurement; run with --ignored --nocapture"]
    fn measure_formula_costs() {
        use std::time::Duration;
        const CORPUS: [&str; 8] = [
            r"E = mc^2",
            r"a_t \sim \pi_\Phi(\mathcal{H}_{1:t})",
            r"\frac{n(n+1)}{2}",
            r"\sum_{i=1}^n i^2 = \frac{n(n+1)(2n+1)}{6}",
            r"\int_0^\infty e^{-x^2}\,dx = \frac{\sqrt{\pi}}{2}",
            r"\begin{pmatrix} 1 & 2 \\ 3 & 4 \end{pmatrix}",
            r"f(x) = \begin{cases} x & x > 0 \\ -x & \text{otherwise} \end{cases}",
            r"\max_\Phi \; \mathbb{E}\!\left[\sum_{t=1}^{T_{\text{life}}} r_t\right]",
        ];
        let rounds = 200;
        let per = |elapsed: Duration, count: usize| elapsed / count as u32;
        let _ = typeset("x", false); // the engine's one-off start-up
        let start = Instant::now();
        let mut formulas = Vec::new();
        for round in 0..rounds {
            for source in CORPUS {
                // A distinct source each time, so that none is cached.
                formulas.push(typeset(&format!("{source} + {round}"), true).expect("typesets"));
            }
        }
        let cold = per(start.elapsed(), formulas.len());
        let start = Instant::now();
        for round in 0..rounds {
            for source in CORPUS {
                std::hint::black_box(typeset(&format!("{source} + {round}"), true));
            }
        }
        let warm = per(start.elapsed(), formulas.len());
        let mut rasters = Vec::new();
        for (scale, label) in [(1.0, "1x"), (2.0, "2x")] {
            let start = Instant::now();
            let mut bytes = 0;
            for formula in &formulas[..CORPUS.len() * 20] {
                let key = Key {
                    formula: formula.id,
                    quarter_ppem: (14.0 * SCALE * scale * 4.0) as u32,
                    color: [255, 255, 255, 255],
                };
                let raster = rasterize(formula, key).expect("rasterizes");
                bytes += raster.width as usize * raster.height as usize * 4;
            }
            rasters.push(format!(
                "raster {label} at 14px: {:?} each, {} KiB each",
                per(start.elapsed(), CORPUS.len() * 20),
                bytes / (CORPUS.len() * 20) / 1024
            ));
        }
        // The UI thread's part of drawing a formula whose raster is made.
        let formula = &formulas[0];
        let key = Key {
            formula: formula.id,
            quarter_ppem: 4 * 17,
            color: [255, 255, 255, 255],
        };
        let raster = rasterize(formula, key).expect("rasterizes");
        {
            let mut state = lock(&RASTERS.state);
            state.made.insert(key, (Arc::new(raster), 0));
        }
        let lookups = 100_000;
        let start = Instant::now();
        for _ in 0..lookups {
            std::hint::black_box(Rasters::get(formula, key));
        }
        let lookup = per(start.elapsed(), lookups);
        // The heaviest formulas a source within the limits can be.
        let nested = (0..30).fold("x".to_owned(), |inner, _| format!(r"\frac{{{inner}}}{{y}}"));
        let matrix = format!(
            r"\begin{{pmatrix}} {} \end{{pmatrix}}",
            vec![vec!["a_{ij}"; 20].join(" & "); 20].join(r" \\ ")
        );
        let long = r"\sqrt{x_i^2} + ".repeat(MAX_SOURCE / 16);
        let heavy = [nested, matrix, long]
            .iter()
            .filter(|source| source.len() <= MAX_SOURCE)
            .map(|source| {
                let start = Instant::now();
                let typeset = typeset_uncached(source, true).is_some();
                format!("{} bytes ({typeset}): {:?}", source.len(), start.elapsed())
            })
            .collect::<Vec<_>>();
        println!("heaviest typesets: {}", heavy.join("; "));
        println!(
            "typeset cold: {cold:?} each; cached: {warm:?} each\n{}\ndraw lookup: {lookup:?} each",
            rasters.join("\n")
        );
    }

    #[test]
    fn rasters_on_screen_stay_when_they_alone_are_over_the_budget() {
        // Three of these are the whole budget.
        const BYTES: usize = 4096 * 1024 * 4;
        fn key(formula: u64) -> Key {
            Key {
                formula,
                quarter_ppem: 68,
                color: [255; 4],
            }
        }
        fn make(state: &mut RasterState, formula: u64) {
            state.clock += 1;
            let raster = Raster {
                handle: cosmic::iced::advanced::image::Handle::from_rgba(1, 1, vec![0; 4]),
                width: 4096,
                height: 1024,
                pad: 0.0,
                quarter_ppem: 68,
            };
            state.bytes += BYTES;
            state
                .made
                .insert(key(formula), (Arc::new(raster), state.clock));
        }
        fn kept(state: &RasterState) -> Vec<u64> {
            let mut kept: Vec<_> = state.made.keys().map(|key| key.formula).collect();
            kept.sort_unstable();
            kept
        }
        let start = Instant::now();
        let at = |frame: u64| start + std::time::Duration::from_millis(frame);
        let mut state = RasterState::default();
        state.begin_frame(at(0));
        make(&mut state, 0);
        state.begin_frame(at(1));
        for formula in 1..=3 {
            make(&mut state, formula);
        }
        // A frame that has yet to draw what the one before it did, as each
        // of its formulas says it begins.
        state.begin_frame(at(2));
        state.begin_frame(at(2));
        state.evict();
        assert_eq!(kept(&state), [1, 2, 3], "only what scrolled away went");
        assert_eq!(state.bytes, 3 * BYTES);
        // That frame drew none of them, so they are off screen in the next.
        state.begin_frame(at(3));
        state.evict();
        assert_eq!(kept(&state), [2, 3], "down to three quarters");
    }

    #[test]
    fn a_formula_too_large_to_rasterize_at_its_size_is_made_smaller() {
        let formula =
            typeset(r"\begin{pmatrix} 1 & 2 \\ 3 & 4 \end{pmatrix}", true).expect("typesets");
        let key = Key {
            formula: formula.id,
            quarter_ppem: 4 * 4000,
            color: [255, 255, 255, 255],
        };
        let raster = rasterize(&formula, key).expect("rasterizes smaller");
        assert!(raster.quarter_ppem < key.quarter_ppem);
        assert!(u64::from(raster.width) * u64::from(raster.height) <= MAX_PIXELS);
    }

    #[test]
    fn tex_colors_are_kept_and_the_rest_takes_the_text_color() {
        let formula = typeset(r"{\color{red} a} + b", false).expect("typesets");
        assert!(formula.items.iter().any(|mark| matches!(
            mark,
            Mark::Glyph {
                color: Ink::Set([255, 0, 0, 255]),
                ..
            }
        )));
        assert!(formula.items.iter().any(|mark| matches!(
            mark,
            Mark::Glyph {
                color: Ink::Text,
                ..
            }
        )));
    }

    #[test]
    fn display_math_clamps_scale_floor_while_inline_math_scales_to_fit() {
        let wide = r"\sum_{i=1}^{n} a_i x^i + \sum_{j=1}^{m} b_j y^j + \sum_{k=1}^{p} c_k z^k = \int_0^\infty f(t)\,dt";
        let display = typeset(wide, true).expect("display typesets");
        let inline = typeset(wide, false).expect("inline typesets");
        let text_size = 14.0;
        let natural = display.advance() * text_size;

        // Regime 1: plenty of room -> unscaled.
        assert_eq!(display.fit_scale(natural + 40.0, text_size), 1.0);
        assert!((display.fitted_width(natural + 40.0, text_size) - natural).abs() < 0.01);

        // Regime 2: mild overflow (between DISPLAY_MIN_SCALE and 1.0) -> scales to fit room.
        let mild_room = natural * 0.85;
        assert!((display.fit_scale(mild_room, text_size) - 0.85).abs() < 1e-4);
        assert!((display.fitted_width(mild_room, text_size) - mild_room).abs() < 0.1);

        // Regime 3: severe overflow -> display clamps at DISPLAY_MIN_SCALE so it scrolls;
        // inline continues to scale down to fit its line.
        let narrow_room = natural * 0.4;
        assert_eq!(display.fit_scale(narrow_room, text_size), DISPLAY_MIN_SCALE);
        assert!(
            display.fitted_width(narrow_room, text_size) > narrow_room,
            "clamped display formula should overflow narrow_room so it scrolls horizontally"
        );
        assert!(
            (inline.fit_scale(narrow_room, text_size)
                - (narrow_room / (inline.advance() * text_size)))
                .abs()
                < 1e-4
        );

        // Non-finite room (e.g. inside an unbounded horizontal scrollable) stays unscaled.
        assert_eq!(display.fit_scale(f32::INFINITY, text_size), 1.0);

        // Scaled line height matches unscaled at 1.0 and never exceeds unscaled below 1.0.
        assert_eq!(
            display.line_height_scaled(1.3, 1.0),
            display.line_height(1.3)
        );
        assert!(display.line_height_scaled(1.3, DISPLAY_MIN_SCALE) <= display.line_height(1.3));
    }
}

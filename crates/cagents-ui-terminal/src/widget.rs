mod accessibility;
#[cfg(test)]
mod accessibility_tests;
mod held_keys;
#[cfg(test)]
mod key_repeat_tests;
mod link_destination;
mod links;
mod preview;
pub use accessibility::ReviewInputBarrier;
pub use preview::SnapshotPreview;

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    marker::PhantomData,
    ops::Range,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use cosmic::iced::advanced::Renderer as _;
use cosmic::iced::advanced::graphics::text::{self as graphics_text, cosmic_text, font_system};
use cosmic::iced::advanced::text::{Blink, Paragraph as _};
use cosmic::{
    Element, Renderer, Theme,
    iced::{
        Border, Color, Event, Font, Length, Pixels, Point, Rectangle, Shadow, Size,
        advanced::{
            InputMethod, Layout, Shell, Widget,
            clipboard::{self, Clipboard},
            input_method, layout, mouse, renderer, text,
            widget::{Id, Operation, Tree, operation, tree},
        },
        keyboard,
        mouse::{Button as IcedMouseButton, ScrollDelta},
        widget::scrollable,
        window,
    },
};

use cagents::terminal::{
    CellSnapshot, CursorShape, KeyAction, KeyInput, KeyModifiers, KeypadKey, ModifierKey,
    MouseAction, MouseButton, MouseInput, PasteOrigin, RenderSnapshot, Rgb, RowSnapshot,
    ScrollSnapshot, SearchMatch, TerminalKey, TerminalSendError, TerminalSize, Underline,
};
use cagents_terminal_client::TerminalSurface;

use cagents::{
    layout_metrics::{SCROLLBAR_GUTTER, SCROLLBAR_MARGIN, SCROLLBAR_THUMB_WIDTH},
    settings::{LinkOpenGesture, TerminalCursorStyle},
};

const DEFAULT_PADDING: f32 = 8.0;

/// How long the cursor stays lit, and then dark, while it blinks. 530ms is
/// what xterm and Ghostty both default to.
const BLINK_PHASE: Duration = Duration::from_millis(530);

/// The terminal cursor's blink when the desktop states none, which rests lit
/// once the cursor has held still for the shared text-cursor timeout, as
/// VTE's does. A desktop blink replaces it, as it does VTE's.
const BLINK: Blink = Blink::new(BLINK_PHASE);

/// The blink a terminal cursor follows, or `None` when it holds steady: its
/// program asked for a steady cursor, or the desktop turned blinking off, which
/// holds even a cursor whose program asked for a blink.
fn cursor_blink(program_blinks: bool, desktop: Option<Blink>) -> Option<Blink> {
    let blink = desktop.unwrap_or(BLINK);
    (program_blinks && blink.blinks()).then_some(blink)
}

/// How long a terminal's grid must hold still before its PTY follows it.
///
/// Every PTY resize is a SIGWINCH, and a full-screen program answers each one
/// by repainting at the new size: Codex reflows its whole transcript. A card
/// animating to a new width crosses a column boundary on nearly every frame,
/// so following each frame would make the program repaint a dozen times for
/// one gesture. Until the grid settles the widget keeps drawing the frame it
/// has, clipped or padded to its bounds. Kitty debounces resizes by the same
/// interval.
const RESIZE_SETTLE: Duration = Duration::from_millis(100);

/// Opacity multiplier for the cursor of a terminal that does not hold the
/// keyboard, so that exactly one card on screen reads as the place typing
/// lands.
const UNFOCUSED_CURSOR_ALPHA: f32 = 0.45;

/// Opacity of the selection wash. The cell keeps its own background and
/// foreground underneath, so the accent has to say "selected" without making
/// the text it covers any harder to read than the text beside it.
const SELECTION_ALPHA: f32 = 0.35;

/// Rows the viewport moves for one notch of a discrete wheel by default.
///
/// A wheel reports notches rather than distance, so the scroll size gives each
/// notch a predictable number of terminal rows. The scroll-speed multiplier
/// also scales high-resolution wheel and trackpad input.
const DEFAULT_ROWS_PER_WHEEL_NOTCH: isize = 2;

/// Text metrics for one terminal grid at one scale factor.
///
/// The grid pitch is snapped to whole physical pixels so that backgrounds, the
/// cursor and mouse hit-testing all land on device pixels. A face's own advance
/// is fractional and need not match that pitch, so `faces` carries, per face,
/// the font size at which its advance comes closest to it. Drawing a face at
/// that size is what makes a whole run of cells land on the grid: see
/// [`shape_segment`].
#[derive(Clone, Copy, Debug, PartialEq)]
struct CellMetrics {
    pub width: f32,
    pub height: f32,
    faces: [f32; FACE_COUNT],
    /// The family these advances were measured from, carried so that shaping
    /// cannot draw with a family the grid pitch was not measured for.
    family: &'static str,
}

/// The two style bits that select a font face.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Face {
    bold: bool,
    italic: bool,
}

impl Face {
    const PLAIN: Self = Self {
        bold: false,
        italic: false,
    };

    const fn index(self) -> usize {
        (self.bold as usize) | ((self.italic as usize) << 1)
    }

    const fn from_index(index: usize) -> Self {
        Self {
            bold: index & 1 != 0,
            italic: index & 2 != 0,
        }
    }
}

const FACE_COUNT: usize = 4;

/// Cell height as a multiple of the font size. Terminals pick a fixed ratio
/// rather than the font's own line height so that a font fallback for one row
/// cannot change the grid pitch. 1.286 keeps the historical 18px box at 14pt.
const LINE_HEIGHT_RATIO: f32 = 1.286;

pub const DEFAULT_FONT_SIZE: f32 = 14.0;

/// One glyph repeated, so that the per-glyph advance is the measured width
/// divided by the sample length. That averages away the sub-pixel rounding a
/// single glyph's bounds would carry.
const ADVANCE_SAMPLE: &str = "MMMMMMMMMMMMMMMM";

/// Samples whose per-glyph advance must match [`ADVANCE_SAMPLE`]'s for a face
/// to count as fixed-pitch: the narrowest ASCII letter and the blank, the two
/// glyphs a proportional face draws far narrower than `M`. Both are the same
/// length as `ADVANCE_SAMPLE`, so all three measurements carry the same
/// rounding.
///
/// The blank sample is bracketed by `M` rather than blank throughout so that a
/// text stack which trimmed trailing whitespace could not report it as zero
/// wide and condemn every family. Bracketing only dilutes a difference by
/// 14/16, which stays far above [`PITCH_TOLERANCE`].
const PITCH_SAMPLES: [&str; 2] = ["iiiiiiiiiiiiiiii", "M              M"];

/// How far a [`PITCH_SAMPLES`] advance may sit from `ADVANCE_SAMPLE`'s before
/// the face counts as proportional, as a fraction of the latter.
///
/// A fixed-pitch face makes the two equal - every installed monospace face
/// measures bit-identically - so the entire budget is measurement noise, and
/// the only noise on this path is a paragraph width `advance` then divides by
/// the sample length. 2% of the pitch is well clear of that at any legible
/// size and an order of magnitude below the roughly threefold `M`-to-`i`
/// spread a proportional face shows.
const PITCH_TOLERANCE: f32 = 0.02;

/// The floor under [`PITCH_TOLERANCE`]: half a pixel of paragraph width spread
/// over the sample's glyphs, the most rounding a measurement can carry.
const PITCH_TOLERANCE_FLOOR: f32 = 0.5 / ADVANCE_SAMPLE.len() as f32;

impl CellMetrics {
    /// Returns the metrics for `font_size` and `family` at `scale_factor`,
    /// measuring at most once per distinct triple for the lifetime of the
    /// process.
    ///
    /// Measuring is a shaping call and the installed faces cannot change at
    /// runtime, so the result is a pure function of its inputs. Memoising it
    /// lets `layout` and `draw` run per frame without paying for text layout.
    ///
    /// An empty `family` selects the system monospace default.
    pub fn resolve(font_size: f32, scale_factor: f32, family: &str) -> Self {
        /// Keyed by the font size and scale factor in their raw bit patterns,
        /// which are exact for the equality this cache needs, and the family
        /// name interned for the lifetime of the process.
        type MeasuredMetrics = Mutex<HashMap<(u32, u32, &'static str), CellMetrics>>;
        static MEASURED: LazyLock<MeasuredMetrics> = LazyLock::new(|| Mutex::new(HashMap::new()));

        let font_size = if font_size.is_finite() {
            font_size.clamp(1.0, 400.0)
        } else {
            DEFAULT_FONT_SIZE
        };
        let scale_factor = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
        let family = intern_family(family);
        let key = (font_size.to_bits(), scale_factor.to_bits(), family);
        let mut measured = MEASURED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *measured
            .entry(key)
            .or_insert_with(|| Self::measure(font_size, scale_factor, family))
    }

    fn measure(font_size: f32, scale_factor: f32, family: &'static str) -> Self {
        // Every face is measured up front: one face that is not fixed-pitch
        // disqualifies the whole family, and the same measurement then sets
        // that face's drawing size.
        let bases: [Option<f32>; FACE_COUNT] = std::array::from_fn(|index| {
            advance(ADVANCE_SAMPLE, font_size, family, Face::from_index(index))
        });

        // A family that is not fixed-pitch cannot hold the grid at all, so the
        // system monospace default is the only thing left to draw with. It is
        // never checked itself, which also bounds this recursion at one step.
        if !family.is_empty()
            && !bases.iter().enumerate().all(|(index, base)| {
                base.is_none_or(|base| {
                    is_fixed_pitch(font_size, family, Face::from_index(index), base)
                })
            })
        {
            return Self::measure(font_size, scale_factor, "");
        }

        let base = bases[Face::PLAIN.index()].unwrap_or((font_size * 0.6).max(1.0));
        let width = (base * scale_factor).round().max(1.0) / scale_factor;
        let height = (font_size * LINE_HEIGHT_RATIO * scale_factor)
            .round()
            .max(1.0)
            / scale_factor;

        let faces = std::array::from_fn(|index| {
            // Scaling the size by pitch/advance makes this face advance by
            // exactly one cell, provided its advance is linear in the size -
            // the normal case for a monospace face. A face whose advance cannot
            // be measured keeps the requested size.
            let Some(face_base) = bases[index] else {
                return font_size;
            };
            (font_size * width / face_base).clamp(1.0, 400.0)
        });

        Self {
            width,
            height,
            faces,
            family,
        }
    }

    /// The font size at which `key` advances by exactly one cell.
    fn face_size(&self, key: Face) -> f32 {
        self.faces[key.index()]
    }
}

/// The shaped horizontal advance of one cell of `sample`, or `None` when no
/// face resolved and the measurement cannot be trusted.
fn advance(sample: &str, font_size: f32, family: &'static str, key: Face) -> Option<f32> {
    let measured = measured_advance(sample, font_size, family, key);
    (measured.is_finite() && measured >= 1.0).then_some(measured)
}

/// The mean advance of `sample`'s glyphs, whatever it measures.
fn measured_advance(sample: &str, font_size: f32, family: &'static str, key: Face) -> f32 {
    let paragraph = <Renderer as text::Renderer>::Paragraph::with_text(text::Text {
        content: sample,
        bounds: Size::new(f32::INFINITY, f32::INFINITY),
        size: Pixels(font_size),
        line_height: text::LineHeight::Relative(1.0),
        font: font(family, key),
        align_x: text::Alignment::Left,
        align_y: cosmic::iced::alignment::Vertical::Top,
        shaping: text::Shaping::Basic,
        wrapping: text::Wrapping::None,
        ellipsize: text::Ellipsize::None,
    });
    paragraph.min_bounds().width / sample.len() as f32
}

/// Whether `key` in `family` advances the narrow ASCII glyphs by `base` too,
/// `base` being the advance the grid pitch is derived from.
///
/// [`CellMetrics::measure`] only makes `ADVANCE_SAMPLE`'s glyph advance exactly
/// one cell, but [`shape_segment`] draws a coalesced run of arbitrary narrow
/// ASCII as one buffer and needs *every* glyph in it to do so - a property only
/// a fixed-pitch face has. Nothing else establishes it: `fontdb` matches no
/// face for a name it does not know and cosmic-text then falls back to the
/// first face of its globally sorted match list, so a proportional family, a
/// mistyped monospace one, or a monospace one whose bold face is simply not
/// installed all still measure a finite advance. The grid would then shear
/// silently, glyphs drifting left of their columns while the backgrounds,
/// selection, decorations and cursor stayed on the pitch.
fn is_fixed_pitch(font_size: f32, family: &'static str, key: Face, base: f32) -> bool {
    let tolerance = (base * PITCH_TOLERANCE).max(PITCH_TOLERANCE_FLOOR);
    PITCH_SAMPLES.iter().all(|sample| {
        let measured = measured_advance(sample, font_size, family, key);
        // A measurement that is not finite is evidence of nothing, so the
        // family keeps the benefit of the doubt, exactly as it does when
        // `ADVANCE_SAMPLE` itself cannot be measured.
        !measured.is_finite() || (measured - base).abs() <= tolerance
    })
}

fn font(family: &'static str, key: Face) -> Font {
    Font {
        family: if family.is_empty() {
            Font::MONOSPACE.family
        } else {
            cosmic::iced::font::Family::Name(family)
        },
        weight: if key.bold {
            cosmic::iced::font::Weight::Bold
        } else {
            cosmic::iced::font::Weight::Normal
        },
        style: if key.italic {
            cosmic::iced::font::Style::Italic
        } else {
            cosmic::iced::font::Style::Normal
        },
        ..Font::MONOSPACE
    }
}

/// Interns a family name for the lifetime of the process, mapping an empty name
/// to the system monospace default.
///
/// iced names a family with a `&'static str`, but ours comes from a settings
/// file at runtime and `view` rebuilds the widget on every frame: leaking there
/// would leak per frame. Each distinct name is therefore leaked exactly once,
/// so repeated frames - and an edit back to a name already seen - allocate
/// nothing. The set of families a user types is bounded in practice.
pub fn monospace_font(family: &str) -> Font {
    font(
        intern_family(family),
        Face {
            bold: false,
            italic: false,
        },
    )
}

fn intern_family(family: &str) -> &'static str {
    static INTERNED: LazyLock<Mutex<HashSet<&'static str>>> =
        LazyLock::new(|| Mutex::new(HashSet::new()));

    let family = family.trim();
    if family.is_empty() {
        return "";
    }
    let mut interned = INTERNED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(&existing) = interned.get(family) {
        return existing;
    }
    let leaked: &'static str = String::from(family).leak();
    interned.insert(leaked);
    leaked
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct TerminalGeometry {
    content_bounds: Rectangle,
    grid_bounds: Rectangle,
    columns: u16,
    rows: u16,
    cell_width: f32,
    cell_height: f32,
    cell_width_px: u32,
    cell_height_px: u32,
    scale_factor: f32,
    metrics: CellMetrics,
}

impl TerminalGeometry {
    fn new(
        bounds: Rectangle,
        font_size: f32,
        scale_factor: f32,
        family: &str,
        line_height: f32,
        padding: f32,
    ) -> Self {
        Self::with_top_inset(
            bounds,
            font_size,
            scale_factor,
            family,
            line_height,
            padding,
            0.0,
        )
    }

    fn with_top_inset(
        bounds: Rectangle,
        font_size: f32,
        scale_factor: f32,
        family: &str,
        line_height: f32,
        padding: f32,
        top_inset: f32,
    ) -> Self {
        let scale_factor = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
        // `resolve` already snapped the pitch to whole physical pixels at this
        // scale, so these conversions are exact rather than a second rounding.
        let mut metrics = CellMetrics::resolve(font_size, scale_factor, family);
        // Line spacing does not change font advances, so reuse the measured
        // faces and only replace their line box. Shaping keys this height too.
        metrics.height = (font_size * line_height * scale_factor).round().max(1.0) / scale_factor;
        let cell_width_px = (metrics.width * scale_factor).round().max(1.0) as u32;
        let cell_height_px = (metrics.height * scale_factor).round().max(1.0) as u32;
        let cell_width = cell_width_px as f32 / scale_factor;
        let cell_height = cell_height_px as f32 / scale_factor;

        // Size the PTY from the card's stable logical extent. Snapping both
        // absolute edges would make the available physical width depend on
        // the card's fractional x/y position and reflow while panning.
        // Reserve the rail even when hidden: focusing or gaining history must
        // not resize the PTY, and no glyph or mouse cell may occupy this gutter.
        let top_padding = padding.max(top_inset);
        let content_width = (bounds.width - padding * 2.0 - SCROLLBAR_GUTTER).max(0.0);
        let content_height = (bounds.height - top_padding - padding).max(0.0);
        let columns = ((content_width * scale_factor / cell_width_px as f32).floor() as u16).max(1);
        let rows = ((content_height * scale_factor / cell_height_px as f32).floor() as u16).max(1);

        // Absolute snapping still gives drawing and input a pixel-aligned
        // origin and a conservative clip. The fixed-size grid may lose a
        // fractional edge pixel to this clip, but its PTY extent stays fixed.
        let left = ((bounds.x + padding) * scale_factor).ceil() / scale_factor;
        let top = ((bounds.y + top_padding) * scale_factor).ceil() / scale_factor;
        let right = ((bounds.x + bounds.width - padding - SCROLLBAR_GUTTER) * scale_factor).floor()
            / scale_factor;
        let bottom = ((bounds.y + bounds.height - padding) * scale_factor).floor() / scale_factor;
        let content_bounds = Rectangle {
            x: left,
            y: top,
            width: (right - left).max(0.0),
            height: (bottom - top).max(0.0),
        };
        let grid_bounds = Rectangle {
            x: content_bounds.x,
            y: content_bounds.y,
            width: f32::from(columns) * cell_width,
            height: f32::from(rows) * cell_height,
        };

        Self {
            content_bounds,
            grid_bounds,
            columns,
            rows,
            cell_width,
            cell_height,
            cell_width_px,
            cell_height_px,
            scale_factor,
            metrics,
        }
    }

    fn terminal_size(self) -> TerminalSize {
        TerminalSize {
            columns: self.columns,
            rows: self.rows,
            cell_width_px: self.cell_width_px,
            cell_height_px: self.cell_height_px,
        }
    }

    /// Rows the accessibility tree may expose: none while the widget is too
    /// short to show any grid, even though the PTY keeps at least one row.
    fn exposed_rows(self) -> u16 {
        if self.content_bounds.height > 0.0 {
            self.rows
        } else {
            0
        }
    }

    fn screen_width_px(self) -> u32 {
        u32::from(self.columns).saturating_mul(self.cell_width_px)
    }

    fn screen_height_px(self) -> u32 {
        u32::from(self.rows).saturating_mul(self.cell_height_px)
    }

    fn cursor_position(self, cursor: mouse::Cursor) -> Option<Point> {
        let visible_grid = self.grid_bounds.intersection(&self.content_bounds)?;
        cursor.position_in(visible_grid)
    }

    /// The point of the grid nearest to `position`, which is in this layout's
    /// coordinates and may lie outside: where a drag past an edge has got to.
    /// It stays a pixel short of the far edges, which are no cell's.
    fn nearest_position(self, position: Point) -> Point {
        let last = |pixels: u32| pixels.saturating_sub(1) as f32 / self.scale_factor;
        Point::new(
            (position.x - self.grid_bounds.x)
                .min(last(self.screen_width_px()))
                .max(0.0),
            (position.y - self.grid_bounds.y)
                .min(last(self.screen_height_px()))
                .max(0.0),
        )
    }

    /// The grid cell a pointer position - as returned by
    /// [`Self::cursor_position`] - falls in.
    ///
    /// Mouse motion is deduplicated on this: every reporting format but
    /// pixel-resolution SGR (mode 1016) encodes motion inside one cell
    /// identically, so only a cell crossing is worth a frame. A child using
    /// 1016 therefore sees cell-quantised motion, which is the trade that
    /// keeps a hover off the bounded command channel entirely.
    fn cell_at(self, position: Point) -> (u16, u16) {
        let column = (position.x / self.cell_width) as u32;
        let row = (position.y / self.cell_height) as u32;
        (
            column.min(u32::from(self.columns.saturating_sub(1))) as u16,
            row.min(u32::from(self.rows.saturating_sub(1))) as u16,
        )
    }

    /// [`Self::cell_at`], limited to a published grid of `columns` x `rows`.
    ///
    /// While a resize is pending the snapshot still has the old size, so a
    /// cell past its edge would name text that is not there - the draw path
    /// clips to the same bound.
    fn cell_within(self, position: Point, columns: u16, rows: u16) -> (u16, u16) {
        let (column, row) = self.cell_at(position);
        (
            column.min(columns.saturating_sub(1)),
            row.min(rows.saturating_sub(1)),
        )
    }

    /// The clipped rectangle covering `length` consecutive cells starting at
    /// `column`.
    ///
    /// The grid's left edge coincides with `content_bounds`, so this clip can
    /// only ever trim the right edge — never shift the origin — which is what
    /// lets a text run be positioned from `x` alone.
    fn run_bounds(self, column: u16, length: u16, row: u16) -> Option<Rectangle> {
        if length == 0 || column >= self.columns || row >= self.rows {
            return None;
        }
        let length = length.min(self.columns - column);
        Rectangle {
            x: self.grid_bounds.x + f32::from(column) * self.cell_width,
            y: self.grid_bounds.y + f32::from(row) * self.cell_height,
            width: f32::from(length) * self.cell_width,
            height: self.cell_height,
        }
        .intersection(&self.content_bounds)
    }

    fn cell_bounds(self, column: u16, row: u16) -> Option<Rectangle> {
        self.run_bounds(column, 1, row)
    }

    /// The draw position for a shaped buffer whose first cell is `cell_bounds`.
    ///
    /// A raw `cosmic_text` buffer is drawn from its top-left corner, and its
    /// line box is exactly one cell high, so the cell's own corner is the
    /// anchor. Ascenders stay inside the row rather than clipping above it.
    fn text_origin(self, cell_bounds: Rectangle) -> Point {
        Point::new(cell_bounds.x, cell_bounds.y)
    }
}

/// The scrollbar in the permanently reserved right-hand gutter, drawn and
/// shown as a `Scrollable`'s is.
#[derive(Clone, Copy, Debug)]
struct TerminalScrollbar {
    track: Rectangle,
    thumb: Rectangle,
    max_offset: u64,
}

impl TerminalScrollbar {
    /// The rail's geometry, whenever the viewport has history to move through.
    fn new(bounds: Rectangle, scroll: ScrollSnapshot) -> Option<Self> {
        if !scroll.scrollable() || bounds.height <= 0.0 || bounds.width <= 0.0 {
            return None;
        }
        let track = Rectangle {
            x: bounds.x + (bounds.width - SCROLLBAR_GUTTER).max(0.0),
            width: bounds.width.min(SCROLLBAR_GUTTER),
            ..bounds
        };
        let height = scrollable::scroller_length(
            track.height,
            (scroll.len as f64 / scroll.total as f64) as f32,
        );
        let max_offset = scroll.max_offset();
        let thumb = Rectangle {
            x: track.x + SCROLLBAR_MARGIN.min(track.width / 2.0),
            width: SCROLLBAR_THUMB_WIDTH.min((track.width - 2.0 * SCROLLBAR_MARGIN).max(0.0)),
            y: track.y
                + (track.height - height)
                    * (scroll.offset.min(max_offset) as f64 / max_offset as f64) as f32,
            height,
        };
        Some(Self {
            track,
            thumb,
            max_offset,
        })
    }

    /// Whether `point` is beside the thumb in its rail, where a press grabs it.
    fn over_thumb(self, point: Point) -> bool {
        self.track.contains(point)
            && (self.thumb.y..self.thumb.y + self.thumb.height).contains(&point.y)
    }

    fn row_at(self, pointer_y: f32, grab_offset: f32) -> u64 {
        let travel = self.track.height - self.thumb.height;
        if travel <= 0.0 {
            return 0;
        }
        let fraction = ((pointer_y - self.track.y - grab_offset) / travel).clamp(0.0, 1.0);
        (fraction as f64 * self.max_offset as f64).round() as u64
    }

    /// The viewport move for a thumb dragged to `pointer_y`. Its end of
    /// travel follows output, rather than naming the bottom row this frame
    /// shows, which output may already have scrolled past.
    fn scroll_at(self, pointer_y: f32, grab_offset: f32) -> ViewportScroll {
        match self.row_at(pointer_y, grab_offset) {
            row if row >= self.max_offset => ViewportScroll::Bottom,
            row => ViewportScroll::Row(row),
        }
    }
}

/// One cell in scrollback coordinates: an absolute row of the child's history,
/// counting those it has dropped, and a grid column.
///
/// The viewport moves under a selection - a drag past the edge scrolls it, and
/// so does the child's own output - so a viewport row would silently come to
/// name different text. Ordering is reading order, which is what lets a drag
/// be normalized by comparing its two ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct SelectionCell {
    row: u64,
    column: u16,
}

/// What a press selects, and what a drag after it keeps snapping to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SelectionMode {
    Character,
    Word,
    Line,
}

impl SelectionMode {
    /// What the pointer takes at `cell`.
    fn takes(self, cell: SelectionCell, grid: SelectionGrid<'_>) -> SelectionSpan {
        match self {
            Self::Character => (cell, cell),
            Self::Word => grid.word_bounds(cell),
            Self::Line => (
                SelectionCell {
                    row: grid.line_start(cell.row),
                    column: 0,
                },
                SelectionCell {
                    row: grid.line_end(cell.row),
                    column: grid.columns.saturating_sub(1),
                },
            ),
        }
    }
}

/// Cells from the first to the last, inclusive, in reading order.
type SelectionSpan = (SelectionCell, SelectionCell);

/// Each end is the cell, word or line the pointer took there, found while its
/// rows were in view: a drag past an edge scrolls the first out of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Selection {
    anchor: SelectionSpan,
    head: SelectionSpan,
    mode: SelectionMode,
}

impl Selection {
    fn new(cell: SelectionCell, mode: SelectionMode, grid: SelectionGrid<'_>) -> Self {
        let taken = mode.takes(cell, grid);
        Self {
            anchor: taken,
            head: taken,
            mode,
        }
    }

    fn extended_to(self, cell: SelectionCell, grid: SelectionGrid<'_>) -> Self {
        Self {
            head: self.mode.takes(cell, grid),
            ..self
        }
    }

    /// Whether it is one cell, which is a click rather than a selection.
    fn is_click(self) -> bool {
        self.mode == SelectionMode::Character && self.anchor == self.head
    }

    /// What is left of the selection once the first `pruned` rows of the
    /// history are gone, or `None` when all of it is.
    fn among_kept(self, pruned: u64) -> Option<Self> {
        let first = SelectionCell {
            row: pruned,
            column: 0,
        };
        let kept = |(start, end): SelectionSpan| (start.max(first), end.max(first));
        (self.span().1.row >= pruned).then(|| Self {
            anchor: kept(self.anchor),
            head: kept(self.head),
            mode: self.mode,
        })
    }

    /// Everything the selection covers.
    fn span(self) -> SelectionSpan {
        (
            self.anchor.0.min(self.head.0),
            self.anchor.1.max(self.head.1),
        )
    }
}

/// The grid a selection resolves against: the snapshot's rows, and the
/// absolute row its first line holds.
#[derive(Clone, Copy)]
struct SelectionGrid<'a> {
    rows: &'a [Arc<RowSnapshot>],
    offset: u64,
    columns: u16,
}

impl<'a> SelectionGrid<'a> {
    /// The cells of an absolute row, when the snapshot holds that row.
    ///
    /// History the capture does not reach has no text here, which is the one
    /// place a selection stops resolving.
    fn cells(self, row: u64) -> Option<&'a [CellSnapshot]> {
        let index = usize::try_from(row.checked_sub(self.offset)?).ok()?;
        let cells = &self.rows.get(index)?.cells;
        Some(&cells[..cells.len().min(usize::from(self.columns))])
    }

    /// Whether a row goes on in the next one, which the grid's width broke it
    /// into.
    fn wrapped(self, row: u64) -> bool {
        row.checked_sub(self.offset)
            .and_then(|index| usize::try_from(index).ok())
            .and_then(|index| self.rows.get(index))
            .is_some_and(|row| row.wrapped)
    }

    /// Whether a cell is the one [`blank_before_wide`] tells of.
    fn blank_before_wide(self, row: u64, column: usize) -> bool {
        row.checked_sub(self.offset)
            .and_then(|index| usize::try_from(index).ok())
            .is_some_and(|index| blank_before_wide(self.rows, index, column))
    }

    /// Last occupied display cell, including the tail of a wide grapheme.
    fn content_end(self, row: u64) -> Option<u16> {
        let cells = self.cells(row)?;
        if self.wrapped(row) {
            return u16::try_from(cells.len().checked_sub(1)?).ok();
        }
        let (column, cell) = cells
            .iter()
            .enumerate()
            .rfind(|(_, cell)| !cell.text.as_str().trim().is_empty())?;
        Some(
            (column + unicode_width::UnicodeWidthStr::width(cell.text.as_str()).max(1) - 1)
                .min(cells.len().saturating_sub(1)) as u16,
        )
    }

    fn cluster_start(self, cell: SelectionCell) -> u16 {
        let Some(cells) = self.cells(cell.row) else {
            return cell.column;
        };
        let Some((column, glyph)) = cells
            .iter()
            .enumerate()
            .take(usize::from(cell.column) + 1)
            .rfind(|(_, glyph)| !glyph.text.is_empty())
        else {
            return cell.column;
        };
        if column + unicode_width::UnicodeWidthStr::width(glyph.text.as_str())
            > usize::from(cell.column)
        {
            column as u16
        } else {
            cell.column
        }
    }

    /// Blank rows and padding beyond the last glyph are not selectable text.
    /// Indentation and spaces within a row's output remain valid anchors.
    fn selection_start(self, cell: SelectionCell) -> Option<SelectionCell> {
        // Keep the pointed cell as the gesture anchor. Snapping a wide tail
        // to its lead here would mistake a leftward drag across that glyph
        // for a click; drawing and copying expand clusters separately.
        (cell.column <= self.content_end(cell.row)?).then_some(cell)
    }

    /// The selected part of a row, excluding unused cells beyond its output.
    fn selected_columns(
        self,
        span: (SelectionCell, SelectionCell),
        row: u64,
    ) -> Option<(u16, u16)> {
        let (first, last) = selection_columns(span, row, self.columns)?;
        let first = self.cluster_start(SelectionCell { row, column: first });
        let end = self.content_end(row)?;
        let cluster = self.cluster_start(SelectionCell { row, column: last });
        let width = self
            .cells(row)?
            .get(usize::from(cluster))
            .map_or(1, |cell| {
                unicode_width::UnicodeWidthStr::width(cell.text.as_str()).max(1)
            }) as u16;
        let last = last.max(cluster.saturating_add(width - 1)).min(end);
        (first <= last).then_some((first, last))
    }

    /// Bound copied output to captured rows with selected text. Blank lines
    /// between them are preserved; unused rows above or below are not copied.
    fn text_span(
        self,
        span: (SelectionCell, SelectionCell),
    ) -> Option<(SelectionCell, SelectionCell)> {
        let mut first = None;
        let mut last = None;
        for index in 0..self.rows.len() {
            let row = self.offset.saturating_add(index as u64);
            if let Some((start, end)) = self.selected_columns(span, row) {
                first.get_or_insert(SelectionCell { row, column: start });
                last = Some(SelectionCell { row, column: end });
            }
        }
        Some((first?, last?))
    }

    /// The first captured row of the line `row` belongs to.
    fn line_start(self, mut row: u64) -> u64 {
        while let Some(above) = row.checked_sub(1).filter(|above| self.wrapped(*above)) {
            row = above;
        }
        row
    }

    /// The last captured row of the line `row` belongs to.
    fn line_end(self, mut row: u64) -> u64 {
        while self.wrapped(row) && self.cells(row + 1).is_some() {
            row += 1;
        }
        row
    }

    /// The cell before `cell` in the same line, across a soft wrap.
    fn cell_before(self, cell: SelectionCell) -> Option<SelectionCell> {
        if let Some(column) = cell.column.checked_sub(1) {
            return Some(SelectionCell { column, ..cell });
        }
        let row = cell.row.checked_sub(1).filter(|row| self.wrapped(*row))?;
        let column = u16::try_from(self.cells(row)?.len().checked_sub(1)?).ok()?;
        Some(SelectionCell { row, column })
    }

    /// The cell after `cell` in the same line, across a soft wrap.
    fn cell_after(self, cell: SelectionCell) -> Option<SelectionCell> {
        if usize::from(cell.column) + 1 < self.cells(cell.row)?.len() {
            return Some(SelectionCell {
                column: cell.column + 1,
                ..cell
            });
        }
        let row = cell.row + 1;
        (self.wrapped(cell.row) && self.cells(row).is_some_and(|cells| !cells.is_empty()))
            .then_some(SelectionCell { row, column: 0 })
    }

    fn class_at(self, cell: SelectionCell) -> Option<WordClass> {
        word_class(self.cells(cell.row)?.get(usize::from(cell.column))?)
    }

    /// The run of like cells around `cell`: the word under a double click, or
    /// the blanks between two words. A word the grid's width broke is one word.
    fn word_bounds(self, cell: SelectionCell) -> (SelectionCell, SelectionCell) {
        let Some(cells) = self.cells(cell.row).filter(|cells| !cells.is_empty()) else {
            return (cell, cell);
        };
        let cell = SelectionCell {
            column: cell.column.min((cells.len() - 1) as u16),
            ..cell
        };
        // A wide cluster's trailing cell carries no text of its own, so it
        // takes the class of the cluster it completes rather than ending the
        // run halfway through a glyph.
        let class = std::iter::successors(Some(cell), |cell| self.cell_before(*cell))
            .find_map(|cell| self.class_at(cell))
            .unwrap_or(WordClass::Symbol);
        let extends = |cell: &SelectionCell| {
            self.class_at(*cell)
                .is_none_or(|candidate| candidate == class)
        };
        let reach = |step: fn(Self, SelectionCell) -> Option<SelectionCell>| {
            std::iter::successors(Some(cell), |cell| step(self, *cell).filter(extends))
                .last()
                .unwrap_or(cell)
        };
        (reach(Self::cell_before), reach(Self::cell_after))
    }
}

/// Whether a cell is the last of a broken line's row, left blank because the
/// wide character that goes on in the next row needed two: nothing the program
/// printed, so neither a space to copy nor the end of a link.
fn blank_before_wide(rows: &[Arc<RowSnapshot>], row: usize, column: usize) -> bool {
    let wide = |cell: &CellSnapshot| unicode_width::UnicodeWidthStr::width(cell.text.as_str()) > 1;
    let Some(broken) = rows.get(row).filter(|row| row.wrapped) else {
        return false;
    };
    column + 1 == broken.cells.len()
        && broken.cells[column].text.is_empty()
        // That of a wide character's second half is blank too.
        && !(column > 0 && wide(&broken.cells[column - 1]))
        && rows
            .get(row + 1)
            .is_none_or(|next| next.cells.first().is_some_and(wide))
}

/// The punctuation a double click keeps inside one word. What a user reaches
/// for in an agent's terminal is a path, a flag, a package name or a
/// `file:line` reference, none of which survive a word rule that stops at
/// every symbol.
const WORD_PUNCTUATION: [char; 7] = ['_', '-', '.', '/', '+', '~', ':'];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WordClass {
    Word,
    Blank,
    Symbol,
}

/// A cell's word class, or `None` for a cell carrying no text of its own: the
/// trailing cell of a wide cluster, which [`segments`] skips for the same
/// reason.
fn word_class(cell: &CellSnapshot) -> Option<WordClass> {
    match cell.text.as_str().chars().next() {
        None => None,
        Some(character) if character.is_alphanumeric() || WORD_PUNCTUATION.contains(&character) => {
            Some(WordClass::Word)
        }
        Some(character) if character.is_whitespace() => Some(WordClass::Blank),
        Some(_) => Some(WordClass::Symbol),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectionRouting {
    Local,
    /// Preserve agent clicks, while ordinary drags select its output locally.
    ClickOrSelect,
    Application,
}

/// Keep motion in the same layout coordinates as the initial press. Containers
/// may translate the cursor while preserving the raw window-space event. A
/// scrollable that the pointer has left levitates the cursor it translates.
fn drag_position(cursor: mouse::Cursor, raw: Point) -> Point {
    cursor.land().position().unwrap_or(raw)
}

/// How often the view moves while a selection is dragged past its edge.
const EDGE_SCROLL_INTERVAL: Duration = Duration::from_millis(50);

/// The rows the view moves at a time while a selection is dragged to
/// `position`, relative to the grid: more the farther past the edge it is.
fn edge_scroll(position: Point, geometry: TerminalGeometry) -> isize {
    const MOST_ROWS: f32 = 10.0;
    let height = geometry.grid_bounds.height;
    let past = if position.y < 0.0 {
        position.y
    } else if position.y >= height {
        position.y - height
    } else {
        return 0;
    };
    let rows = (past.abs() / geometry.cell_height)
        .floor()
        .min(MOST_ROWS - 1.0) as isize
        + 1;
    if position.y < 0.0 { -rows } else { rows }
}

fn selection_routing(
    read_only: bool,
    mouse_tracking: bool,
    agent: bool,
    modifiers: KeyModifiers,
) -> SelectionRouting {
    let unmodified = !modifiers.control && !modifiers.alt && !modifiers.super_key;
    if read_only || modifiers.shift || (!mouse_tracking && unmodified) {
        SelectionRouting::Local
    } else if agent && unmodified {
        SelectionRouting::ClickOrSelect
    } else {
        SelectionRouting::Application
    }
}

/// The first and last column a selection covers on one absolute row, or `None`
/// when the row falls outside it.
///
/// A multi-row selection runs from its anchor column to the end of that row,
/// covers the rows between whole, and stops at its head column on the last.
fn selection_columns(
    (start, end): (SelectionCell, SelectionCell),
    row: u64,
    columns: u16,
) -> Option<(u16, u16)> {
    if row < start.row || row > end.row {
        return None;
    }
    let last = columns.checked_sub(1)?;
    let first = if row == start.row {
        start.column.min(last)
    } else {
        0
    };
    let final_column = if row == end.row {
        end.column.min(last)
    } else {
        last
    };
    (first <= final_column).then_some((first, final_column))
}

/// Renders a selection span to text.
///
/// Each row is trimmed at its right edge before the rows are joined: a grid
/// row is space-padded to its full width, and a copied command carrying sixty
/// trailing blanks is useless wherever it is pasted.
fn selection_text(grid: SelectionGrid<'_>, span: (SelectionCell, SelectionCell)) -> String {
    let Some(span) = grid.text_span(span) else {
        return String::new();
    };
    let mut text = String::new();
    for row in span.0.row..=span.1.row {
        if row > span.0.row && !grid.wrapped(row - 1) {
            text.push('\n');
        }
        let Some((first, last)) = grid.selected_columns(span, row) else {
            continue;
        };
        let Some(cells) = grid.cells(row) else {
            continue;
        };
        let line = text.len();
        let mut covered_until = usize::from(first);
        for (column, cell) in cells
            .iter()
            .enumerate()
            .take(usize::from(last) + 1)
            .skip(usize::from(first))
        {
            if !cell.text.is_empty() {
                text.push_str(cell.text.as_str());
                covered_until =
                    column + unicode_width::UnicodeWidthStr::width(cell.text.as_str()).max(1);
            } else if column >= covered_until && !grid.blank_before_wide(row, column) {
                // Cursor-addressed TUIs can leave untouched cells between
                // words. Those are spaces; only wide-grapheme tails, and the
                // cell one that didn't fit left behind, are omitted, otherwise
                // copying would join separate words.
                text.push(' ');
            }
        }
        if !grid.wrapped(row) {
            text.truncate(line + text[line..].trim_end().len());
        }
    }
    text
}

/// What the PTY should do about the grid size the latest layout produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SizeSync {
    /// The PTY already has this size.
    Current,
    /// The size has held still long enough: resize the PTY to it.
    Apply(TerminalSize),
    /// The size is still moving. Look again at this instant.
    Settle(Instant),
}

/// Holds PTY resizes back until the grid stops changing size.
#[derive(Debug, Default)]
struct PtySize {
    /// The size last sent to the PTY. `None` before the first resize.
    applied: Option<TerminalSize>,
    /// The newest size that differs from `applied`, and when layout first
    /// produced it. Any other size restarts the wait.
    pending: Option<(TerminalSize, Instant)>,
}

impl PtySize {
    /// `unsized_spawn` names a terminal that still has the size it was
    /// started with, laid out at a width its card will keep. Nobody chose the
    /// size it has, so giving it one is not a resize: waiting would only show
    /// its first prompt at the wrong width.
    fn observe(&mut self, size: TerminalSize, now: Instant, unsized_spawn: bool) -> SizeSync {
        if self.applied == Some(size) {
            self.pending = None;
            return SizeSync::Current;
        }
        if unsized_spawn {
            return SizeSync::Apply(size);
        }
        let since = match self.pending {
            Some((pending, since)) if pending == size => since,
            _ => {
                self.pending = Some((size, now));
                now
            }
        };
        let due = since + RESIZE_SETTLE;
        if now >= due {
            SizeSync::Apply(size)
        } else {
            SizeSync::Settle(due)
        }
    }

    fn applied(&mut self, size: TerminalSize) {
        self.applied = Some(size);
        self.pending = None;
    }
}

#[derive(Default)]
struct WidgetState {
    a11y: RefCell<accessibility::State>,
    links: RefCell<links::Cache>,
    link_hover_cell: Option<(u16, u16)>,
    link_hover_spans: Vec<(usize, u16, u16)>,
    observed_review_revision: Option<u64>,
    observed_review_identity: Option<cagents::model::TerminalId>,
    history_pruned: u64,
    history_end: u64,
    completed_read_only: bool,
    shortcut_keys: Vec<keyboard::key::Physical>,
    select_all_request: u64,
    selection_reset: u64,
    pty_size: PtySize,
    input_focused: bool,
    /// The focus last reported, `None` before the first report: the terminal
    /// may still hold what an earlier view of it said.
    focused: Option<bool>,
    focus_requested: bool,
    pending_paste: Option<PendingPaste>,
    /// The buttons whose presses went to the program, oldest first.
    held_buttons: Vec<MouseButton>,
    modifiers: KeyModifiers,
    last_cursor: Option<Point>,
    scrollbar_drag: Option<f32>,
    wheel_remainder: f32,
    /// The viewport move the frame being composed owes this terminal, folded
    /// across every wheel event, auto-scroll step, scrollbar sample and paging
    /// key since the last redraw. `None` while nothing is owed.
    owed_scroll: Option<ViewportScroll>,
    /// The grid cell the last reported motion landed in.
    last_motion_cell: Option<(u16, u16)>,
    /// When the current cursor-blink phase began, on the frame clock. `None`
    /// while nothing is blinking.
    blink_since: Option<Instant>,
    /// Whether the blinking cursor is currently in its dark phase. The default
    /// is lit, so a cursor that has never blinked is drawn.
    cursor_dark: bool,
    /// The cell the blink phase is anchored to.
    blink_anchor: Option<(u16, u16)>,
    /// When the cursor last moved, took a key or regained focus: the blink's
    /// timeout runs from here until the cursor rests lit. `None` while nothing
    /// blinks.
    blink_woke_at: Option<Instant>,
    /// Text being composed by the input method, held so the shell can paint it
    /// at the cursor until it is committed.
    preedit: Option<input_method::Preedit>,
    /// The active selection, in absolute scrollback coordinates. `None` means
    /// nothing is selected.
    selection: Option<Selection>,
    /// Whether the pointer is currently extending `selection`.
    selecting: bool,
    /// Where the last click landed, which Shift+click selects from when
    /// nothing is selected.
    click_anchor: Option<Selection>,
    /// The pointer, relative to the grid, while it drags a selection past the
    /// top or bottom edge, and when the view next moves that way.
    edge_drag: Option<(Point, Instant)>,
    /// An agent receives an ordinary click, but a drag belongs to local text
    /// selection. Defer its press until release so a selection never also
    /// moves the agent's cursor or activates a control.
    selection_click: Option<Point>,
    /// The previous left press, so that a second and third one in the same
    /// place count as a double and triple click.
    last_click: Option<mouse::Click>,
    /// Whether the last `Escape` press was spent clearing a selection, so that
    /// its release is withheld from the child too.
    escape_cleared: bool,
    /// Keys still down whose press this widget sent the child, which are the
    /// ones whose repeats are the child's too.
    child_keys: held_keys::HeldKeys,
    /// Ctrl+V presses held back for an image paste. Their owner sends one on
    /// as a whole keystroke when there is no image, so the release is
    /// swallowed here rather than reaching the child ahead of its press.
    image_keys: Vec<keyboard::key::Physical>,
    /// The screen the selection was made against, so that switching to or from
    /// the alternate screen drops it.
    alternate_screen: bool,
    /// Shaped text, reused across frames. Mutated through `&self` because
    /// `draw` is the only place that knows which rows are actually visible.
    shaped: RefCell<ShapeCache>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PasteTarget {
    terminal: cagents::model::TerminalId,
    execution: Option<[u8; 16]>,
}

struct PendingPaste {
    target: PasteTarget,
    reads: clipboard::PendingText,
}

/// A clipboard gesture and the place it holds in the terminal's input.
#[derive(Clone, Debug)]
pub enum ClipboardPaste {
    Requested {
        input: cagents_terminal_client::PendingInput,
        key: Option<KeyInput>,
    },
    Interrupted,
}

impl operation::Focusable for WidgetState {
    fn is_focused(&self) -> bool {
        self.input_focused
    }

    fn focus(&mut self) {
        self.input_focused = true;
    }

    fn unfocus(&mut self) {
        self.input_focused = false;
        self.pending_paste = None;
    }
}

impl WidgetState {
    fn hold_button(&mut self, button: MouseButton) {
        // A press whose release never arrived is still listed.
        self.release_button(button);
        self.held_buttons.push(button);
    }

    fn release_button(&mut self, button: MouseButton) {
        self.held_buttons.retain(|held| *held != button);
    }

    fn begin_selection(
        &mut self,
        grid: SelectionGrid<'_>,
        cell: SelectionCell,
        position: Point,
        defer_click: bool,
    ) {
        let click = mouse::Click::new(position, IcedMouseButton::Left, self.last_click);
        self.selection = grid.selection_start(cell).map(|cell| {
            Selection::new(
                cell,
                match click.kind() {
                    mouse::click::Kind::Single => SelectionMode::Character,
                    mouse::click::Kind::Double => SelectionMode::Word,
                    mouse::click::Kind::Triple => SelectionMode::Line,
                },
                grid,
            )
        });
        self.selection_click =
            (defer_click && click.kind() == mouse::click::Kind::Single).then_some(position);
        self.last_click = self.selection.is_some().then_some(click);
        self.selecting = self.selection.is_some() || self.selection_click.is_some();
        self.click_anchor = self.selection;
        self.edge_drag = None;
    }

    /// Moves the end of the selection, or of one from the last click, to a
    /// Shift+click. A second click in the same place selects a word instead.
    fn extend_to_click(
        &mut self,
        grid: SelectionGrid<'_>,
        cell: SelectionCell,
        position: Point,
    ) -> bool {
        let click = mouse::Click::new(position, IcedMouseButton::Left, self.last_click);
        let Some(from) = self.selection.or(self.click_anchor) else {
            return false;
        };
        if click.kind() != mouse::click::Kind::Single {
            return false;
        }
        self.selection = Some(from.extended_to(cell, grid));
        self.selection_click = None;
        self.last_click = Some(click);
        self.selecting = true;
        self.edge_drag = None;
        true
    }

    /// Drops the selection and any gesture still making one.
    fn clear_selection(&mut self) {
        self.selection = None;
        self.selecting = false;
        self.selection_click = None;
        self.click_anchor = None;
        self.edge_drag = None;
    }

    fn extend_selection(&mut self, grid: SelectionGrid<'_>, cell: SelectionCell) {
        self.selection_click = None;
        if let Some(selection) = &mut self.selection {
            *selection = selection.extended_to(cell, grid);
        }
    }

    /// Restarts the blink lit, as typing does even when the cursor stays
    /// where it was. Returns whether a frame is needed to show it: the cursor
    /// had come to rest, or was in its dark phase.
    fn restart_blink(&mut self) -> bool {
        let resting = self.blink_woke_at.is_some() && self.blink_since.is_none();
        let needs_frame = resting || self.cursor_dark;
        self.blink_woke_at = None;
        self.blink_since = None;
        self.cursor_dark = false;
        needs_frame
    }

    /// Advances the cursor-blink phase to the frame instant `now` and returns
    /// the instant the cursor next changes, or `None` once it rests lit.
    ///
    /// The phase is driven from the frame clock and one scheduled redraw per
    /// phase rather than a frame subscription, so a terminal sitting at an idle
    /// prompt wakes the compositor twice a second instead of sixty times - and
    /// an unfocused or steady-cursor terminal, which never calls this, wakes it
    /// not at all.
    fn advance_blink(
        &mut self,
        now: Instant,
        anchor: Option<(u16, u16)>,
        blink: Blink,
    ) -> Option<Instant> {
        // Only the cursor moving or the blink starting afresh restarts the
        // timeout; a frame drawn for something else must not wake a cursor
        // that has come to rest. The rest follows the timeout given now, so
        // a desktop that changes it takes effect without waiting for input.
        let woke_at = match self.blink_woke_at {
            Some(woke_at) if self.blink_anchor == anchor => woke_at,
            _ => *self.blink_woke_at.insert(now),
        };
        let rests_at = woke_at + blink.timeout;
        if now >= rests_at {
            self.blink_since = None;
            self.blink_anchor = anchor;
            self.cursor_dark = false;
            return None;
        }
        // Frames stop entirely while a terminal is unfocused or occluded, so a
        // resumed cycle - or a cursor that just moved under the user's typing -
        // restarts lit rather than folding an unbounded number of phases.
        let since = match self.blink_since {
            Some(since)
                if self.blink_anchor == anchor
                    && now.saturating_duration_since(since) < blink.interval * 2 =>
            {
                since
            }
            _ => {
                self.blink_anchor = anchor;
                self.cursor_dark = false;
                self.blink_since = Some(now);
                now
            }
        };
        let next = if now.saturating_duration_since(since) >= blink.interval {
            self.cursor_dark = !self.cursor_dark;
            self.blink_since = Some(since + blink.interval);
            since + blink.interval * 2
        } else {
            since + blink.interval
        };
        Some(next.min(rests_at))
    }

    /// Holds the cursor lit with nothing to animate, so the next blink starts
    /// lit and no further frames are asked for.
    fn hold_blink(&mut self, anchor: Option<(u16, u16)>) {
        self.blink_since = None;
        self.blink_anchor = anchor;
        self.blink_woke_at = None;
        self.cursor_dark = false;
    }

    /// Converts one wheel event's `travel` into the work it implies, carrying
    /// the sub-unit remainder so that a high-resolution trackpad keeps moving
    /// continuously instead of in whole-notch jumps.
    ///
    /// The configured speed scales viewport and alternate-screen movement.
    /// Mouse-reporting applications remain unscaled because they count
    /// detents themselves.
    ///
    /// Terminal input is never folded, because a child counts what it
    /// receives, so the two input cases return a count for the caller to send
    /// one by one. A viewport move has no such observer and is returned for
    /// folding.
    fn wheel_effect(
        &mut self,
        travel: WheelTravel,
        scroll: ScrollSnapshot,
        scroll_size: isize,
        scroll_speed: f32,
    ) -> WheelEffect {
        let speed = if scroll_speed.is_finite() {
            scroll_speed.max(0.25)
        } else {
            1.0
        };
        let reporting = scroll.mouse_tracking && !self.modifiers.shift;
        let units = match travel {
            WheelTravel::Notches(notches) if !reporting => notches * scroll_size as f32 * speed,
            WheelTravel::Rows(rows) if !reporting => rows * speed,
            WheelTravel::Notches(units) | WheelTravel::Rows(units) => units,
        };
        self.wheel_remainder -= units;
        let delta = (self.wheel_remainder.trunc() as isize).clamp(-128, 128);
        self.wheel_remainder -= delta as f32;
        if delta == 0 {
            return WheelEffect::Idle;
        }
        let rows = delta;
        if self.modifiers.shift {
            return WheelEffect::Viewport(rows);
        }
        let up = delta < 0;
        if scroll.mouse_tracking {
            WheelEffect::Report {
                button: if up {
                    MouseButton::WheelUp
                } else {
                    MouseButton::WheelDown
                },
                notches: delta.unsigned_abs() as u32,
            }
        } else if scroll.alternate_screen {
            WheelEffect::Keys {
                key: if up {
                    TerminalKey::ArrowUp
                } else {
                    TerminalKey::ArrowDown
                },
                presses: rows.unsigned_abs() as u32,
            }
        } else {
            WheelEffect::Viewport(rows)
        }
    }

    /// Folds `next` into the viewport move this frame already owes, returning
    /// an earlier move that cannot be folded into it and so has to be sent
    /// first.
    ///
    /// Deltas add. A newer absolute destination discards everything before it,
    /// since nothing in between was ever presented. A delta after another kind
    /// of move cannot be folded at all, because only the terminal knows which
    /// row that move ends at, so the pair is sent in order rather than guessed
    /// at.
    fn owe_scroll(&mut self, next: ViewportScroll) -> Option<ViewportScroll> {
        match (self.owed_scroll, next) {
            (Some(ViewportScroll::Lines(owed)), ViewportScroll::Lines(delta)) => {
                self.owed_scroll = Some(ViewportScroll::Lines(owed.saturating_add(delta)));
                None
            }
            (Some(ViewportScroll::Prompts(owed)), ViewportScroll::Prompts(delta)) => {
                self.owed_scroll = Some(ViewportScroll::Prompts(owed.saturating_add(delta)));
                None
            }
            (owed, ViewportScroll::Lines(_) | ViewportScroll::Prompts(_)) => {
                self.owed_scroll = Some(next);
                owed
            }
            _ => {
                self.owed_scroll = Some(next);
                None
            }
        }
    }

    /// Takes the viewport move owed to the frame now being drawn, if any.
    fn take_owed_scroll(&mut self) -> Option<ViewportScroll> {
        self.owed_scroll.take()
    }
}

/// The inputs that invalidate every shaped buffer at once.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ShapeParams {
    font_size: u32,
    scale_factor: u32,
    cell_height: u32,
    family: &'static str,
    columns: u16,
    fonts: graphics_text::Version,
}

/// Whether `cell` contributes any glyph to [`shape_segment`]. Empty and
/// invisible cells are skipped by [`segments`].
fn cell_draws_glyph(cell: &CellSnapshot) -> bool {
    !cell.style.invisible && !cell.text.is_empty()
}

/// The prefix of `row` up to its last glyph-drawing cell within `column_limit`.
/// Trailing empty or invisible cells produce no segments.
fn glyph_cells(row: &RowSnapshot, column_limit: usize) -> &[CellSnapshot] {
    let cells = &row.cells[..row.cells.len().min(column_limit)];
    let end = cells
        .iter()
        .rposition(cell_draws_glyph)
        .map_or(0, |index| index + 1);
    &cells[..end]
}

fn glyph_cell_eq(a: &CellSnapshot, b: &CellSnapshot) -> bool {
    match (cell_draws_glyph(a), cell_draws_glyph(b)) {
        (false, false) => true,
        (true, true) => {
            a.text == b.text
                && a.foreground == b.foreground
                && a.style.bold == b.style.bold
                && a.style.italic == b.style.italic
                && a.style.faint == b.style.faint
        }
        _ => false,
    }
}

/// Whether two rows shape to identical glyph buffers within `column_limit`.
///
/// Attributes drawn as separate quads (`background`, `underline`,
/// `strikethrough`, `overline`, `blink`), `wrapped`, and `hyperlinks` do not
/// affect [`shape_segment`], so changing them does not require re-shaping.
fn glyph_row_eq(a: &RowSnapshot, b: &RowSnapshot, column_limit: usize) -> bool {
    let a = glyph_cells(a, column_limit);
    let b = glyph_cells(b, column_limit);
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(left, right)| glyph_cell_eq(left, right))
}

fn glyph_row_hash(row: &RowSnapshot, column_limit: usize) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET;
    let mix = |hash: &mut u64, value: u64| {
        *hash ^= value;
        *hash = hash.wrapping_mul(PRIME);
    };
    let cells = glyph_cells(row, column_limit);
    mix(&mut hash, cells.len() as u64);
    for cell in cells {
        if !cell_draws_glyph(cell) {
            mix(&mut hash, 0);
            continue;
        }
        let attrs = u64::from(cell.foreground.red)
            | (u64::from(cell.foreground.green) << 8)
            | (u64::from(cell.foreground.blue) << 16)
            | (u64::from(cell.style.bold) << 24)
            | (u64::from(cell.style.italic) << 25)
            | (u64::from(cell.style.faint) << 26)
            | (1u64 << 27);
        mix(&mut hash, attrs);
        let bytes = cell.text.as_str().as_bytes();
        mix(&mut hash, bytes.len() as u64);
        for &byte in bytes {
            mix(&mut hash, u64::from(byte));
        }
    }
    hash
}

/// One row's shaped segments, keyed by the row it was shaped from.
///
/// Pointer identity cheaply recognizes untouched rows. Glyph-content equality
/// also recognizes rows reconstructed by IPC, rows with only background or
/// decoration changes, and rows moved by alternate-screen/region scrolling.
#[derive(Default)]
struct ShapedRow {
    source: Option<Arc<RowSnapshot>>,
    hash: Option<u64>,
    segments: Vec<ShapedSegment>,
}

struct ShapedSegment {
    column: u16,
    /// Held here so the `Weak` handed to the renderer stays live for the frame.
    buffer: Arc<cosmic_text::Buffer>,
}

#[derive(Default)]
struct ShapeCache {
    params: Option<ShapeParams>,
    offset: u64,
    rows: Vec<ShapedRow>,
    /// Unmatched rows from the previous frame, indexed by glyph hash so rows
    /// that shifted without changing `scroll.offset` (alternate-screen TUIs,
    /// scroll regions, scrollback at cap) reuse their shaped buffers.
    spare: Vec<ShapedRow>,
    spare_heads: HashMap<u64, usize>,
    spare_next: Vec<usize>,
    /// Scratch reused while shaping, so a cache miss allocates nothing extra.
    content: String,
    spans: Vec<(Range<usize>, cosmic_text::Attrs<'static>)>,
    #[cfg(test)]
    shaped_rows_last_refresh: usize,
}

impl ShapeCache {
    /// Align buffers with the new viewport before checking their contents.
    /// Rotation only proposes reuse: equality below validates every candidate,
    /// including wrapped entries, output changes, and scrollback eviction.
    fn scroll_to(&mut self, offset: u64) {
        if !self.rows.is_empty() {
            let distance = offset.abs_diff(self.offset);
            if distance < self.rows.len() as u64 {
                if offset > self.offset {
                    self.rows.rotate_left(distance as usize);
                } else {
                    self.rows.rotate_right(distance as usize);
                }
            }
        }
        self.offset = offset;
    }

    /// Brings the cache up to date for the visible rows and returns nothing to
    /// draw for rows that shape to no glyphs.
    ///
    /// Rows the daemon left untouched keep their buffers, so a terminal that is
    /// not changing shapes nothing and never takes the font system lock. The
    /// lock is taken once for the whole frame, and only when something is
    /// actually stale.
    fn refresh(
        &mut self,
        geometry: &TerminalGeometry,
        font_size: f32,
        rows: &[Arc<RowSnapshot>],
        column_limit: usize,
    ) {
        #[cfg(test)]
        {
            self.shaped_rows_last_refresh = 0;
        }
        let params = ShapeParams {
            font_size: font_size.to_bits(),
            scale_factor: geometry.scale_factor.to_bits(),
            cell_height: geometry.metrics.height.to_bits(),
            family: geometry.metrics.family,
            columns: u16::try_from(column_limit).unwrap_or(u16::MAX),
            fonts: font_system()
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .version(),
        };
        if self.params != Some(params) {
            self.params = Some(params);
            self.rows.clear();
        }

        self.spare.clear();
        if self.rows.len() > rows.len() {
            for entry in self.rows.drain(rows.len()..) {
                if entry.source.is_some() {
                    self.spare.push(entry);
                }
            }
        }
        self.rows.resize_with(rows.len(), ShapedRow::default);

        let mut unmatched = 0usize;
        for (row, cached) in rows.iter().zip(self.rows.iter_mut()) {
            if cached
                .source
                .as_ref()
                .is_some_and(|source| Arc::ptr_eq(source, row))
            {
                continue;
            }
            if cached
                .source
                .as_ref()
                .is_some_and(|source| glyph_row_eq(source, row, column_limit))
            {
                // Keep the latest allocation so subsequent cursor/pointer
                // redraws take the Arc identity fast path again.
                cached.source = Some(Arc::clone(row));
                continue;
            }
            if cached.source.is_some() {
                self.spare.push(std::mem::take(cached));
            }
            unmatched += 1;
        }
        if unmatched == 0 {
            self.spare.clear();
            return;
        }

        if !self.spare.is_empty() {
            self.spare_heads.clear();
            self.spare_next.clear();
            self.spare_next.reserve(self.spare.len());
            for (index, entry) in self.spare.iter_mut().enumerate() {
                let source = entry
                    .source
                    .as_deref()
                    .expect("spare entries carry a previous row");
                let hash = *entry
                    .hash
                    .get_or_insert_with(|| glyph_row_hash(source, column_limit));
                let previous = self.spare_heads.insert(hash, index).unwrap_or(usize::MAX);
                self.spare_next.push(previous);
            }
            for (row, cached) in rows.iter().zip(self.rows.iter_mut()) {
                if cached.source.is_some() {
                    continue;
                }
                let hash = glyph_row_hash(row, column_limit);
                let mut cursor = self.spare_heads.get(&hash).copied().unwrap_or(usize::MAX);
                while cursor != usize::MAX {
                    let candidate = &mut self.spare[cursor];
                    if candidate
                        .source
                        .as_deref()
                        .is_some_and(|source| glyph_row_eq(source, row, column_limit))
                    {
                        cached.segments = std::mem::take(&mut candidate.segments);
                        cached.source = Some(Arc::clone(row));
                        cached.hash = Some(hash);
                        candidate.source = None;
                        unmatched -= 1;
                        break;
                    }
                    cursor = self.spare_next[cursor];
                }
            }
            self.spare.clear();
            self.spare_heads.clear();
            self.spare_next.clear();
        }
        if unmatched == 0 {
            return;
        }

        let mut font_system = font_system()
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let font_system = font_system.raw();
        for (row, cached) in rows.iter().zip(self.rows.iter_mut()) {
            if cached.source.is_some() {
                continue;
            }
            cached.segments.clear();
            let cells = &row.cells[..row.cells.len().min(column_limit)];
            for segment in segments(cells) {
                let range = usize::from(segment.start)..usize::from(segment.start + segment.len);
                let buffer = shape_segment(
                    font_system,
                    &geometry.metrics,
                    &cells[range],
                    &mut self.content,
                    &mut self.spans,
                    segment.single,
                );
                cached.segments.push(ShapedSegment {
                    column: segment.start,
                    buffer: Arc::new(buffer),
                });
            }
            cached.source = Some(Arc::clone(row));
            cached.hash = None;
            #[cfg(test)]
            {
                self.shaped_rows_last_refresh += 1;
            }
        }
    }
}

/// What the terminal widget was trying to send when a hosted command failed,
/// so notices can name the refused gesture instead of calling everything input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalWidgetCommand {
    Input,
    Paste,
    Scroll,
    Resize,
}

type ErrorMapper<Message> =
    dyn Fn(TerminalWidgetCommand, TerminalSendError) -> Message + Send + Sync + 'static;
type LinkMapper<Message> = dyn Fn(url::Url, LinkOpenGesture) -> Message + 'static;

#[cfg(test)]
fn printed_link_at(row: &RowSnapshot, column: u16) -> Option<url::Url> {
    terminal_link_at(
        &RenderSnapshot {
            lines: vec![Arc::new(row.clone())].into(),
            ..RenderSnapshot::empty()
        },
        0,
        column,
        std::path::Path::new("/"),
    )
}

#[cfg(test)]
fn terminal_link_at(
    snapshot: &RenderSnapshot,
    row: usize,
    column: u16,
    cwd: &std::path::Path,
) -> Option<url::Url> {
    links::at(snapshot, row, column, cwd).map(|link| link.url)
}

/// A lock-free iced view over a terminal surface's latest immutable snapshot.
///
/// Loads `ArcSwap` once per widget pass (`update`, `draw`, `a11y_nodes`,
/// `mouse_interaction`), holds only owned `'static` data so enclosing retained
/// panes stay live at 60 fps without rebuilding the widget, and sends bounded
/// commands back to the worker without ever borrowing or locking Ghostty state.
pub struct TerminalWidget<Message> {
    id: Option<Id>,
    accessible_name: String,
    review_input_barrier: ReviewInputBarrier,
    suppress_focus_reports: bool,
    review_active: bool,
    review_revision: u64,
    on_review: Option<Box<dyn Fn(bool) -> Message>>,
    terminal_identity: cagents::model::TerminalId,
    read_only: bool,
    handle: TerminalSurface,
    #[cfg(test)]
    snapshot_override: Option<Arc<RenderSnapshot>>,
    font_size: f32,
    font_family: &'static str,
    line_height: f32,
    padding: f32,
    top_inset: f32,
    scroll_size: isize,
    scroll_speed: f32,
    scroll_on_input: bool,
    cursor_style: TerminalCursorStyle,
    scale_factor: f32,
    model_focused: bool,
    on_focus: Option<Message>,
    on_read_only_submit: Option<Message>,
    on_shortcut: Option<Box<dyn Fn(keyboard::Event) -> Option<Message>>>,
    on_context: Option<Box<dyn Fn(Point, Option<SearchMatch>, Option<url::Url>) -> Message>>,
    on_copy: Option<Box<dyn Fn(SearchMatch) -> Message>>,
    on_select: Option<Box<dyn Fn(Option<SearchMatch>) -> Message>>,
    on_paste: Option<Box<dyn Fn(String) -> Message>>,
    on_clipboard_paste: Option<Box<dyn Fn(ClipboardPaste) -> Message>>,
    key_pastes_images: bool,
    on_command_error: Option<Arc<ErrorMapper<Message>>>,
    on_open_link: Option<Box<LinkMapper<Message>>>,
    working_directory: std::path::PathBuf,
    find_matches: Option<(Arc<[SearchMatch]>, usize)>,
    select_all_request: u64,
    selection_reset: u64,
    width_settled: bool,
    _message: PhantomData<fn() -> Message>,
}

impl<Message> std::fmt::Debug for TerminalWidget<Message> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TerminalWidget")
            .field("generation", &self.handle.frame().generation)
            .field("font_size", &self.font_size)
            .field("font_family", &self.font_family)
            .finish_non_exhaustive()
    }
}

impl<Message> TerminalWidget<Message> {
    pub fn new(handle: impl Into<TerminalSurface>) -> Self {
        let handle = handle.into();
        let terminal_identity = handle.terminal_id();
        Self {
            id: None,
            accessible_name: "Terminal".into(),
            review_input_barrier: ReviewInputBarrier::default(),
            suppress_focus_reports: false,
            review_active: false,
            review_revision: 0,
            on_review: None,
            terminal_identity,
            read_only: false,
            handle,
            #[cfg(test)]
            snapshot_override: None,
            font_size: DEFAULT_FONT_SIZE,
            font_family: "",
            line_height: LINE_HEIGHT_RATIO,
            padding: DEFAULT_PADDING,
            top_inset: 0.0,
            scroll_size: DEFAULT_ROWS_PER_WHEEL_NOTCH,
            scroll_speed: 1.0,
            scroll_on_input: true,
            cursor_style: TerminalCursorStyle::default(),
            scale_factor: 1.0,
            model_focused: false,
            on_focus: None,
            on_read_only_submit: None,
            on_shortcut: None,
            on_context: None,
            on_copy: None,
            on_select: None,
            on_paste: None,
            on_clipboard_paste: None,
            key_pastes_images: false,
            on_command_error: None,
            on_open_link: None,
            working_directory: std::path::PathBuf::from("/"),
            find_matches: None,
            select_all_request: 0,
            selection_reset: 0,
            width_settled: true,
            _message: PhantomData,
        }
    }

    fn current_snapshot(&self) -> Arc<RenderSnapshot> {
        #[cfg(test)]
        if let Some(snapshot) = &self.snapshot_override {
            return Arc::clone(snapshot);
        }
        self.handle.frame()
    }

    /// Names the input surface for focus handoffs from tabs and other panes.
    pub fn find_matches(mut self, matches: Option<(Arc<[SearchMatch]>, usize)>) -> Self {
        self.find_matches = matches;
        self
    }
    pub fn selection_reset(mut self, generation: u64) -> Self {
        self.selection_reset = generation;
        self
    }
    pub fn select_all_request(mut self, request: u64) -> Self {
        self.select_all_request = request;
        self
    }
    /// Whether the card is laid out at the width it will keep, rather than
    /// one a layout transition is still moving.
    pub fn width_settled(mut self, settled: bool) -> Self {
        self.width_settled = settled;
        self
    }
    pub fn on_context(
        mut self,
        callback: impl Fn(Point, Option<SearchMatch>, Option<url::Url>) -> Message + 'static,
    ) -> Self {
        self.on_context = Some(Box::new(callback));
        self
    }
    pub fn on_paste(mut self, callback: impl Fn(String) -> Message + 'static) -> Self {
        self.on_paste = Some(Box::new(callback));
        self
    }
    /// Lets the owner handle standard clipboard pastes. With `key`, Ctrl+V
    /// probes for a file or image in line editors that take bracketed pastes.
    /// Alternate-screen programs still handle their own Ctrl+V.
    pub fn on_clipboard_paste(
        mut self,
        key: bool,
        callback: impl Fn(ClipboardPaste) -> Message + 'static,
    ) -> Self {
        self.on_clipboard_paste = Some(Box::new(callback));
        self.key_pastes_images = key;
        self
    }
    pub fn on_copy(mut self, callback: impl Fn(SearchMatch) -> Message + 'static) -> Self {
        self.on_copy = Some(Box::new(callback));
        self
    }

    /// Told of each finished selection that has the primary selection: its range
    /// when it reaches past the rows in view, whose text only the terminal has,
    /// or `None` once this has written it.
    pub fn on_select(
        mut self,
        callback: impl Fn(Option<SearchMatch>) -> Message + 'static,
    ) -> Self {
        self.on_select = Some(Box::new(callback));
        self
    }

    /// Names the input surface for focus handoffs from tabs and other panes.
    pub fn review_boundary(
        mut self,
        barrier: ReviewInputBarrier,
        suppress_focus_reports: bool,
        review_active: bool,
        review_revision: u64,
        on_review: impl Fn(bool) -> Message + 'static,
    ) -> Self {
        self.review_input_barrier = barrier;
        self.suppress_focus_reports = suppress_focus_reports;
        self.review_active = review_active;
        self.review_revision = review_revision;
        self.on_review = Some(Box::new(on_review));
        self
    }
    fn reconcile_review(&self, state: &mut WidgetState) {
        if state.observed_review_identity != Some(self.terminal_identity) {
            if let Some(id) = &self.id {
                state.a11y.borrow_mut().bind(id, self.terminal_identity);
            }
            state.observed_review_identity = Some(self.terminal_identity);
            state.observed_review_revision = None;
        }
        if state.observed_review_revision != Some(self.review_revision) {
            let mounted = state.observed_review_revision.is_none();
            state.observed_review_revision = Some(self.review_revision);
            // A remounted surface must still block input under its live owner.
            // Later acknowledgments never resurrect a local exit.
            if mounted && self.review_active {
                state.a11y.borrow_mut().review = true;
            }
            // A native action takes effect before its parent callback is handled.
            // Repeated events and old views must not undo that local entry. Only
            // a newer authoritative cancellation clears it; acknowledgment never
            // re-enters review after a local exit.
            if !self.review_active {
                let mut a11y = state.a11y.borrow_mut();
                a11y.review = false;
                a11y.selection = None;
            }
        }
    }
    fn publish_review(&self, active: bool, shell: &mut Shell<'_, Message>) {
        if let Some(callback) = &self.on_review {
            shell.publish(callback(active));
        }
    }

    /// A bounded card-owned name; terminal output never enters its label.
    pub fn accessible_name(mut self, name: String) -> Self {
        self.accessible_name = name.chars().take(192).collect();
        self
    }

    pub fn id(mut self, id: Id) -> Self {
        self.id = Some(id);
        self
    }

    /// Retain the final grid and selection after a successful process exit.
    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Sets the terminal font size.
    ///
    /// The cell box is measured from the renderer's real advance for the
    /// configured family at this size, so the grid, the PTY's reported pixel
    /// size, and the drawn glyphs cannot disagree.
    pub fn font_size(mut self, font_size: f32) -> Self {
        self.font_size = if font_size.is_finite() {
            font_size.clamp(1.0, 400.0)
        } else {
            DEFAULT_FONT_SIZE
        };
        self
    }

    pub fn working_directory(mut self, path: std::path::PathBuf) -> Self {
        self.working_directory = path;
        self
    }

    /// Sets the font family the grid is measured and drawn with. An empty or
    /// whitespace-only name selects the system monospace default.
    ///
    /// A family whose glyph coverage the shell prompt needs - powerline
    /// separators, for one - has to be named here: the generic monospace family
    /// resolves to whatever the system prefers, which need not cover them.
    pub fn font_family(mut self, family: &str) -> Self {
        self.font_family = intern_family(family);
        self
    }

    /// Sets the cell line box as a multiple of the font size.
    pub fn line_height(mut self, line_height: f32) -> Self {
        self.line_height = if line_height.is_finite() {
            line_height.clamp(1.0, 2.0)
        } else {
            LINE_HEIGHT_RATIO
        };
        self
    }

    /// Sets the terminal inset in logical pixels, shared by drawing and input.
    pub fn padding(mut self, padding: f32) -> Self {
        self.padding = if padding.is_finite() {
            padding.clamp(0.0, 24.0)
        } else {
            DEFAULT_PADDING
        };
        self
    }

    /// Reserves extra logical-pixel clearance at the top of the terminal
    /// surface (for example below a floating corner control) while letting the
    /// terminal background fill the full bounds.
    pub fn top_inset(mut self, inset: f32) -> Self {
        self.top_inset = if inset.is_finite() {
            inset.clamp(0.0, 128.0)
        } else {
            0.0
        };
        self
    }

    fn geometry(&self, bounds: Rectangle) -> TerminalGeometry {
        TerminalGeometry::with_top_inset(
            bounds,
            self.font_size,
            self.scale_factor,
            self.font_family,
            self.line_height,
            self.padding,
            self.top_inset,
        )
    }

    /// Asks for the keyboard, once, for a press on an unfocused terminal.
    fn request_focus(&self, state: &mut WidgetState, shell: &mut Shell<'_, Message>)
    where
        Message: Clone,
    {
        if !self.model_focused
            && !state.focus_requested
            && let Some(message) = self.on_focus.clone()
        {
            state.focus_requested = true;
            shell.publish(message);
        }
    }

    fn scrollbar_bounds(&self, bounds: Rectangle) -> Rectangle {
        let inset = self.top_inset.min(bounds.height);
        Rectangle {
            y: bounds.y + inset,
            height: (bounds.height - inset).max(0.0),
            ..bounds
        }
    }
    /// Sets the number of rows moved by one mouse-wheel notch.
    ///
    /// The speed multiplier also scales high-resolution wheel/trackpad input.
    pub fn scroll_size(mut self, scroll_size: usize) -> Self {
        self.scroll_size = scroll_size
            .try_into()
            .unwrap_or(DEFAULT_ROWS_PER_WHEEL_NOTCH)
            .max(1);
        self
    }

    /// Sets the multiplier applied to wheel input.
    pub fn scroll_speed(mut self, scroll_speed: f32) -> Self {
        self.scroll_speed = if scroll_speed.is_finite() {
            scroll_speed.clamp(0.25, 4.0)
        } else {
            1.0
        };
        self
    }

    /// Whether typing brings a view scrolled into the history back to the
    /// prompt.
    pub fn scroll_on_input(mut self, scroll_on_input: bool) -> Self {
        self.scroll_on_input = scroll_on_input;
        self
    }

    /// Overrides the application's cursor shape without changing visibility.
    pub fn cursor_style(mut self, cursor_style: TerminalCursorStyle) -> Self {
        self.cursor_style = cursor_style;
        self
    }

    /// Sets the window's physical pixels per logical pixel. Grid sizing remains
    /// logical while PTY pixel metadata and mouse coordinates use physical
    /// pixels, including fractional-scale displays.
    pub fn scale_factor(mut self, scale_factor: f32) -> Self {
        self.scale_factor = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
        self
    }

    pub fn model_focused(mut self, focused: bool) -> Self {
        self.model_focused = focused;
        self
    }

    pub fn on_focus(mut self, message: Message) -> Self {
        self.on_focus = Some(message);
        self
    }

    /// The message a read-only terminal publishes when Enter is pressed in it,
    /// such as relaunching the process whose final screen it shows.
    pub fn on_read_only_submit(mut self, message: Option<Message>) -> Self {
        self.on_read_only_submit = message;
        self
    }

    pub fn on_shortcut(
        mut self,
        callback: impl Fn(keyboard::Event) -> Option<Message> + 'static,
    ) -> Self {
        self.on_shortcut = Some(Box::new(callback));
        self
    }

    /// Ctrl-click opens a printed web address, including in mouse-reporting TUIs.
    pub fn on_open_link(
        mut self,
        mapper: impl Fn(url::Url, LinkOpenGesture) -> Message + 'static,
    ) -> Self {
        self.on_open_link = Some(Box::new(mapper));
        self
    }

    pub fn on_command_error(
        mut self,
        mapper: impl Fn(TerminalWidgetCommand, TerminalSendError) -> Message + Send + Sync + 'static,
    ) -> Self {
        self.on_command_error = Some(Arc::new(mapper));
        self
    }

    fn publish_error(
        &self,
        command: TerminalWidgetCommand,
        error: TerminalSendError,
        shell: &mut Shell<'_, Message>,
    ) {
        if let Some(mapper) = &self.on_command_error {
            shell.publish(mapper(command, error));
        }
    }

    /// Defers a viewport move to the frame it asks for, folding it into
    /// whatever that frame already owes.
    ///
    /// A gesture on a 120 Hz trackpad or pointer produces several moves per
    /// displayed frame, and only the last of them is ever seen. Applying the
    /// rest would each cost a command, a viewport re-read, a snapshot
    /// publication, a serialized grid on a hosted terminal and a redraw that
    /// is overwritten before it reaches the screen.
    ///
    /// One case is observably different rather than merely cheaper: a gesture
    /// that reverses direction against a bound inside a single frame now keeps
    /// its net movement instead of sticking to the bound that the discarded
    /// intermediate positions would have clamped against. Since none of those
    /// positions was ever presented, the net result is the one the user asked
    /// for.
    fn defer_scroll(
        &self,
        state: &mut WidgetState,
        next: ViewportScroll,
        shell: &mut Shell<'_, Message>,
    ) {
        if let Some(superseded) = state.owe_scroll(next) {
            self.apply_scroll(superseded, shell);
        }
        // The flush rides the frame requested here, so nothing owed is
        // stranded by deferring it.
        shell.request_redraw();
    }

    /// Brings the view back to where typing lands, when it is scrolled up into
    /// the history. An alternate screen has no history to return from.
    fn return_to_prompt(
        &self,
        state: &mut WidgetState,
        scroll: ScrollSnapshot,
        shell: &mut Shell<'_, Message>,
    ) {
        let away = scroll.offset < scroll.max_offset() || state.owed_scroll.is_some();
        if scroll.scrollable() && away {
            self.defer_scroll(state, ViewportScroll::Bottom, shell);
        }
    }

    fn apply_scroll(&self, scroll: ViewportScroll, shell: &mut Shell<'_, Message>) {
        if let Err(error) = scroll.apply(&self.handle) {
            self.publish_error(TerminalWidgetCommand::Scroll, error, shell);
        }
    }

    fn synchronize_focus(&self, state: &mut WidgetState, shell: &mut Shell<'_, Message>) {
        if self.model_focused {
            state.focus_requested = false;
        }
        if self.read_only {
            state.preedit = None;
            return;
        }
        if accessibility::focus_report(
            state.focused,
            self.model_focused,
            self.suppress_focus_reports || state.a11y.borrow().review,
        )
        .is_none()
        {
            return;
        }
        match self.handle.focus(self.model_focused) {
            Ok(()) => {
                state.focused = Some(self.model_focused);
                if !self.model_focused {
                    state.held_buttons.clear();
                    state.scrollbar_drag = None;
                    // A composition belongs to whoever holds the keyboard, and
                    // the input method reopens on the next focus: keeping the
                    // old preedit would republish text the user abandoned.
                    state.preedit = None;
                    // A highlight in a card that no longer holds the keyboard
                    // would advertise a copy whose chord now lands elsewhere.
                    state.clear_selection();
                }
            }
            // Focus state stays unapplied on `Full` so the next frame retries
            // automatically; don't surface background sync backpressure as input.
            Err(TerminalSendError::Full) => {
                shell.request_redraw();
            }
            Err(error) if self.model_focused => {
                self.publish_error(TerminalWidgetCommand::Input, error, shell);
            }
            Err(_) => {}
        }
    }

    fn synchronize_size(
        &self,
        state: &mut WidgetState,
        geometry: TerminalGeometry,
        shell: &mut Shell<'_, Message>,
    ) {
        match state.pty_size.observe(
            geometry.terminal_size(),
            Instant::now(),
            self.width_settled && self.handle.is_unsized_spawn(),
        ) {
            SizeSync::Current => {}
            // No event may arrive once layout stops moving, so ask for the
            // frame that finishes the wait.
            SizeSync::Settle(due) => shell.request_redraw_at(due),
            SizeSync::Apply(size) => {
                // Reflow moves every cell the selection named, so keeping it
                // would leave it covering text the user never dragged over.
                // Before the first resize there is nothing to clear.
                if state.pty_size.applied.is_some() {
                    state.clear_selection();
                }
                match self.handle.resize(size) {
                    Ok(()) => state.pty_size.applied(size),
                    Err(TerminalSendError::Full) => {
                        // The size stays pending, so the next frame sends it
                        // again without another wait. Once layout is still,
                        // nothing else may ask for that frame.
                        shell.request_redraw();
                    }
                    Err(error) => {
                        if !self.read_only {
                            self.publish_error(TerminalWidgetCommand::Resize, error, shell);
                        }
                    }
                }
            }
        }
    }

    fn send_mouse(
        &self,
        state: &WidgetState,
        geometry: TerminalGeometry,
        position: Point,
        action: MouseAction,
        button: Option<MouseButton>,
        shell: &mut Shell<'_, Message>,
    ) -> bool {
        if self.read_only {
            return true;
        }
        let input = MouseInput {
            action,
            button,
            modifiers: state.modifiers,
            x: position.x * geometry.scale_factor,
            y: position.y * geometry.scale_factor,
            screen_width: geometry.screen_width_px(),
            screen_height: geometry.screen_height_px(),
            cell_width: geometry.cell_width_px,
            cell_height: geometry.cell_height_px,
            any_button_pressed: !state.held_buttons.is_empty(),
        };
        if let Err(error) = self.handle.mouse(input) {
            // Pointer motion fires continuously across cells; don't flood
            // notices when the terminal is momentarily busy.
            if matches!(action, MouseAction::Motion) && matches!(error, TerminalSendError::Full) {
                return false;
            }
            let command = if matches!(button, Some(MouseButton::WheelUp | MouseButton::WheelDown)) {
                TerminalWidgetCommand::Scroll
            } else {
                TerminalWidgetCommand::Input
            };
            self.publish_error(command, error, shell);
            return false;
        }
        true
    }

    /// Lets go of every button the program holds, where the pointer last was.
    fn release_held_buttons(
        &self,
        state: &mut WidgetState,
        geometry: TerminalGeometry,
        shell: &mut Shell<'_, Message>,
    ) {
        while let Some(button) = state.held_buttons.pop() {
            if let Some(position) = state.last_cursor {
                self.send_mouse(
                    state,
                    geometry,
                    position,
                    MouseAction::Release,
                    Some(button),
                    shell,
                );
            }
        }
    }

    /// The cell under a pointer position, within both the laid-out grid and
    /// the published one.
    fn cell_at(
        snapshot: &RenderSnapshot,
        geometry: TerminalGeometry,
        position: Point,
    ) -> (u16, u16) {
        geometry.cell_within(position, snapshot.columns, snapshot.rows)
    }

    /// The grid this frame's selection resolves against.
    fn selection_grid(snapshot: &RenderSnapshot) -> SelectionGrid<'_> {
        SelectionGrid {
            rows: &snapshot.lines,
            offset: snapshot.scroll.top(),
            columns: snapshot.columns,
        }
    }

    /// The absolute scrollback cell a viewport cell names, so that a selection
    /// keeps meaning the same text once the viewport moves under it.
    fn selection_cell(snapshot: &RenderSnapshot, (column, row): (u16, u16)) -> SelectionCell {
        SelectionCell {
            row: snapshot.scroll.top() + u64::from(row),
            column,
        }
    }

    /// The selected text, or `None` when nothing is selected and when a
    /// selection covers only blanks - neither is worth putting on a clipboard
    /// the user can no longer get their previous contents back from.
    fn selected_text(snapshot: &RenderSnapshot, state: &WidgetState) -> Option<String> {
        let selection = state.selection?;
        let grid = Self::selection_grid(snapshot);
        let text = selection_text(grid, selection.span());
        (!text.trim().is_empty()).then_some(text)
    }

    fn selected_range(state: &WidgetState) -> Option<SearchMatch> {
        let (start, end) = state.selection?.span();
        Some(SearchMatch {
            start_row: start.row,
            start_column: start.column,
            end_row: end.row,
            end_column: end.column.saturating_add(1),
        })
    }

    /// Whether some of a selection's rows are scrolled out of view.
    fn leaves_the_view(snapshot: &RenderSnapshot, range: SearchMatch) -> bool {
        let top = snapshot.scroll.top();
        range.start_row < top || range.end_row >= top + snapshot.lines.len() as u64
    }

    fn paste_target(&self) -> PasteTarget {
        PasteTarget {
            terminal: self.terminal_identity,
            execution: self.handle.execution_instance().map(|id| *id.as_bytes()),
        }
    }

    fn request_paste(
        &self,
        state: &mut WidgetState,
        clipboard: &dyn Clipboard,
        kind: clipboard::Kind,
    ) {
        if self.read_only {
            return;
        }
        let target = self.paste_target();
        let pending = state.pending_paste.get_or_insert_with(|| PendingPaste {
            target,
            reads: clipboard::PendingText::default(),
        });
        if pending.target != target {
            pending.target = target;
            pending.reads.clear();
        }
        tracing::debug!(target: "cagents::terminal_input", terminal_id = %self.terminal_identity,
            stage = "clipboard_read", origin = ?kind, outcome = "started");
        pending.reads.request(clipboard, kind);
    }

    /// Sends pasted text to the child. The terminal's owner encodes it, since
    /// only the owner knows whether the child is expecting a bracketed paste
    /// at the moment the text arrives.
    fn paste(&self, text: String, shell: &mut Shell<'_, Message>) {
        if self.read_only || text.is_empty() {
            tracing::debug!(target: "cagents::terminal_input", terminal_id = %self.handle.terminal_id(),
                stage = "widget_dispatch", bytes = text.len(),
                outcome = if self.read_only { "read_only" } else { "empty" });
            return;
        }
        if let Some(callback) = &self.on_paste {
            tracing::debug!(target: "cagents::terminal_input", terminal_id = %self.handle.terminal_id(),
                stage = "widget_dispatch", bytes = text.len(), outcome = "callback");
            shell.publish(callback(text));
            return;
        }
        tracing::debug!(target: "cagents::terminal_input", terminal_id = %self.handle.terminal_id(),
            stage = "widget_dispatch", bytes = text.len(), outcome = "hosted");
        if let Err(error) = self.handle.paste(text, PasteOrigin::Clipboard) {
            self.publish_error(TerminalWidgetCommand::Paste, error, shell);
        }
    }

    /// The composition target published to the shell while this terminal holds
    /// the keyboard: the cursor's own cell, or the nearest one along the
    /// bottom edge while that cell is scrolled out of view or not known.
    /// Composing stays possible either way, since the terminal takes the text.
    ///
    /// The preedit rides along rather than being drawn here. The shell paints
    /// it against this rectangle, which is exactly where the committed text
    /// will land, and the grid has no columns to lend text that the child has
    /// not accepted yet - a composed cluster's cell width is only known once
    /// it is committed and the child echoes it back.
    fn input_method<'state>(
        &self,
        snapshot: &RenderSnapshot,
        state: &'state WidgetState,
        geometry: TerminalGeometry,
    ) -> InputMethod<&'state str> {
        if self.read_only || !self.model_focused || state.a11y.borrow().review {
            return InputMethod::Disabled;
        }
        let (column, row) = snapshot
            .cursor
            .map_or((0, u16::MAX), |caret| (caret.column, caret.row));
        let Some(caret) = geometry.cell_bounds(
            column.min(geometry.columns.saturating_sub(1)),
            row.min(geometry.rows.saturating_sub(1)),
        ) else {
            return InputMethod::Disabled;
        };
        InputMethod::Enabled {
            cursor: caret,
            purpose: input_method::Purpose::Terminal,
            preedit: state.preedit.as_ref().map(input_method::Preedit::as_ref),
        }
    }
}

impl<Message: Clone> Widget<Message, Theme, Renderer> for TerminalWidget<Message> {
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        _cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        use iced_accessibility::{
            A11yNode, A11yTree,
            accesskit::{Action, Node, Rect, Role},
        };
        let snapshot = self.current_snapshot();
        if snapshot.detached {
            return A11yTree::default();
        }
        let Some(id) = &self.id else {
            return A11yTree::default();
        };
        let bounds = layout.bounds() - layout.virtual_offset();
        let geometry = self.geometry(bounds);
        let state = tree.state.downcast_ref::<WidgetState>();
        let mut a11y = state.a11y.borrow_mut();
        a11y.barrier = self.review_input_barrier.clone();
        a11y.bind(id, self.terminal_identity);
        a11y.refresh(
            &snapshot,
            accessibility::View {
                rows: geometry.exposed_rows(),
                columns: geometry.columns,
                offset: snapshot.scroll.offset,
                alternate: snapshot.scroll.alternate_screen,
                focused: self.model_focused,
            },
            Instant::now(),
            true,
        );
        a11y.ensure_ids(id);
        let projection = a11y.projection.as_ref().expect("activated projection");
        let mut terminal = Node::new(Role::Terminal);
        terminal.set_label(format!(
            "{}, {}",
            self.accessible_name,
            if self.model_focused {
                "focused"
            } else {
                "not focused"
            }
        ));
        terminal.set_read_only();
        // Streaming output is available for review, never an unsolicited
        // live-region announcement on every frame.
        terminal.set_live(iced_accessibility::accesskit::Live::Off);
        terminal.add_action(Action::Focus);
        terminal.add_action(Action::SetTextSelection);
        terminal.set_bounds(Rect::new(
            f64::from(bounds.x),
            f64::from(bounds.y),
            f64::from(bounds.x + bounds.width),
            f64::from(bounds.y + bounds.height),
        ));
        let cursor = snapshot.cursor.filter(|cursor| cursor.visible);
        terminal.set_description(format!(
            "{}. {}. {}. Visible grid only{}.",
            if a11y.review {
                "Review mode; typing is blocked; Escape returns to terminal input"
            } else {
                "Terminal input; activate Review visible terminal to navigate without typing"
            },
            cursor.map_or_else(
                || "Cursor not visible".into(),
                |c| format!(
                    "Cursor row {}, column {}",
                    u32::from(c.row) + 1,
                    u32::from(c.column) + 1
                )
            ),
            state.selection.map_or_else(
                || String::from("No terminal selection"),
                |_| String::from("Terminal selection; only visible text is exposed")
            ),
            if projection.truncated { "; capped" } else { "" }
        ));
        let visible_selection = state.selection.and_then(|selection| {
            let (start, end) = selection.span();
            a11y.grid_selection(
                (start.row, start.column),
                (end.row, end.column),
                snapshot.scroll.top(),
            )
        });
        if let Some(selection) = a11y
            .selection
            .filter(|s| a11y.valid_selection(s))
            .or(visible_selection)
            .or_else(|| a11y.cursor(&snapshot))
        {
            terminal.set_text_selection(selection);
        }
        let mut children = Vec::with_capacity(projection.rows.len() + 1);
        for (index, row) in projection.rows.iter().enumerate() {
            let mut text = Node::new(Role::TextRun);
            text.set_value(row.text.clone());
            text.set_character_lengths(row.lengths.clone());
            text.set_text_direction(iced_accessibility::accesskit::TextDirection::LeftToRight);
            text.set_character_positions(
                row.positions
                    .iter()
                    .map(|column| column * geometry.metrics.width)
                    .collect::<Vec<_>>(),
            );
            text.set_character_widths(
                row.widths
                    .iter()
                    .map(|width| width * geometry.metrics.width)
                    .collect::<Vec<_>>(),
            );
            let y = geometry.content_bounds.y + index as f32 * geometry.metrics.height;
            text.set_bounds(Rect::new(
                f64::from(geometry.content_bounds.x),
                f64::from(y),
                f64::from(geometry.content_bounds.x + geometry.content_bounds.width),
                f64::from(y + geometry.metrics.height),
            ));

            children.push(A11yTree::leaf(text, a11y.row_ids[index].clone()));
        }
        let mut review = Node::new(Role::Button);
        review.set_label(if a11y.review {
            "Return to terminal input"
        } else {
            "Review visible terminal"
        });
        review.add_action(Action::Click);
        // Nothing is painted for this control. It still needs real extents,
        // or flat and mouse review cannot find it, so it takes the card's top
        // padding: on screen, above the first row, and over no cell. Without
        // padding it keeps a one-pixel strip along the top edge.
        review.set_bounds(Rect::new(
            f64::from(bounds.x),
            f64::from(bounds.y),
            f64::from(bounds.x + bounds.width),
            f64::from(geometry.content_bounds.y.max(bounds.y + 1.0)),
        ));
        children.push(A11yTree::leaf(
            review,
            a11y.control_id.as_ref().unwrap().clone(),
        ));
        A11yTree::node_with_child_tree(
            A11yNode::new(terminal, id.clone()),
            A11yTree::join(children.into_iter()),
        )
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::atomic(limits, Length::Fill, Length::Fill)
    }

    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<WidgetState>()
    }

    fn state(&self) -> tree::State {
        // Requests made before this mount were met then, or named a selection
        // that went with the last mount.
        let mut state = WidgetState {
            select_all_request: self.select_all_request,
            selection_reset: self.selection_reset,
            ..WidgetState::default()
        };
        if self.on_review.is_some() {
            self.reconcile_review(&mut state);
        }
        tree::State::new(state)
    }

    fn diff(&mut self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<WidgetState>();
        if self.on_review.is_some() {
            self.reconcile_review(state);
        }
        if state.pending_paste.as_ref().is_some_and(|pending| {
            pending.target.terminal != self.terminal_identity
                || self.read_only
                || state.a11y.borrow().review
        }) {
            state.pending_paste = None;
        }
    }

    fn id(&self) -> Option<Id> {
        self.id.clone()
    }

    fn set_id(&mut self, id: Id) {
        self.id = Some(id);
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        _renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        // The workspace owns which terminal receives raw input. Register the
        // active surface so a handoff clears focus from buttons and text fields
        // instead of focusing the tab button that would consume Enter.
        if self.model_focused {
            operation.focusable(
                self.id.as_ref(),
                layout.bounds(),
                tree.state.downcast_mut::<WidgetState>(),
            );
        }
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        let snapshot = self.current_snapshot();
        let bounds = layout.bounds();
        let geometry = self.geometry(bounds);
        let state = tree.state.downcast_mut::<WidgetState>();
        {
            let mut a11y = state.a11y.borrow_mut();
            a11y.barrier = self.review_input_barrier.clone();
            if let Some(id) = &self.id {
                a11y.bind(id, self.terminal_identity);
            }
        }
        if self.on_review.is_some() {
            self.reconcile_review(state);
        }
        let view = accessibility::View {
            rows: geometry.exposed_rows(),
            columns: geometry.columns,
            offset: snapshot.scroll.offset,
            alternate: snapshot.scroll.alternate_screen,
            focused: self.model_focused,
        };
        if let Some(due) = state
            .a11y
            .borrow_mut()
            .refresh(&snapshot, view, Instant::now(), false)
        {
            shell.request_redraw_at(due);
        }
        // This boundary has no TerminalSurface command calls. Unknown actions
        // addressed to our terminal are consumed as well, never reinterpreted
        // as paste, typing, pointer events, or terminal scrolling.
        if let Event::A11y(id, request) = event {
            use iced_accessibility::accesskit::{Action, ActionData};
            let mut a11y = state.a11y.borrow_mut();
            let ours = self
                .id
                .as_ref()
                .is_some_and(|own| iced_accessibility::IdEq::eq(own, id));
            let control = a11y
                .control_id
                .as_ref()
                .is_some_and(|own| iced_accessibility::IdEq::eq(own, id));
            let row = a11y
                .row_ids
                .iter()
                .any(|own| iced_accessibility::IdEq::eq(own, id));
            if ours || control || row {
                match request.action {
                    Action::Focus if ours => {
                        a11y.review = true;
                        a11y.move_review(0, 0, false);
                        state.preedit = None;
                        state.input_focused = true;
                        self.publish_review(true, shell);
                    }
                    Action::Click if control => {
                        a11y.review = !a11y.review;
                        a11y.selection = None;
                        state.preedit = None;
                        if a11y.review {
                            a11y.move_review(0, 0, false);
                        }
                        self.publish_review(a11y.review, shell);
                    }
                    Action::SetTextSelection if ours => {
                        if let Some(ActionData::SetTextSelection(selection)) = &request.data
                            && a11y.valid_selection(selection)
                        {
                            a11y.review = true;
                            a11y.selection = Some(*selection);
                            state.preedit = None;
                            self.publish_review(true, shell);
                        }
                    }
                    _ => {}
                }
                shell.capture_event();
                shell.request_redraw();
                return;
            }
        }
        if let Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) = event {
            state.modifiers = map_iced_modifiers(*modifiers);
        }
        let review_target = match event {
            Event::Keyboard(_) | Event::InputMethod(_) => {
                self.model_focused || self.review_input_barrier.owns_keyboard(event)
            }
            Event::Mouse(_) => {
                cursor.is_over(bounds) || self.review_input_barrier.owns_mouse_release(event)
            }
            _ => false,
        };
        let was_review = state.a11y.borrow().review;
        let consumed_review_input = review_target && state.a11y.borrow_mut().review_input(event);
        if consumed_review_input {
            if was_review && !state.a11y.borrow().review {
                self.publish_review(false, shell);
            }
            shell.capture_event();
            shell.request_redraw();
            return;
        }
        if state.pending_paste.is_some()
            && (matches!(event, Event::Window(window::Event::Unfocused))
                || self.read_only
                || state.a11y.borrow().review)
        {
            state.pending_paste = None;
        }
        // Rows keep their names while the history only grows and drops its
        // oldest. Anything else is another grid, whose rows the selection
        // doesn't name.
        if snapshot.scroll.pruned < state.history_pruned
            || snapshot.scroll.end() < state.history_end
            || (self.read_only && !state.completed_read_only)
            || self.selection_reset != state.selection_reset
        {
            state.clear_selection();
        }
        state.selection_reset = self.selection_reset;
        state.history_pruned = snapshot.scroll.pruned;
        state.history_end = snapshot.scroll.end();
        state.completed_read_only = self.read_only;
        if let Some(selection) = state.selection {
            state.selection = selection.among_kept(snapshot.scroll.pruned);
            if state.selection.is_none() {
                state.clear_selection();
            }
        }
        state.click_anchor = state
            .click_anchor
            .and_then(|anchor| anchor.among_kept(snapshot.scroll.pruned));
        self.synchronize_size(state, geometry, shell);
        if state.select_all_request != self.select_all_request {
            state.select_all_request = self.select_all_request;
            let line = |row| {
                let last = snapshot.columns.saturating_sub(1);
                (
                    SelectionCell { row, column: 0 },
                    SelectionCell { row, column: last },
                )
            };
            state.selection = Some(Selection {
                anchor: line(snapshot.scroll.pruned),
                head: line(snapshot.scroll.end().saturating_sub(1)),
                mode: SelectionMode::Line,
            });
        }
        if (!self.model_focused || matches!(event, Event::Window(window::Event::Unfocused)))
            && !state.child_keys.release()
        {
            // The terminal is momentarily busy; the next frame tries again.
            shell.request_redraw();
        }
        // A release may not come here once the pointer is another window's or
        // pane's, and the program would take each move after it for a drag.
        if matches!(event, Event::Window(window::Event::Unfocused))
            || (state.focused == Some(true) && !self.model_focused)
        {
            self.release_held_buttons(state, geometry, shell);
        }
        self.synchronize_focus(state, shell);
        // Switching to or from the alternate screen replaces the whole grid,
        // and scrollback coordinates do not carry across that swap.
        if state.alternate_screen != snapshot.scroll.alternate_screen {
            state.alternate_screen = snapshot.scroll.alternate_screen;
            state.clear_selection();
        }
        let scrollbar = TerminalScrollbar::new(self.scrollbar_bounds(bounds), snapshot.scroll);
        if scrollbar.is_none() {
            state.scrollbar_drag = None;
        }
        if let Some(bar) = scrollbar {
            let target = match event {
                Event::Mouse(mouse::Event::ButtonPressed(IcedMouseButton::Left))
                    if cursor.is_over(bar.track) =>
                {
                    self.request_focus(state, shell);
                    let position = cursor.position().expect("cursor over scrollbar");
                    let grab = if bar.thumb.contains(position) {
                        position.y - bar.thumb.y
                    } else {
                        bar.thumb.height / 2.0
                    };
                    state.scrollbar_drag = Some(grab);
                    Some(bar.scroll_at(position.y, grab))
                }
                Event::Mouse(mouse::Event::CursorMoved { position })
                    if state.scrollbar_drag.is_some() =>
                {
                    Some(bar.scroll_at(
                        drag_position(cursor, *position).y,
                        state.scrollbar_drag.unwrap(),
                    ))
                }
                Event::Mouse(mouse::Event::ButtonReleased(IcedMouseButton::Left))
                    if state.scrollbar_drag.take().is_some() =>
                {
                    shell.capture_event();
                    return;
                }
                _ => None,
            };
            if let Some(scroll) = target {
                self.defer_scroll(state, scroll, shell);
                shell.capture_event();
                return;
            }
        }

        match event {
            Event::Mouse(mouse::Event::ButtonPressed(IcedMouseButton::Right))
                if cursor.is_over(bounds)
                    && (!snapshot.scroll.mouse_tracking || state.modifiers.shift) =>
            {
                if let Some(callback) = &self.on_context {
                    let link = state
                        .links
                        .borrow_mut()
                        .at_cursor(&snapshot, geometry, cursor, &self.working_directory)
                        .map(|link| link.url);
                    let pointer = cursor.position().expect("cursor over terminal");
                    shell.publish(callback(
                        Point::new(pointer.x - bounds.x, pointer.y - bounds.y),
                        Self::selected_range(state),
                        link,
                    ));
                    shell.capture_event();
                }
            }
            Event::Keyboard(keyboard::Event::KeyPressed {
                key,
                modified_key,
                physical_key,
                modifiers,
                text,
                repeat,
                ..
            }) if self.model_focused => {
                if let Some(message) = self.on_shortcut.as_ref().and_then(|callback| {
                    let Event::Keyboard(event) = event else {
                        return None;
                    };
                    callback(event.clone())
                }) {
                    if !state.shortcut_keys.contains(physical_key) {
                        state.shortcut_keys.push(*physical_key);
                    }
                    shell.publish(message);
                    shell.capture_event();
                    return;
                }
                state.modifiers = map_iced_modifiers(*modifiers);
                // Copy, paste and dropping a selection are this widget's
                // chords, never the child's, and each is captured even when it
                // does nothing so that no half of one reaches the child.
                if let Some(chord) = clipboard_chord(key, *physical_key, *modifiers) {
                    match chord {
                        ClipboardChord::Copy => {
                            if let Some(callback) = &self.on_copy
                                && let Some(range) = Self::selected_range(state)
                            {
                                shell.publish(callback(range));
                            } else if let Some(text) = Self::selected_text(&snapshot, state) {
                                clipboard.write(clipboard::Kind::Standard, text);
                            }
                        }
                        ClipboardChord::Paste => {
                            if !self.read_only
                                && let Some(callback) = &self.on_clipboard_paste
                            {
                                match self.handle.reserve_input() {
                                    Ok(input) => {
                                        shell.publish(callback(ClipboardPaste::Requested {
                                            input,
                                            key: None,
                                        }))
                                    }
                                    Err(error) => {
                                        self.publish_error(
                                            TerminalWidgetCommand::Paste,
                                            error,
                                            shell,
                                        );
                                    }
                                }
                            } else {
                                self.request_paste(state, clipboard, clipboard::Kind::Standard);
                            }
                        }
                    }
                    shell.capture_event();
                    return;
                }
                // A repeat is not a second Escape: the press it follows went
                // to whatever closed before this, such as the context menu.
                if state.selection.is_some() && is_escape(key) && !*repeat {
                    state.clear_selection();
                    state.escape_cleared = true;
                    shell.capture_event();
                    shell.request_redraw();
                    return;
                }
                // Shift plus a paging key moves this terminal's viewport, the
                // way every terminal binds scrollback, and the child never sees
                // it. Scrollback exists only on the primary screen, so an
                // alternate-screen application still receives the shifted key
                // and can bind it itself.
                if snapshot.scroll.scrollable()
                    && let Some(scroll) = viewport_scroll(key, *modifiers, geometry.rows)
                {
                    self.defer_scroll(state, scroll, shell);
                    shell.capture_event();
                    return;
                }
                if self.read_only {
                    if !*repeat
                        && is_plain_enter(key, *modifiers)
                        && let Some(message) = self.on_read_only_submit.clone()
                    {
                        shell.publish(message);
                    }
                    shell.capture_event();
                    return;
                }
                if !reaches_the_child(*modifiers) {
                    return;
                }
                // A repeat belongs to whoever took its press. When that was
                // an overlay that has since closed, as Escape closes the
                // context menu, or a chord or a selection here, the child
                // holds no press for it and would take the repeat as one.
                if *repeat && !state.child_keys.contains(*physical_key) {
                    shell.capture_event();
                    return;
                }
                let mut input = key_press(
                    key,
                    modified_key,
                    *physical_key,
                    *modifiers,
                    text.as_deref(),
                    *repeat,
                    option_types(),
                );
                // A repeat is of the key that was pressed, whatever a Shift or
                // Num Lock pressed since makes of it.
                if *repeat && let Some(press) = state.child_keys.held(*physical_key) {
                    input.key = press.key;
                    input.unshifted_codepoint = press.unshifted_codepoint;
                }
                if self.key_pastes_images
                    && holds_for_an_image(key, *physical_key, *modifiers, *repeat, snapshot.scroll)
                    && let Some(callback) = &self.on_clipboard_paste
                {
                    tracing::debug!(target: "cagents::terminal_input", terminal_id = %self.terminal_identity,
                        stage = "image_paste_key", outcome = "held");
                    if !state.image_keys.contains(physical_key) {
                        state.image_keys.push(*physical_key);
                    }
                    match self.handle.reserve_input() {
                        Ok(reservation) => {
                            shell.publish(callback(ClipboardPaste::Requested {
                                input: reservation,
                                key: Some(KeyInput {
                                    action: KeyAction::Tap,
                                    ..input
                                }),
                            }));
                            // Image or keystroke, it goes to the prompt.
                            if self.scroll_on_input {
                                self.return_to_prompt(state, snapshot.scroll, shell);
                            }
                        }
                        Err(error) => {
                            self.publish_error(TerminalWidgetCommand::Paste, error, shell);
                        }
                    }
                    shell.capture_event();
                    return;
                }
                if !*repeat
                    && control_letter(key, *physical_key, *modifiers, 'c')
                    && self.handle.interrupt_pending_input()
                    && let Some(callback) = &self.on_clipboard_paste
                {
                    shell.publish(callback(ClipboardPaste::Interrupted));
                }
                let release = KeyInput {
                    action: KeyAction::Release,
                    text: None,
                    ..input
                };
                let returns_to_prompt = self.scroll_on_input && produces_input(&input);
                match self.handle.key(input) {
                    Ok(()) => {
                        // A hold whose release went elsewhere, as when the
                        // pane lost focus, ends when the child gets the key.
                        state.image_keys.retain(|held| held != physical_key);
                        state
                            .child_keys
                            .press(*physical_key, release, *repeat, &self.handle);
                        if returns_to_prompt {
                            self.return_to_prompt(state, snapshot.scroll, shell);
                        }
                        if state.restart_blink() {
                            shell.request_redraw();
                        }
                        shell.capture_event();
                    }
                    Err(error) => self.publish_error(TerminalWidgetCommand::Input, error, shell),
                }
            }
            Event::Keyboard(keyboard::Event::KeyReleased {
                key,
                modified_key,
                physical_key,
                modifiers,
                ..
            }) if self.model_focused => {
                state.modifiers = map_iced_modifiers(*modifiers);
                // The child is owed the release of what it was sent, whatever
                // the chord or the pane has become since.
                let released = release_modifiers(modified_key, *modifiers, option_types());
                if let Some(sent) = state.child_keys.release_key(*physical_key, released) {
                    match sent {
                        Ok(()) => shell.capture_event(),
                        Err(error) => {
                            self.publish_error(TerminalWidgetCommand::Input, error, shell);
                        }
                    }
                    return;
                }
                // Any other is still sent below: the worker drops it, and knows
                // better than this state which presses it wrote.
                // Kept before any other early return, so a hold can't
                // outlive its own release and swallow a later one.
                if let Some(index) = state.image_keys.iter().position(|key| key == physical_key) {
                    state.image_keys.swap_remove(index);
                    shell.capture_event();
                    return;
                }
                if self.read_only {
                    shell.capture_event();
                    return;
                }
                // The press was consumed here, so its release must be too: a
                // child reading key releases may not see one half of a chord.
                if state.escape_cleared && is_escape(key) {
                    state.escape_cleared = false;
                    shell.capture_event();
                    return;
                }
                if clipboard_chord(key, *physical_key, *modifiers).is_some() {
                    shell.capture_event();
                    return;
                }
                if let Some(index) = state
                    .shortcut_keys
                    .iter()
                    .position(|key| key == physical_key)
                {
                    state.shortcut_keys.swap_remove(index);
                    shell.capture_event();
                    return;
                }
                if snapshot.scroll.scrollable()
                    && viewport_scroll(key, *modifiers, geometry.rows).is_some()
                {
                    shell.capture_event();
                    return;
                }
                if !reaches_the_child(*modifiers) {
                    return;
                }
                let input =
                    key_release(key, modified_key, *physical_key, *modifiers, option_types());
                match self.handle.key(input) {
                    Ok(()) => shell.capture_event(),
                    Err(error) => self.publish_error(TerminalWidgetCommand::Input, error, shell),
                }
            }
            Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
                state.modifiers = map_iced_modifiers(*modifiers);
            }
            // Left for the window, which goes back and forward through its
            // places, as a press anywhere else in it does. Shift gives them
            // to the program.
            Event::Mouse(mouse::Event::ButtonPressed(
                IcedMouseButton::Back | IcedMouseButton::Forward,
            )) if !state.modifiers.shift => {}
            Event::Mouse(mouse::Event::ButtonPressed(button)) if cursor.is_over(bounds) => {
                self.request_focus(state, shell);
                if let Some(position) = geometry.cursor_position(cursor) {
                    state.last_cursor = Some(position);
                    let cell = Self::cell_at(&snapshot, geometry, position);
                    state.last_motion_cell = Some(cell);
                    if *button == IcedMouseButton::Left
                        && opens_links(&state.modifiers)
                        && let Some(open) = &self.on_open_link
                        && let Some(link) = state.links.borrow_mut().at(
                            &snapshot,
                            usize::from(cell.1),
                            cell.0,
                            &self.working_directory,
                        )
                    {
                        shell.publish(open(
                            link.url,
                            if state.modifiers.shift {
                                LinkOpenGesture::ControlShiftClick
                            } else {
                                LinkOpenGesture::ControlClick
                            },
                        ));
                        shell.capture_event();
                        return;
                    }
                    // Selecting and pasting belong to this widget whenever the
                    // child is not reading the mouse itself, and shift takes
                    // them back from a child that is. Without that override a
                    // full-screen application's own output could never be
                    // copied, which is why every terminal binds it. For an
                    // observed agent, defer an ordinary click until release:
                    // its controls still get clicks while drags select text.
                    let agent = self.handle.agent_activity().is_some();
                    let routing = selection_routing(
                        self.read_only,
                        snapshot.scroll.mouse_tracking,
                        agent,
                        state.modifiers,
                    );
                    let ours = routing == SelectionRouting::Local;
                    let agent_drag = routing == SelectionRouting::ClickOrSelect;
                    // Where Shift only takes the mouse back from a program,
                    // it starts a selection, as a plain press does elsewhere.
                    let extends = state.modifiers.shift
                        && (self.read_only || !snapshot.scroll.mouse_tracking || agent);
                    match button {
                        IcedMouseButton::Left
                            if ours
                                && extends
                                && state.extend_to_click(
                                    Self::selection_grid(&snapshot),
                                    Self::selection_cell(&snapshot, cell),
                                    position,
                                ) =>
                        {
                            state.restart_blink();
                            shell.request_redraw();
                        }
                        IcedMouseButton::Left if ours || agent_drag => {
                            state.begin_selection(
                                Self::selection_grid(&snapshot),
                                Self::selection_cell(&snapshot, cell),
                                position,
                                agent_drag,
                            );
                            state.restart_blink();
                            shell.request_redraw();
                        }
                        IcedMouseButton::Middle if ours => {
                            // The primary selection is what a middle click
                            // pastes everywhere else on X11 and Wayland.
                            self.request_paste(state, clipboard, clipboard::Kind::Primary);
                        }
                        button => {
                            let button = map_iced_button(*button);
                            state.hold_button(button);
                            if !self.send_mouse(
                                state,
                                geometry,
                                position,
                                MouseAction::Press,
                                Some(button),
                                shell,
                            ) {
                                state.release_button(button);
                            }
                        }
                    }
                }
                shell.capture_event();
            }
            Event::Mouse(mouse::Event::ButtonReleased(IcedMouseButton::Left))
                if state.selecting =>
            {
                state.selecting = false;
                state.edge_drag = None;
                // A press that never left its cell is a click, not a
                // selection: it drops the old highlight instead of putting one
                // character on the primary selection.
                if state
                    .selection
                    .is_some_and(|selection| selection.is_click())
                {
                    state.selection = None;
                } else if let Some(callback) = &self.on_select
                    && let Some(range) = Self::selected_range(state)
                    && Self::leaves_the_view(&snapshot, range)
                {
                    // This view holds only the rows it shows; the terminal
                    // has them all.
                    shell.publish(callback(Some(range)));
                } else if let Some(text) = Self::selected_text(&snapshot, state) {
                    // Release is the gesture a middle-click paste consumes, so
                    // it is where the primary selection is written.
                    clipboard.write(clipboard::Kind::Primary, text);
                    if let Some(callback) = &self.on_select {
                        shell.publish(callback(None));
                    }
                } else {
                    state.selection = None;
                }
                if let Some(position) = state.selection_click.take() {
                    state.hold_button(MouseButton::Left);
                    self.send_mouse(
                        state,
                        geometry,
                        position,
                        MouseAction::Press,
                        Some(MouseButton::Left),
                        shell,
                    );
                    state.release_button(MouseButton::Left);
                    self.send_mouse(
                        state,
                        geometry,
                        position,
                        MouseAction::Release,
                        Some(MouseButton::Left),
                        shell,
                    );
                }
                shell.request_redraw();
                shell.capture_event();
            }
            Event::Mouse(mouse::Event::ButtonReleased(button))
                if state.held_buttons.contains(&map_iced_button(*button)) =>
            {
                let button = map_iced_button(*button);
                state.release_button(button);
                if let Some(position) = cursor
                    .land()
                    .position()
                    .map(|position| geometry.nearest_position(position))
                    .or(state.last_cursor)
                {
                    state.last_cursor = Some(position);
                    self.send_mouse(
                        state,
                        geometry,
                        position,
                        MouseAction::Release,
                        Some(button),
                        shell,
                    );
                    shell.capture_event();
                }
            }
            Event::Mouse(mouse::Event::CursorMoved { position }) if state.selecting => {
                // Ancestor containers translate the cursor into this layout's
                // coordinates but leave the raw motion event in window space.
                let position = drag_position(cursor, *position);
                let grid = geometry.grid_bounds;
                let position = Point::new(position.x - grid.x, position.y - grid.y);
                // Dragging past an edge keeps the selection growing that way
                // for as long as the pointer stays there, moving or not.
                state.edge_drag = (edge_scroll(position, geometry) != 0
                    && snapshot.scroll.scrollable())
                .then(|| {
                    let next = state.edge_drag.map_or_else(Instant::now, |(_, next)| next);
                    (position, next)
                });
                if state.edge_drag.is_some() {
                    shell.request_redraw();
                }
                // Clamping happens in `cell_at`, so a pointer dragged outside
                // the grid still extends along its nearest edge.
                let cell = Self::cell_at(&snapshot, geometry, position);
                if state.last_motion_cell != Some(cell) {
                    state.last_motion_cell = Some(cell);
                    state.extend_selection(
                        Self::selection_grid(&snapshot),
                        Self::selection_cell(&snapshot, cell),
                    );
                    shell.request_redraw();
                }
                shell.capture_event();
            }
            Event::Mouse(mouse::Event::CursorMoved { position }) => {
                let over_grid = geometry.cursor_position(cursor);
                // A program follows its drag past the edges, as a selection
                // here does. It hears of a hover only over the grid.
                let reported = if state.held_buttons.is_empty() {
                    over_grid
                } else {
                    Some(geometry.nearest_position(drag_position(cursor, *position)))
                };
                if let Some(position) = reported {
                    state.last_cursor = Some(position);
                    // A child that never enabled mouse reporting discards every
                    // motion report, yet each one still costs a request frame,
                    // the daemon's reply, and a slot in the same bounded command
                    // channel the user's keystrokes queue in. Report only what
                    // can be observed - tracking enabled, or a drag in progress
                    // - and then only on a cell crossing.
                    let cell = Self::cell_at(&snapshot, geometry, position);
                    if over_grid.is_some() && state.link_hover_cell != Some(cell) {
                        let spans = state
                            .links
                            .borrow_mut()
                            .at(
                                &snapshot,
                                usize::from(cell.1),
                                cell.0,
                                &self.working_directory,
                            )
                            .map_or_else(Vec::new, |link| link.spans);
                        if spans != state.link_hover_spans {
                            state.link_hover_spans = spans;
                            shell.request_redraw();
                        }
                        state.link_hover_cell = Some(cell);
                    }
                    if (snapshot.scroll.mouse_tracking || !state.held_buttons.is_empty())
                        && state.last_motion_cell != Some(cell)
                    {
                        state.last_motion_cell = Some(cell);
                        self.send_mouse(
                            state,
                            geometry,
                            position,
                            MouseAction::Motion,
                            // A program tells a drag from a hover, and one
                            // button's drag from another's, by this button.
                            state.held_buttons.last().copied(),
                            shell,
                        );
                    }
                } else {
                    // Leaving and re-entering the grid is a fresh motion even
                    // when the pointer lands back on the same cell.
                    state.last_motion_cell = None;
                }
                if over_grid.is_none() {
                    state.link_hover_cell = None;
                    if !state.link_hover_spans.is_empty() {
                        state.link_hover_spans.clear();
                        shell.request_redraw();
                    }
                }
            }
            Event::Mouse(mouse::Event::WheelScrolled { delta }) if cursor.is_over(bounds) => {
                let travel = match delta {
                    ScrollDelta::Lines { y, .. } => WheelTravel::Notches(*y),
                    ScrollDelta::Pixels { y, .. } => WheelTravel::Rows(*y / geometry.cell_height),
                };
                match state.wheel_effect(
                    travel,
                    snapshot.scroll,
                    self.scroll_size,
                    self.scroll_speed,
                ) {
                    WheelEffect::Idle => {}
                    WheelEffect::Viewport(delta) => {
                        // Another row comes under a pointer that is dragging.
                        state.last_motion_cell = None;
                        self.defer_scroll(state, ViewportScroll::Lines(delta), shell);
                    }
                    // A viewport move folded earlier in this same frame is
                    // still parked, and these arms write to the child now.
                    // Applying the owed move first keeps the child's view of
                    // the gesture in the order the user made it: a flick that
                    // crosses a mode boundary - Shift released part-way, or an
                    // application enabling mouse tracking mid-gesture - would
                    // otherwise deliver its later notches before the scroll
                    // that preceded them.
                    WheelEffect::Report { button, notches } => {
                        if let Some(owed) = state.take_owed_scroll() {
                            self.apply_scroll(owed, shell);
                        }
                        if let Some(position) = geometry.cursor_position(cursor) {
                            for _ in 0..notches {
                                if !self.send_mouse(
                                    state,
                                    geometry,
                                    position,
                                    MouseAction::Press,
                                    Some(button),
                                    shell,
                                ) {
                                    break;
                                }
                            }
                        }
                    }
                    WheelEffect::Keys { key, presses } => {
                        if let Some(owed) = state.take_owed_scroll() {
                            self.apply_scroll(owed, shell);
                        }
                        for _ in 0..presses {
                            let input = KeyInput {
                                action: KeyAction::Tap,
                                key,
                                modifiers: state.modifiers,
                                text: None,
                                unshifted_codepoint: None,
                            };
                            if let Err(error) = self.handle.key(input) {
                                self.publish_error(TerminalWidgetCommand::Scroll, error, shell);
                                break;
                            }
                        }
                    }
                }
                shell.capture_event();
            }
            // Coming back to the window restarts the blink, as VTE does on
            // focus-in, so the cursor shows where typing will land.
            Event::Window(window::Event::Focused) => {
                if state.restart_blink() {
                    shell.request_redraw();
                }
            }
            Event::Window(window::Event::RedrawRequested(now)) => {
                // A reply belongs to the live process that received the
                // paste gesture, even if the card has since been reused.
                if let Some(mut pending) = state.pending_paste.take()
                    && pending.target == self.paste_target()
                {
                    for text in pending.reads.drain_ready() {
                        self.paste(text, shell);
                        state.restart_blink();
                    }
                    state.pending_paste = (!pending.reads.is_empty()).then_some(pending);
                }
                if let Some((position, next)) = state.edge_drag {
                    // The rows the last step uncovered are in this frame.
                    let cell = Self::cell_at(&snapshot, geometry, position);
                    state.extend_selection(
                        Self::selection_grid(&snapshot),
                        Self::selection_cell(&snapshot, cell),
                    );
                    let rows = edge_scroll(position, geometry);
                    let offset = snapshot.scroll.offset;
                    if (rows < 0 && offset > 0)
                        || (rows > 0 && offset < snapshot.scroll.max_offset())
                    {
                        let next = if *now >= next {
                            self.defer_scroll(state, ViewportScroll::Lines(rows), shell);
                            *now + EDGE_SCROLL_INTERVAL
                        } else {
                            next
                        };
                        state.edge_drag = Some((position, next));
                        shell.request_redraw_at(next);
                    }
                }
                // Every viewport move folded since the last frame is applied
                // exactly once, here, so that a gesture costs one command, one
                // capture and one snapshot per displayed frame rather than one
                // per input event.
                if let Some(owed) = state.take_owed_scroll() {
                    self.apply_scroll(owed, shell);
                }
                let caret = snapshot
                    .cursor
                    .filter(|caret| caret.visible && !self.read_only);
                let anchor = caret.map(|caret| (caret.column, caret.row));
                let blink = caret
                    .filter(|_| self.model_focused)
                    .and_then(|caret| cursor_blink(caret.blinking, Blink::preferred()));
                match blink {
                    Some(blink) => {
                        if let Some(next) = state.advance_blink(*now, anchor, blink) {
                            shell.request_redraw_at(next);
                        }
                    }
                    None => state.hold_blink(anchor),
                }
                // The shell only honours an input-method request raised during
                // a redraw, and only the focused terminal returns an enabled
                // one, so exactly one card claims the composition target.
                shell.request_input_method(&self.input_method(&snapshot, state, geometry));
            }
            Event::InputMethod(event) if self.model_focused && !self.read_only => match event {
                input_method::Event::Opened => {
                    state.preedit = Some(input_method::Preedit::new());
                    shell.request_redraw();
                }
                input_method::Event::Closed => {
                    state.preedit = None;
                    shell.request_redraw();
                }
                input_method::Event::Preedit(content, selection) => {
                    state.preedit = Some(input_method::Preedit {
                        content: content.clone(),
                        selection: selection.clone(),
                        text_size: Some(Pixels(self.font_size)),
                    });
                    shell.request_redraw();
                }
                input_method::Event::Commit(text) => {
                    state.preedit = None;
                    // Composition is over, so the child receives exactly the
                    // bytes a keyboard able to type this would have sent. It
                    // deliberately bypasses key encoding: composed text has no
                    // key of its own to encode.
                    if !text.is_empty() {
                        match self.handle.input(text.clone().into_bytes()) {
                            Ok(()) if self.scroll_on_input => {
                                self.return_to_prompt(state, snapshot.scroll, shell);
                            }
                            Ok(()) => {}
                            Err(error) => {
                                self.publish_error(TerminalWidgetCommand::Input, error, shell);
                            }
                        }
                    }
                    state.restart_blink();
                    shell.capture_event();
                    shell.request_redraw();
                }
            },
            _ => {}
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let snapshot = self.current_snapshot();
        if snapshot.detached {
            self.handle.acknowledge_redraw(snapshot.generation);
            return;
        }

        let bounds = layout.bounds();
        let geometry = self.geometry(bounds);
        let Some(widget_clip) = bounds.intersection(viewport) else {
            self.handle.acknowledge_redraw(snapshot.generation);
            return;
        };
        let draw_started =
            tracing::enabled!(target: "cagents::terminal_pipeline", tracing::Level::TRACE)
                .then(std::time::Instant::now);
        renderer.with_layer(widget_clip, |renderer| {
            renderer.fill_quad(
                renderer::Quad {
                    bounds,
                    border: Border::default(),
                    shadow: Shadow::default(),
                    snap: true,
                },
                color(snapshot.background),
            );

            let Some(content_clip) = geometry.content_bounds.intersection(&widget_clip) else {
                return;
            };
            let mut hovered_link = None;
            renderer.with_layer(content_clip, |renderer| {
                let state = tree.state.downcast_ref::<WidgetState>();
                let row_limit = usize::from(snapshot.rows.min(geometry.rows));
                let column_limit = usize::from(snapshot.columns.min(geometry.columns));
                let rows = &snapshot.lines[..snapshot.lines.len().min(row_limit)];
                for (row_index, row) in rows.iter().enumerate() {
                    let cells = &row.cells[..row.cells.len().min(column_limit)];
                    draw_row(
                        renderer,
                        &geometry,
                        row_index as u16,
                        cells,
                        snapshot.background,
                    );
                }

                // The wash goes over the cells' own backgrounds and under the
                // glyphs, so selected text keeps every colour it had and only
                // gains the accent behind it.
                if let Some((matches, selected)) = &self.find_matches {
                    let offset = snapshot.scroll.top();
                    let first = matches.partition_point(|hit| hit.end_row < offset);
                    for (index, hit) in matches
                        .iter()
                        .enumerate()
                        .skip(first)
                        .take_while(|(_, hit)| hit.start_row < offset + rows.len() as u64)
                    {
                        for absolute in hit.start_row.max(offset)
                            ..=hit.end_row.min(offset + rows.len() as u64 - 1)
                        {
                            let left = if absolute == hit.start_row {
                                hit.start_column
                            } else {
                                0
                            };
                            let right = if absolute == hit.end_row {
                                hit.end_column
                            } else {
                                column_limit as u16
                            };
                            if let Some(bounds) = geometry.run_bounds(
                                left,
                                right.saturating_sub(left),
                                (absolute - offset) as u16,
                            ) {
                                renderer.fill_quad(
                                    renderer::Quad {
                                        bounds,
                                        border: Border::default(),
                                        shadow: Shadow::default(),
                                        snap: true,
                                    },
                                    Color::from(*theme.cosmic().accent_color())
                                        .scale_alpha(if index == *selected { 0.5 } else { 0.2 }),
                                );
                            }
                        }
                    }
                }
                if let Some(selection) = state.selection {
                    let grid = Self::selection_grid(&snapshot);
                    let span = selection.span();
                    let columns = snapshot.columns.min(geometry.columns);
                    let wash =
                        Color::from(*theme.cosmic().accent_color()).scale_alpha(SELECTION_ALPHA);
                    for row_index in 0..rows.len() {
                        let row = row_index as u16;
                        let absolute = snapshot.scroll.top() + u64::from(row);
                        let Some((first, last)) = grid
                            .selected_columns(span, absolute)
                            .map(|(first, last)| (first, last.min(columns.saturating_sub(1))))
                            .filter(|(first, last)| first <= last)
                        else {
                            continue;
                        };
                        let Some(bounds) = geometry.run_bounds(first, last - first + 1, row) else {
                            continue;
                        };
                        renderer.fill_quad(
                            renderer::Quad {
                                bounds,
                                border: Border::default(),
                                shadow: Shadow::default(),
                                snap: true,
                            },
                            wash,
                        );
                    }
                }

                // Reuse glyph buffers for overlapping content after scrolling;
                // only newly exposed or rewritten rows need shaping.
                let mut shaped = state.shaped.borrow_mut();
                shaped.scroll_to(snapshot.scroll.top());
                shaped.refresh(&geometry, self.font_size, rows, column_limit);
                let default_foreground = color(snapshot.foreground);
                for (row_index, cached) in shaped.rows.iter().enumerate() {
                    let Ok(row) = u16::try_from(row_index) else {
                        break;
                    };
                    for segment in &cached.segments {
                        let Some(bounds) = geometry.cell_bounds(segment.column, row) else {
                            continue;
                        };
                        text::Renderer::fill_raw(
                            renderer,
                            graphics_text::Raw {
                                buffer: Arc::downgrade(&segment.buffer),
                                position: geometry.text_origin(bounds),
                                color: default_foreground,
                                clip_bounds: content_clip,
                            },
                        );
                    }
                }
                drop(shaped);

                if let Some(position) = geometry.cursor_position(cursor) {
                    let (column, row) = Self::cell_at(&snapshot, geometry, position);
                    if let Some(link) = state.links.borrow_mut().at(
                        &snapshot,
                        usize::from(row),
                        column,
                        &self.working_directory,
                    ) {
                        hovered_link = link.labelled.then(|| link.clone());
                        for (row, start, end) in link.spans {
                            if let Some(bounds) =
                                geometry.run_bounds(start, end.saturating_sub(start), row as u16)
                            {
                                draw_decorations(
                                    renderer,
                                    &geometry,
                                    bounds,
                                    default_foreground,
                                    Underline::Single,
                                    false,
                                    false,
                                );
                            }
                        }
                    }
                }
                if let Some((cursor, cell_bounds)) = snapshot
                    .cursor
                    // Blinking hides the cursor outright for its dark phase,
                    // and only the focused terminal blinks: a card in the
                    // background keeps a static mark and asks for no frames.
                    .filter(|cursor| {
                        !self.read_only
                            && cursor.visible
                            && !(self.model_focused && cursor.blinking && state.cursor_dark)
                    })
                    .and_then(|cursor| {
                        geometry
                            .cell_bounds(cursor.column, cursor.row)
                            .map(|bounds| (cursor, bounds))
                    })
                {
                    let shape = match self.cursor_style {
                        TerminalCursorStyle::Application => cursor.shape,
                        TerminalCursorStyle::Block => CursorShape::Block,
                        TerminalCursorStyle::Beam => CursorShape::Bar,
                        TerminalCursorStyle::Underline => CursorShape::Underline,
                    };
                    // Two physical pixels, never wider than the cell it
                    // outlines.
                    let stroke = (2.0 / geometry.scale_factor)
                        .min(cell_bounds.width)
                        .min(cell_bounds.height);
                    let cursor_bounds = match shape {
                        CursorShape::Bar => Rectangle {
                            width: stroke,
                            ..cell_bounds
                        },
                        CursorShape::Underline => Rectangle {
                            y: cell_bounds.y + cell_bounds.height - stroke,
                            height: stroke,
                            ..cell_bounds
                        },
                        CursorShape::Block | CursorShape::HollowBlock => cell_bounds,
                    };
                    // One terminal at a time owns the keyboard, and a solid
                    // block in each of several visible cards says nothing about
                    // where typing lands. The unfocused ones hollow their block
                    // out and dim whatever they do draw.
                    let hollow = shape == CursorShape::HollowBlock
                        || (!self.model_focused && shape == CursorShape::Block);
                    let alpha = if self.model_focused {
                        1.0
                    } else {
                        UNFOCUSED_CURSOR_ALPHA
                    };
                    let border = if hollow {
                        Border {
                            color: color(cursor.color).scale_alpha(alpha),
                            width: 1.0 / geometry.scale_factor,
                            radius: 0.0.into(),
                        }
                    } else {
                        Border::default()
                    };
                    let fill = if hollow {
                        Color::TRANSPARENT
                    } else {
                        color(cursor.color).scale_alpha(0.65 * alpha)
                    };
                    renderer.fill_quad(
                        renderer::Quad {
                            bounds: cursor_bounds,
                            border,
                            shadow: Shadow::default(),
                            snap: true,
                        },
                        fill,
                    );
                }
            });
            if let Some(bar) =
                TerminalScrollbar::new(self.scrollbar_bounds(bounds), snapshot.scroll)
            {
                scrollable::draw_scroller(renderer, theme, bar.thumb);
            }
            // A layer of its own: glyphs of a layer draw over its quads.
            if let Some(link) = hovered_link {
                renderer.with_layer(content_clip, |renderer| {
                    link_destination::draw(renderer, theme, &geometry, &link);
                });
            }
        });
        if let Some(started) = draw_started {
            // This records CPU draw-command construction, not GPU completion
            // or compositor presentation/scanout.
            tracing::trace!(target: "cagents::terminal_pipeline", stage = "draw",
                generation = snapshot.generation,
                activity_sequence = snapshot.activity.map_or(0, |fact| fact.sequence),
                elapsed_ns = started.elapsed().as_nanos() as u64);
        }

        self.handle.acknowledge_redraw(snapshot.generation);
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        let snapshot = self.current_snapshot();
        let over_thumb = || {
            let bar =
                TerminalScrollbar::new(self.scrollbar_bounds(layout.bounds()), snapshot.scroll);
            bar.zip(cursor.position())
                .is_some_and(|(bar, point)| bar.over_thumb(point))
        };
        if tree
            .state
            .downcast_ref::<WidgetState>()
            .scrollbar_drag
            .is_some()
            || over_thumb()
        {
            return mouse::Interaction::Scroller;
        }
        let geometry = self.geometry(layout.bounds());
        if let Some(position) = geometry.cursor_position(cursor) {
            let cell = Self::cell_at(&snapshot, geometry, position);
            if opens_links(&tree.state.downcast_ref::<WidgetState>().modifiers)
                && self.on_open_link.is_some()
                && tree
                    .state
                    .downcast_ref::<WidgetState>()
                    .links
                    .borrow_mut()
                    .at(
                        &snapshot,
                        usize::from(cell.1),
                        cell.0,
                        &self.working_directory,
                    )
                    .is_some()
            {
                return mouse::Interaction::Pointer;
            }
            mouse::Interaction::Text
        } else {
            mouse::Interaction::None
        }
    }
}

impl<'a, Message: Clone + 'a> From<TerminalWidget<Message>> for Element<'a, Message> {
    fn from(widget: TerminalWidget<Message>) -> Self {
        Element::new(widget)
    }
}

fn color(value: Rgb) -> Color {
    Color::from_rgb8(value.red, value.green, value.blue)
}

// Ghostty's default faint-opacity is 0.5, rounded up to an 8-bit alpha;
// shared with `LegibleInk` (which composites in linear light to match GPU
// alpha blending on sRGB render targets).
use cagents::terminal::FAINT_ALPHA;

/// Draws one grid row's quads: backgrounds and decorations.
///
/// A cell-at-a-time loop cost one background quad plus up to three decoration
/// quads *per column*: for a 200-column grid that is tens of thousands of
/// primitives every frame. Terminal rows are overwhelmingly uniform, so each
/// pass coalesces every maximal run of cells sharing the attribute it draws.
/// Quads are positioned individually, so a run needs no length cap.
///
/// Glyphs are drawn separately, from shaped buffers cached across frames: see
/// [`ShapeCache::refresh`].
fn draw_row(
    renderer: &mut Renderer,
    geometry: &TerminalGeometry,
    row: u16,
    cells: &[CellSnapshot],
    default_background: Rgb,
) {
    // Backgrounds. Cells matching the terminal default are already covered by
    // the widget-wide fill, so only runs that differ are drawn.
    for run in runs(cells, |cell| cell.background) {
        let background = run.key;
        if background == default_background {
            continue;
        }
        let Some(bounds) = geometry.run_bounds(run.start, run.len, row) else {
            continue;
        };
        renderer.fill_quad(
            renderer::Quad {
                bounds,
                border: Border::default(),
                shadow: Shadow::default(),
                snap: true,
            },
            color(background),
        );
    }

    // Decorations. Keyed on colour plus only the line-drawing bits, so a
    // bold/italic change inside an underlined span does not split the rule.
    for run in runs(cells, |cell| {
        (
            cell.foreground,
            cell.style.underline,
            cell.style.strikethrough,
            cell.style.overline,
            cell.style.faint,
            cell.style.invisible,
        )
    }) {
        let (foreground, underline, strikethrough, overline, faint, invisible) = run.key;
        if invisible || (underline == Underline::None && !strikethrough && !overline) {
            continue;
        }
        let Some(bounds) = geometry.run_bounds(run.start, run.len, row) else {
            continue;
        };
        draw_decorations(
            renderer,
            geometry,
            bounds,
            color(foreground).scale_alpha(if faint {
                f32::from(FAINT_ALPHA) / 255.0
            } else {
                1.0
            }),
            underline,
            strikethrough,
            overline,
        );
    }
}

/// A span of columns drawn by one shaped buffer.
///
/// `single` marks a segment that must be shaped on its own because its advance
/// is not predictable: see [`segments`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Segment {
    start: u16,
    len: u16,
    single: bool,
}

/// Splits a row into the segments that can each be drawn as one shaped buffer.
///
/// `set_monospace_width` rounds every glyph's advance to a whole number of
/// cells, so a run of cells lands on its columns exactly - but only if each
/// cell contributes its own width and nothing else. That holds for a single
/// printable ASCII scalar, which is what `is_narrow_ascii` tests, and cannot be
/// assumed otherwise: a wide cluster consumes two columns and the grid stores
/// its second column as a separate cell whose content this layer cannot
/// distinguish from a blank. Such a cell is therefore given a segment of its
/// own, positioned explicitly, exactly as every cell used to be.
///
/// Invisible and empty cells draw nothing, so they are skipped and end the run
/// they interrupt. A blank is an ordinary narrow-ASCII space and stays inside
/// its run, which is what keeps a line of text one shaped buffer.
fn segments(cells: &[CellSnapshot]) -> impl Iterator<Item = Segment> {
    let mut column = 0usize;
    std::iter::from_fn(move || {
        loop {
            let cell = cells.get(column)?;
            let start = u16::try_from(column).ok()?;
            if cell.style.invisible || cell.text.is_empty() {
                column += 1;
                continue;
            }
            if !cell.text.is_narrow_ascii() {
                column += 1;
                return Some(Segment {
                    start,
                    len: 1,
                    single: true,
                });
            }
            let mut len = 0u16;
            while let Some(cell) = cells.get(column) {
                if cell.style.invisible || !cell.text.is_narrow_ascii() {
                    break;
                }
                column += 1;
                len += 1;
            }
            return Some(Segment {
                start,
                len,
                single: false,
            });
        }
    })
}

/// Shapes one segment into a buffer whose glyphs land on the grid.
///
/// Each span carries its own [`cosmic_text::Metrics`], holding the font size at
/// which that face advances by exactly one cell. cosmic-text multiplies a
/// glyph's em advance by its span's font size, so every cell in the run
/// advances by exactly the pitch and the Nth glyph starts exactly N pitches
/// along. The pitch is a whole number of physical pixels, so once the renderer
/// applies the scale factor every origin is an integer device pixel.
///
/// This is deliberately not `set_monospace_width`, which would do the same job
/// in the shaper: that path reads `Font::monospace_em_width`, which is `None`
/// unless cosmic-text is built with `monospace_fallback` *and* the resolved face
/// sets `post.isFixedPitch`. Noto Sans Mono does not, so it would be silently
/// inert on exactly the systems where the generic monospace family resolves to
/// it. Deriving the size from our own measurement depends on no font metadata.
///
/// Hinting must stay disabled: it rounds advances to whole *logical* pixels,
/// which on a fractional scale factor reintroduces per-cell drift.
fn shape_segment(
    font_system: &mut cosmic_text::FontSystem,
    metrics: &CellMetrics,
    cells: &[CellSnapshot],
    content: &mut String,
    spans: &mut Vec<(Range<usize>, cosmic_text::Attrs<'static>)>,
    advanced: bool,
) -> cosmic_text::Buffer {
    let line_height = metrics.height.max(1.0);
    content.clear();
    spans.clear();
    for cell in cells {
        let start = content.len();
        // `segments` skips invisible cells, so a segment should not contain
        // one. Kept as a guard rather than an assertion: if that ever changes,
        // the cell owes its column an advance and must not render its text.
        if cell.style.invisible {
            content.push(' ');
        } else {
            content.push_str(cell.text.as_str());
        }
        let key = Face {
            bold: cell.style.bold,
            italic: cell.style.italic,
        };
        let foreground = cell.foreground;
        let attrs = graphics_text::to_attributes(font(metrics.family, key))
            .metrics(cosmic_text::Metrics::new(
                metrics.face_size(key),
                line_height,
            ))
            .color(cosmic_text::Color::rgba(
                foreground.red,
                foreground.green,
                foreground.blue,
                if cell.style.faint { FAINT_ALPHA } else { 255 },
            ));
        match spans.last_mut() {
            Some((range, last)) if *last == attrs => range.end = content.len(),
            _ => spans.push((start..content.len(), attrs)),
        }
    }

    let mut buffer = cosmic_text::Buffer::new_empty(cosmic_text::Metrics::new(
        metrics.face_size(Face::PLAIN),
        line_height,
    ));
    buffer.set_wrap(cosmic_text::Wrap::None);
    buffer.set_size(None, None);
    buffer.set_hinting(cosmic_text::Hinting::Disabled);
    let default_attrs = graphics_text::to_attributes(font(metrics.family, Face::PLAIN));
    buffer.set_rich_text(
        spans
            .iter()
            .map(|(range, attrs)| (&content[range.clone()], attrs.clone())),
        &default_attrs,
        // Script detection and font fallback are only skippable for plain
        // ASCII; a wide or multi-scalar cluster needs both or renders as tofu.
        if advanced {
            cosmic_text::Shaping::Advanced
        } else {
            cosmic_text::Shaping::Basic
        },
        None,
    );
    buffer.shape_until_scroll(font_system, false);
    buffer
}

struct Run<Key> {
    start: u16,
    len: u16,
    key: Key,
}

/// Splits `cells` into maximal spans whose `key` is equal.
fn runs<Key: PartialEq, F: Fn(&CellSnapshot) -> Key>(
    cells: &[CellSnapshot],
    key: F,
) -> impl Iterator<Item = Run<Key>> {
    let mut start = 0u16;
    std::iter::from_fn(move || {
        let first = usize::from(start);
        let current = key(cells.get(first)?);
        let mut len = 1u16;
        while let Some(next) = cells.get(first + usize::from(len))
            && key(next) == current
        {
            len += 1;
        }
        let run = Run {
            start,
            len,
            key: current,
        };
        start += len;
        Some(run)
    })
}

/// One mark of a cell's underline, in physical pixels from the cell's left
/// edge and up from its bottom one, to the mark's top.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UnderlineMark {
    x: u32,
    width: u32,
    up: u32,
    height: u32,
}

/// The marks that make up one cell of an underline drawn in pieces, so that
/// the next cell's continue the pattern. An unbroken one has none.
fn underline_marks(
    underline: Underline,
    cell_width_px: u32,
    scale_factor: f32,
) -> Vec<UnderlineMark> {
    // As heavy as the display's lines, and heavier as the text grows.
    let stroke = (scale_factor.round() as u32).max(cell_width_px / 8).max(1);
    let mark = |start: u32, end: u32, up, height| UnderlineMark {
        x: start,
        width: end.saturating_sub(start).max(1),
        up,
        height,
    };
    match underline {
        Underline::None | Underline::Single | Underline::Double => Vec::new(),
        // One wave to a cell, rising and falling a pixel at a time.
        Underline::Curly => {
            let rise = 2 * stroke;
            let steps = (2 * rise).min(cell_width_px.max(1));
            (0..steps)
                .map(|step| {
                    mark(
                        step * cell_width_px / steps,
                        (step + 1) * cell_width_px / steps,
                        stroke + step.min(steps - step).min(rise),
                        stroke,
                    )
                })
                .collect()
        }
        Underline::Dotted => {
            let half = cell_width_px / 2;
            // Never so wide that it meets the next one.
            let dot = cell_width_px.div_ceil(4).min(half.saturating_sub(1)).max(1);
            let starts: &[u32] = if half > 1 { &[0, half] } else { &[0] };
            starts
                .iter()
                .map(|&start| mark(start, start + dot, 2 * stroke, 2 * stroke))
                .collect()
        }
        Underline::Dashed => vec![mark(
            cell_width_px / 5,
            cell_width_px * 4 / 5,
            2 * stroke,
            stroke,
        )],
    }
}

/// Draws the rules for a span of cells that share a colour and decoration set.
fn draw_decorations(
    renderer: &mut Renderer,
    geometry: &TerminalGeometry,
    bounds: Rectangle,
    foreground: Color,
    underline: Underline,
    strikethrough: bool,
    overline: bool,
) {
    let fill = |renderer: &mut Renderer, bounds: Rectangle| {
        renderer.fill_quad(
            renderer::Quad {
                bounds,
                border: Border::default(),
                shadow: Shadow::default(),
                snap: true,
            },
            foreground,
        );
    };
    let line = |renderer: &mut Renderer, y: f32, height: f32| {
        fill(
            renderer,
            Rectangle {
                y,
                height,
                ..bounds
            },
        );
    };
    let marks = underline_marks(underline, geometry.cell_width_px, geometry.scale_factor);
    if !marks.is_empty() {
        let pixels = |count: u32| count as f32 / geometry.scale_factor;
        let cells = (bounds.width / geometry.cell_width).ceil() as u32;
        for cell in 0..cells {
            let left = bounds.x + cell as f32 * geometry.cell_width;
            for mark in &marks {
                let mark = Rectangle {
                    x: left + pixels(mark.x),
                    y: bounds.y + bounds.height - pixels(mark.up),
                    width: pixels(mark.width),
                    height: pixels(mark.height),
                };
                if let Some(mark) = mark.intersection(&bounds) {
                    fill(renderer, mark);
                }
            }
        }
    } else if underline != Underline::None {
        let thickness = if underline == Underline::Double {
            1.0
        } else {
            1.5
        };
        line(renderer, bounds.y + bounds.height - 2.0, thickness);
        if underline == Underline::Double {
            line(renderer, bounds.y + bounds.height - 4.0, 1.0);
        }
    }
    if strikethrough {
        line(renderer, bounds.y + bounds.height * 0.52, 1.0);
    }
    if overline {
        line(renderer, bounds.y, 1.0);
    }
}

fn map_iced_modifiers(modifiers: keyboard::Modifiers) -> KeyModifiers {
    KeyModifiers {
        shift: modifiers.shift(),
        alt: modifiers.alt(),
        control: modifiers.control(),
        super_key: modifiers.logo(),
        caps_lock: modifiers.contains(keyboard::Modifiers::CAPS_LOCK),
    }
}

/// Whether the key iced reports as Alt is a Mac's Option on a keyboard layout
/// where it types further characters.
///
/// The keyboard decides, not the device the terminal runs on: its program is
/// told of Alt only where Alt is meant.
fn option_types() -> bool {
    !iced_winit::option_key::is_alt()
}

/// The modifiers of a key that typed a character with Option: none that went
/// into the character. A program with the kitty protocol would otherwise be
/// told of Option+8 instead of the `{`. With Control or Command the key is a
/// chord, and Option part of it.
fn without_option(modifiers: KeyModifiers) -> KeyModifiers {
    if !modifiers.alt || modifiers.control || modifiers.super_key {
        return modifiers;
    }
    KeyModifiers {
        alt: false,
        shift: false,
        ..modifiers
    }
}

/// The modifiers a key came up with, as its press reported them: a release
/// carries no text to tell whether Option typed with it.
fn release_modifiers(
    modified_key: &keyboard::Key,
    modifiers: keyboard::Modifiers,
    option_types: bool,
) -> KeyModifiers {
    let modifiers = map_iced_modifiers(modifiers);
    // Space is a character to iced, too.
    let types = matches!(modified_key, keyboard::Key::Character(_));
    if option_types && types {
        without_option(modifiers)
    } else {
        modifiers
    }
}

/// The press iced reported, as the encoder takes it. Where Option types, it
/// chose the text and is no modifier of it; with a key that types nothing,
/// such as an arrow or Backspace, it is Alt on every layout.
fn key_press(
    key: &keyboard::Key,
    modified_key: &keyboard::Key,
    physical_key: keyboard::key::Physical,
    modifiers: keyboard::Modifiers,
    text: Option<&str>,
    repeat: bool,
    option_types: bool,
) -> KeyInput {
    let text = key_text(text, modified_key);
    let modifiers = map_iced_modifiers(modifiers);
    KeyInput {
        action: if repeat {
            KeyAction::Repeat
        } else {
            KeyAction::Press
        },
        key: map_iced_key(key, modified_key, physical_key),
        modifiers: if option_types && text.is_some() {
            without_option(modifiers)
        } else {
            modifiers
        },
        text,
        unshifted_codepoint: character_from_key(key),
    }
}

/// The release iced reported, naming the key its press named.
fn key_release(
    key: &keyboard::Key,
    modified_key: &keyboard::Key,
    physical_key: keyboard::key::Physical,
    modifiers: keyboard::Modifiers,
    option_types: bool,
) -> KeyInput {
    KeyInput {
        action: KeyAction::Release,
        key: map_iced_key(key, modified_key, physical_key),
        modifiers: release_modifiers(modified_key, modifiers, option_types),
        text: None,
        unshifted_codepoint: character_from_key(key),
    }
}

/// The text a key press hands the encoder: what the key types without Ctrl.
///
/// Winit's text carries Ctrl's effect, so Ctrl+C types U+0003. Ghostty's
/// encoder makes control characters itself, from the key and its modifiers,
/// but it reads a one-byte text before the key, and U+0003 is not a character
/// it knows how to control: it falls back to `CSI 3;5u`, which no line
/// discipline turns into SIGINT. So a lone control character is replaced by
/// the key's own text, as Ghostty's GTK and macOS front ends do. Enter, Tab,
/// Escape and Backspace type control characters even without Ctrl; they hand
/// over no text, and the encoder names them from the key alone.
///
/// U+007F is one of them: macOS types it for Backspace and Linux for Ctrl+8.
/// As text it would make Option+Backspace delete a character, not a word, in a
/// program with the kitty protocol. The C1 controls, U+0080 to U+009F, are no
/// key's text either, and a program could read one as the start of a sequence.
fn key_text(text: Option<&str>, modified_key: &keyboard::Key) -> Option<String> {
    let text = text?;
    let mut characters = text.chars();
    let lone_control =
        characters.next().is_some_and(char::is_control) && characters.next().is_none();
    if !lone_control {
        return Some(text.to_owned());
    }
    match modified_key {
        keyboard::Key::Character(typed) if !typed.chars().any(char::is_control) => {
            Some(typed.to_string())
        }
        _ => None,
    }
}

fn character_from_key(key: &keyboard::Key) -> Option<char> {
    let keyboard::Key::Character(text) = key else {
        return None;
    };
    let mut characters = text.chars();
    let character = characters.next()?;
    characters.next().is_none().then_some(character)
}

/// The key a press names to the encoder: when the active layout types a
/// non-Latin character, the key a US layout has in the same place.
///
/// Ghostty's encoder turns Ctrl and a key into a control character by the
/// key's US name, so on a Russian layout Ctrl+С is Ctrl+C - SIGINT - and Ctrl+Ъ
/// is Ctrl+] - GS - as they are in Ghostty's own front ends. The press still
/// carries the layout's own text and unshifted character, so a child reading
/// the kitty protocol sees `с`, and `c` as its base-layout key when it asks for
/// alternates.
///
/// `key` is what the key types with no modifier at all, Num Lock included, so
/// what a keypad key does now is in `modified_key`.
fn map_iced_key(
    key: &keyboard::Key,
    modified_key: &keyboard::Key,
    physical_key: keyboard::key::Physical,
) -> TerminalKey {
    if let Some(keypad) = keypad_key(modified_key, physical_key) {
        return TerminalKey::Keypad(keypad);
    }
    if let Some(modifier) = modifier_key(key, physical_key) {
        return TerminalKey::Modifier(modifier);
    }
    match key.as_ref() {
        keyboard::Key::Character(text) => key
            .to_latin(physical_key)
            .or_else(|| us_punctuation(physical_key))
            .or_else(|| text.chars().next())
            .map_or(TerminalKey::Unidentified, TerminalKey::Character),
        keyboard::Key::Named(named) => match named {
            keyboard::key::Named::Backspace => TerminalKey::Backspace,
            keyboard::key::Named::Enter => TerminalKey::Enter,
            keyboard::key::Named::Tab => TerminalKey::Tab,
            keyboard::key::Named::Escape => TerminalKey::Escape,
            keyboard::key::Named::Delete => TerminalKey::Delete,
            keyboard::key::Named::Insert => TerminalKey::Insert,
            keyboard::key::Named::Home => TerminalKey::Home,
            keyboard::key::Named::End => TerminalKey::End,
            keyboard::key::Named::PageUp => TerminalKey::PageUp,
            keyboard::key::Named::PageDown => TerminalKey::PageDown,
            keyboard::key::Named::ArrowUp => TerminalKey::ArrowUp,
            keyboard::key::Named::ArrowDown => TerminalKey::ArrowDown,
            keyboard::key::Named::ArrowLeft => TerminalKey::ArrowLeft,
            keyboard::key::Named::ArrowRight => TerminalKey::ArrowRight,
            keyboard::key::Named::F1 => TerminalKey::Function(1),
            keyboard::key::Named::F2 => TerminalKey::Function(2),
            keyboard::key::Named::F3 => TerminalKey::Function(3),
            keyboard::key::Named::F4 => TerminalKey::Function(4),
            keyboard::key::Named::F5 => TerminalKey::Function(5),
            keyboard::key::Named::F6 => TerminalKey::Function(6),
            keyboard::key::Named::F7 => TerminalKey::Function(7),
            keyboard::key::Named::F8 => TerminalKey::Function(8),
            keyboard::key::Named::F9 => TerminalKey::Function(9),
            keyboard::key::Named::F10 => TerminalKey::Function(10),
            keyboard::key::Named::F11 => TerminalKey::Function(11),
            keyboard::key::Named::F12 => TerminalKey::Function(12),
            keyboard::key::Named::F13 => TerminalKey::Function(13),
            keyboard::key::Named::F14 => TerminalKey::Function(14),
            keyboard::key::Named::F15 => TerminalKey::Function(15),
            keyboard::key::Named::F16 => TerminalKey::Function(16),
            keyboard::key::Named::F17 => TerminalKey::Function(17),
            keyboard::key::Named::F18 => TerminalKey::Function(18),
            keyboard::key::Named::F19 => TerminalKey::Function(19),
            keyboard::key::Named::F20 => TerminalKey::Function(20),
            keyboard::key::Named::F21 => TerminalKey::Function(21),
            keyboard::key::Named::F22 => TerminalKey::Function(22),
            keyboard::key::Named::F23 => TerminalKey::Function(23),
            keyboard::key::Named::F24 => TerminalKey::Function(24),
            keyboard::key::Named::F25 => TerminalKey::Function(25),
            _ => TerminalKey::Unidentified,
        },
        keyboard::Key::Unidentified => TerminalKey::Unidentified,
    }
}

/// The keypad key at this place on the keyboard, if it is one. A key the layout
/// gives another use, as some do the whole keypad, is left to what it types.
fn keypad_key(
    modified_key: &keyboard::Key,
    physical_key: keyboard::key::Physical,
) -> Option<KeypadKey> {
    use keyboard::key::{Code, Named};

    let keyboard::key::Physical::Code(code) = physical_key else {
        return None;
    };
    if !matches!(
        code,
        Code::Numpad0
            | Code::Numpad1
            | Code::Numpad2
            | Code::Numpad3
            | Code::Numpad4
            | Code::Numpad5
            | Code::Numpad6
            | Code::Numpad7
            | Code::Numpad8
            | Code::Numpad9
            | Code::NumpadAdd
            | Code::NumpadComma
            | Code::NumpadDecimal
            | Code::NumpadDivide
            | Code::NumpadEnter
            | Code::NumpadEqual
            | Code::NumpadMultiply
            | Code::NumpadStar
            | Code::NumpadSubtract
    ) {
        return None;
    }
    Some(match modified_key.as_ref() {
        keyboard::Key::Character(text) => {
            let mut characters = text.chars();
            let character = characters.next().filter(|_| characters.next().is_none())?;
            match character {
                '0'..='9' => KeypadKey::Digit(character as u8 - b'0'),
                '.' => KeypadKey::Decimal,
                ',' => KeypadKey::Separator,
                '/' => KeypadKey::Divide,
                '*' => KeypadKey::Multiply,
                '-' => KeypadKey::Subtract,
                '+' => KeypadKey::Add,
                '=' => KeypadKey::Equal,
                _ => return None,
            }
        }
        keyboard::Key::Named(named) => match named {
            Named::Enter => KeypadKey::Enter,
            Named::Insert => KeypadKey::Insert,
            Named::Delete => KeypadKey::Delete,
            Named::Home => KeypadKey::Home,
            Named::End => KeypadKey::End,
            Named::PageUp => KeypadKey::PageUp,
            Named::PageDown => KeypadKey::PageDown,
            Named::ArrowUp => KeypadKey::ArrowUp,
            Named::ArrowDown => KeypadKey::ArrowDown,
            Named::ArrowLeft => KeypadKey::ArrowLeft,
            Named::ArrowRight => KeypadKey::ArrowRight,
            _ => return None,
        },
        // No toolkit name exists for what the middle key does without Num Lock.
        keyboard::Key::Unidentified => (code == Code::Numpad5).then_some(KeypadKey::Begin)?,
    })
}

/// The modifier a key is. The layout decides which modifier, as when it makes
/// Caps Lock a Control, and the key's place which of the pair.
fn modifier_key(key: &keyboard::Key, physical_key: keyboard::key::Physical) -> Option<ModifierKey> {
    use keyboard::key::{Code, Named, Physical};

    let keyboard::Key::Named(named) = key else {
        return None;
    };
    let right = matches!(
        physical_key,
        Physical::Code(Code::ShiftRight | Code::ControlRight | Code::AltRight | Code::SuperRight)
    );
    Some(match (named, right) {
        (Named::Shift, false) => ModifierKey::ShiftLeft,
        (Named::Shift, true) => ModifierKey::ShiftRight,
        (Named::Control, false) => ModifierKey::ControlLeft,
        (Named::Control, true) => ModifierKey::ControlRight,
        (Named::Alt, false) => ModifierKey::AltLeft,
        (Named::Alt, true) => ModifierKey::AltRight,
        (Named::Super | Named::Meta, false) => ModifierKey::SuperLeft,
        (Named::Super | Named::Meta, true) => ModifierKey::SuperRight,
        (Named::CapsLock, _) => ModifierKey::CapsLock,
        (Named::NumLock, _) => ModifierKey::NumLock,
        (Named::ScrollLock, _) => ModifierKey::ScrollLock,
        _ => return None,
    })
}

/// What a US layout's punctuation key types unshifted, the part of the
/// writing-system keys iced's `Key::to_latin` leaves out.
fn us_punctuation(physical_key: keyboard::key::Physical) -> Option<char> {
    use keyboard::key::Code;

    let keyboard::key::Physical::Code(code) = physical_key else {
        return None;
    };
    Some(match code {
        Code::Backquote => '`',
        Code::Minus => '-',
        Code::Equal => '=',
        Code::BracketLeft => '[',
        Code::BracketRight => ']',
        Code::Backslash => '\\',
        Code::Semicolon => ';',
        Code::Quote => '\'',
        Code::Comma => ',',
        Code::Period => '.',
        Code::Slash => '/',
        _ => return None,
    })
}

fn map_iced_button(button: IcedMouseButton) -> MouseButton {
    match button {
        IcedMouseButton::Left => MouseButton::Left,
        IcedMouseButton::Right => MouseButton::Right,
        IcedMouseButton::Middle => MouseButton::Middle,
        IcedMouseButton::Back => MouseButton::Back,
        IcedMouseButton::Forward => MouseButton::Forward,
        IcedMouseButton::Other(number) => MouseButton::Other(number),
    }
}

/// A viewport move applied to this terminal instead of being encoded and sent
/// to the child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewportScroll {
    Lines(isize),
    /// By this many shell prompts.
    Prompts(isize),
    Row(u64),
    Top,
    Bottom,
}

impl ViewportScroll {
    fn apply(self, handle: &TerminalSurface) -> Result<(), TerminalSendError> {
        match self {
            Self::Lines(delta) => handle.scroll_lines(delta),
            Self::Prompts(delta) => handle.scroll_prompts(delta),
            Self::Row(row) => handle.scroll_to_row(row),
            Self::Top => handle.scroll_to_top(),
            Self::Bottom => handle.scroll_to_bottom(),
        }
    }
}

/// One wheel event's vertical travel, in the unit the device that produced it
/// actually measures.
///
/// A wheel and a trackpad are not the same gesture wearing different numbers:
/// one counts detents, the other measures a finger. Keeping them apart here is
/// what lets the viewport give a detent a useful size without also stretching
/// a trackpad's real distance.
#[derive(Clone, Copy, Debug, PartialEq)]
enum WheelTravel {
    /// Notches of a discrete wheel, each scaled by the configured scroll speed.
    Notches(f32),
    /// A trackpad's distance, already divided down to rows of the grid.
    Rows(f32),
}

/// What one wheel event does to a terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WheelEffect {
    /// The gesture has not accumulated a whole line yet.
    Idle,
    /// A viewport move, safe to fold into the rest of the frame.
    Viewport(isize),
    /// One mouse report per notch, in gesture order, for a child that asked
    /// to read the wheel itself.
    Report { button: MouseButton, notches: u32 },
    /// Arrow-key presses, in gesture order, for an alternate-screen
    /// application that has no scrollback to move. One press per row the
    /// gesture asked for, so the cursor covers the same distance the
    /// scrollback viewport would have.
    Keys { key: TerminalKey, presses: u32 },
}

/// The viewport move a key press performs instead of reaching the child, if
/// any.
///
/// A page step keeps one row of overlap so the eye can stitch the two screens
/// together, the way a pager's own paging does. With Ctrl as well, the page
/// keys go from one shell prompt to the next. Any further modifier belongs to
/// the child: those are chords applications bind themselves.
fn viewport_scroll(
    key: &keyboard::Key,
    modifiers: keyboard::Modifiers,
    rows: u16,
) -> Option<ViewportScroll> {
    if !modifiers.shift() || modifiers.alt() || modifiers.logo() {
        return None;
    }
    if modifiers.control() {
        return match key.as_ref() {
            keyboard::Key::Named(keyboard::key::Named::PageUp) => Some(ViewportScroll::Prompts(-1)),
            keyboard::Key::Named(keyboard::key::Named::PageDown) => {
                Some(ViewportScroll::Prompts(1))
            }
            _ => None,
        };
    }
    let page = rows.saturating_sub(1).max(1) as isize;
    match key.as_ref() {
        keyboard::Key::Named(keyboard::key::Named::PageUp) => Some(ViewportScroll::Lines(-page)),
        keyboard::Key::Named(keyboard::key::Named::PageDown) => Some(ViewportScroll::Lines(page)),
        keyboard::Key::Named(keyboard::key::Named::Home) => Some(ViewportScroll::Top),
        keyboard::Key::Named(keyboard::key::Named::End) => Some(ViewportScroll::Bottom),
        _ => None,
    }
}

/// The clipboard action a key press performs here instead of reaching the
/// child, if any.
///
/// The shift is what makes these the terminal's own: the unshifted chords are
/// the child's, where Ctrl+C interrupts the foreground job and Ctrl+V quotes
/// the next character. Any further modifier belongs to the child for the same
/// reason [`viewport_scroll`] hands one back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClipboardChord {
    Copy,
    Paste,
}

/// Ctrl+Shift+C and Ctrl+Shift+V, or Command+C and Command+V on macOS, by
/// the Latin key in their place so the chords survive a switch to a
/// non-Latin layout. Shift+Insert pastes on Linux, as it does on X11 and
/// Wayland.
fn clipboard_chord(
    key: &keyboard::Key,
    physical_key: keyboard::key::Physical,
    modifiers: keyboard::Modifiers,
) -> Option<ClipboardChord> {
    #[cfg(target_os = "linux")]
    {
        if key.as_ref() == keyboard::Key::Named(keyboard::key::Named::Insert)
            && modifiers.shift()
            && !modifiers.control()
            && !modifiers.alt()
            && !modifiers.logo()
        {
            return Some(ClipboardChord::Paste);
        }
        if !modifiers.control() || !modifiers.shift() || modifiers.alt() || modifiers.logo() {
            return None;
        }
    }
    // Command is the application's, never the child's, so it needs no Shift
    // to set these apart from the child's Control chords.
    #[cfg(target_os = "macos")]
    if !modifiers.logo() || modifiers.control() || modifiers.shift() || modifiers.alt() {
        return None;
    }
    // iced reports the key without modifiers, but a capital costs nothing to
    // fold.
    match key.to_latin(physical_key)?.to_ascii_lowercase() {
        'c' => Some(ClipboardChord::Copy),
        'v' => Some(ClipboardChord::Paste),
        _ => None,
    }
}

/// Whether this press is the Ctrl+V an agent CLI binds to pasting an image,
/// sent to a program that may be one: a line editor on the primary screen
/// that takes bracketed pastes. An editor on the alternate screen, such as
/// Vim, means its own Ctrl+V, and a repeat belongs to whoever took the press.
/// The key is matched by the Latin key in its place, as [`clipboard_chord`]
/// reads its chords.
fn holds_for_an_image(
    key: &keyboard::Key,
    physical_key: keyboard::key::Physical,
    modifiers: keyboard::Modifiers,
    repeat: bool,
    scroll: ScrollSnapshot,
) -> bool {
    !repeat
        && scroll.bracketed_paste
        && !scroll.alternate_screen
        && control_letter(key, physical_key, modifiers, 'v')
}

fn control_letter(
    key: &keyboard::Key,
    physical_key: keyboard::key::Physical,
    modifiers: keyboard::Modifiers,
    letter: char,
) -> bool {
    modifiers.control()
        && !modifiers.shift()
        && !modifiers.alt()
        && !modifiers.logo()
        && key
            .to_latin(physical_key)
            .is_some_and(|latin| latin.eq_ignore_ascii_case(&letter))
}

/// Whether a click with these modifiers held opens the link under it:
/// Ctrl+click on Linux and Command+click on macOS, as their terminals do.
fn opens_links(modifiers: &KeyModifiers) -> bool {
    if cfg!(target_os = "macos") {
        modifiers.super_key
    } else {
        modifiers.control
    }
}

/// Whether a key press types or does something in the program, as opposed to a
/// modifier or a media key, which leaves the view where the reader put it.
fn produces_input(input: &KeyInput) -> bool {
    input.text.is_some()
        || !matches!(
            input.key,
            TerminalKey::Unidentified | TerminalKey::Modifier(_)
        )
}

/// Whether a key event with these modifiers goes to the program in the
/// terminal. On macOS a Command chord belongs to the application, as in every
/// macOS terminal: one the workspace leaves unbound is left uncaptured, so it
/// neither types its letter nor reaches the program.
fn reaches_the_child(modifiers: keyboard::Modifiers) -> bool {
    #[cfg(target_os = "macos")]
    return !modifiers.logo();
    #[cfg(target_os = "linux")]
    {
        let _ = modifiers;
        true
    }
}

fn is_plain_enter(key: &keyboard::Key, modifiers: keyboard::Modifiers) -> bool {
    matches!(
        key.as_ref(),
        keyboard::Key::Named(keyboard::key::Named::Enter)
    ) && !(modifiers.shift() || modifiers.control() || modifiers.alt() || modifiers.logo())
}

fn is_escape(key: &keyboard::Key) -> bool {
    matches!(
        key.as_ref(),
        keyboard::Key::Named(keyboard::key::Named::Escape)
    )
}

#[cfg(test)]
mod tests;

//! The terminal worker's Ghostty capture: converts the emulator's
//! thread-confined render state into owned [`RenderSnapshot`]s.
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use ghostty_vt::{
    RenderState, Terminal,
    render::{CellIterator, CursorVisualStyle, Dirty, RowId, RowIterator},
    screen::{Cell as GhosttyCell, Row as GhosttyRow},
    style::{Palette, RgbColor as GhosttyRgb, StyleColor, Underline as GhosttyUnderline},
    terminal::{Mode, Point, PointCoordinate, TrackedGridRef},
};

use crate::terminal::{
    CellSnapshot, CellStyle, CellText, CursorShape, CursorSnapshot, HyperlinkSpan, LegibleInk,
    RenderSnapshot, Rgb, RowSnapshot, ScrollSnapshot, TerminalMinimumContrast, Underline,
};

fn own_rgb(value: GhosttyRgb) -> Rgb {
    Rgb {
        red: value.r,
        green: value.g,
        blue: value.b,
    }
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

#[inline]
fn fnv_u64(hash: u64, value: u64) -> u64 {
    (hash ^ value).wrapping_mul(FNV_PRIME)
}

fn hash_raw_cells(cells: &[GhosttyCell]) -> u64 {
    let mut hash = FNV_OFFSET;
    for cell in cells {
        hash = fnv_u64(hash, cell.raw_bits());
    }
    hash
}

fn hash_row_content(wrapped: bool, cells: &[CellSnapshot], hyperlinks: &[HyperlinkSpan]) -> u64 {
    let mut hash = fnv_u64(FNV_OFFSET, u64::from(wrapped));
    hash = fnv_u64(hash, cells.len() as u64);
    for cell in cells {
        let packed_attrs = u64::from(cell.foreground.red)
            | (u64::from(cell.foreground.green) << 8)
            | (u64::from(cell.foreground.blue) << 16)
            | (u64::from(cell.background.red) << 24)
            | (u64::from(cell.background.green) << 32)
            | (u64::from(cell.background.blue) << 40)
            | (u64::from(cell.style.bold) << 48)
            | (u64::from(cell.style.italic) << 49)
            | (u64::from(cell.style.faint) << 50)
            | (u64::from(cell.style.blink) << 51)
            | (u64::from(cell.style.invisible) << 52)
            | (u64::from(cell.style.strikethrough) << 53)
            | (u64::from(cell.style.overline) << 54)
            | ((cell.style.underline as u64) << 55);
        hash = fnv_u64(hash, packed_attrs);
        let bytes = cell.text.as_str().as_bytes();
        hash = fnv_u64(hash, bytes.len() as u64);
        for &byte in bytes {
            hash = fnv_u64(hash, u64::from(byte));
        }
    }
    hash = fnv_u64(hash, hyperlinks.len() as u64);
    for span in hyperlinks {
        hash = fnv_u64(hash, (u64::from(span.start) << 16) | u64::from(span.end));
        for &byte in span.uri.as_bytes() {
            hash = fnv_u64(hash, u64::from(byte));
        }
    }
    hash
}

#[inline]
fn resolve_style_color(
    value: StyleColor,
    palette: &[GhosttyRgb; 256],
    default: GhosttyRgb,
) -> GhosttyRgb {
    match value {
        StyleColor::None => default,
        StyleColor::Rgb(rgb) => rgb,
        StyleColor::Palette(index) => palette[usize::from(index.0)],
    }
}

#[derive(Clone)]
struct PreviousRowMeta {
    id: RowId,
    raw_row: Option<GhosttyRow>,
    /// Populated only for unstyled, non-grapheme, non-hyperlink rows where
    /// the raw cells + global colors + contrast completely determine the
    /// rendered `RowSnapshot`, allowing shifted-row reuse with zero per-cell
    /// FFI calls.
    raw_cells: Option<Arc<[GhosttyCell]>>,
    raw_cells_hash: u64,
    content_hash: u64,
}

impl PreviousRowMeta {
    fn empty() -> Self {
        Self {
            id: RowId::default(),
            raw_row: None,
            raw_cells: None,
            raw_cells_hash: 0,
            content_hash: 0,
        }
    }
}

pub(crate) struct VisualResources {
    render_state: RenderState,
    rows: RowIterator,
    cells: CellIterator,
    previous: Option<Arc<RenderSnapshot>>,
    previous_rows: Vec<PreviousRowMeta>,
    previous_palette: Option<[GhosttyRgb; 256]>,
    published_minimum_contrast: TerminalMinimumContrast,
    /// Reused across every cell of every capture. Ghostty appends the cluster
    /// to a caller-provided `String`; owning one keeps the per-cell cost at a
    /// memcpy into `CellText` instead of an allocate-and-free pair.
    grapheme_scratch: String,
    hyperlink_scratch: Vec<u8>,
    /// Reused while rebuilding a dirty row so rows whose resolved contents match
    /// `previous` reuse their existing `Arc<RowSnapshot>` with zero allocation.
    cells_scratch: Vec<CellSnapshot>,
    hyperlinks_scratch: Vec<HyperlinkSpan>,
    /// Rows the history has dropped, which the terminal itself doesn't count.
    pruned: u64,
}

impl VisualResources {
    pub(crate) fn new() -> Result<Self, ghostty_vt::Error> {
        Ok(Self {
            render_state: RenderState::new()?,
            rows: RowIterator::new()?,
            cells: CellIterator::new()?,
            previous: None,
            previous_rows: Vec::new(),
            previous_palette: None,
            published_minimum_contrast: TerminalMinimumContrast::default(),
            grapheme_scratch: String::new(),
            hyperlink_scratch: vec![0; 4096],
            cells_scratch: Vec::new(),
            hyperlinks_scratch: Vec::new(),
            pruned: 0,
        })
    }

    pub(super) fn set_pruned(&mut self, pruned: u64) {
        self.pruned = pruned;
    }

    /// Converts Ghostty's thread-confined view into fully owned, immutable data.
    /// Both layers of Ghostty damage are cleared only after their data is copied.
    pub(crate) fn capture(
        &mut self,
        terminal: &Terminal<'static>,
        generation: u64,
        force: bool,
        activity: Option<crate::model::TerminalOutputActivity>,
        minimum_contrast: TerminalMinimumContrast,
    ) -> Result<Option<Arc<RenderSnapshot>>, ghostty_vt::Error> {
        let scrollbar = terminal.scrollbar()?;
        let scroll = ScrollSnapshot {
            total: scrollbar.total,
            offset: scrollbar.offset,
            len: scrollbar.len,
            alternate_screen: terminal.active_screen()? == ghostty_vt::screen::Screen::Alternate,
            mouse_tracking: terminal.is_mouse_tracking()?,
            bracketed_paste: terminal.mode(ghostty_vt::terminal::Mode::BRACKETED_PASTE)?,
            pruned: self.pruned,
        };
        let snapshot = self.render_state.update(terminal)?;
        let damage = snapshot.dirty()?;
        let mut should_publish = damage != Dirty::Clean
            || force
            || self
                .previous
                .as_ref()
                .is_some_and(|previous| previous.activity != activity || previous.scroll != scroll);

        let columns = snapshot.cols()?;
        let rows = snapshot.rows()?;
        let colors = snapshot.colors()?;
        let foreground = own_rgb(colors.foreground);
        let background = own_rgb(colors.background);
        let contrast_changed = self.published_minimum_contrast != minimum_contrast;
        // Ghostty reports no damage for other default colors, nor for what
        // leaves reverse video, though every row was resolved with them.
        let colors_changed = self.previous.as_ref().is_some_and(|previous| {
            previous.foreground != foreground || previous.background != background
        }) || self
            .previous_palette
            .as_ref()
            .is_some_and(|previous| *previous != colors.palette);
        let rebuild_all = force
            || contrast_changed
            || colors_changed
            || damage == Dirty::Full
            || self
                .previous
                .as_ref()
                .is_none_or(|previous| previous.columns != columns || previous.rows != rows);
        should_publish |= contrast_changed || colors_changed;

        let row_count = usize::from(rows);
        let (mut lines, mut next_rows_meta) = if rebuild_all {
            (Vec::with_capacity(row_count), Vec::with_capacity(row_count))
        } else {
            let lines = self
                .previous
                .as_ref()
                .map(|previous| previous.lines.as_ref().to_vec())
                .unwrap_or_default();
            let mut meta = self.previous_rows.clone();
            meta.resize_with(row_count, PreviousRowMeta::empty);
            (lines, meta)
        };

        let previous_same_dims = self
            .previous
            .as_ref()
            .filter(|previous| previous.columns == columns && previous.rows == rows);
        let previous_rows = &self.previous_rows;
        let can_reuse_raw_unstyled = !force
            && !contrast_changed
            && !colors_changed
            && previous_same_dims.is_some_and(|previous| {
                previous.scroll.alternate_screen == scroll.alternate_screen
                    && previous_rows.len() == previous.lines.len()
            });

        let mut row_iteration = self.rows.update(&snapshot)?;
        let mut row_index = 0usize;
        let mut ink = LegibleInk::new(minimum_contrast);
        let (default_blank_fg, default_blank_faint) =
            ink.ink("", foreground, background, false, false);
        let default_blank_cell = CellSnapshot {
            text: CellText::default(),
            foreground: default_blank_fg,
            background,
            style: CellStyle {
                faint: default_blank_faint,
                ..CellStyle::default()
            },
        };
        let mut known_blank_raw: Option<GhosttyCell> = None;
        let mut last_scroll_delta: Option<isize> = None;
        let local_host = std::cell::OnceCell::new();
        while let Some(row) = row_iteration.next() {
            let row_dirty = row.dirty()?;
            should_publish |= row_dirty;
            if rebuild_all || row_dirty {
                let raw_row = row.raw_row()?;
                let row_flags = raw_row.flags()?;
                let row_id = row.id()?;
                let cells_raw = row.cells_raw()?;
                let unstyled_fast =
                    !row_flags.styled && !row_flags.grapheme && !row_flags.hyperlink;
                let raw_hash = if unstyled_fast {
                    hash_raw_cells(cells_raw)
                } else {
                    0
                };

                if unstyled_fast
                    && can_reuse_raw_unstyled
                    && let Some(previous) = previous_same_dims
                    && let Some(prev_idx) = find_reusable_unstyled_row(
                        row_index,
                        row_id,
                        raw_row,
                        cells_raw,
                        raw_hash,
                        last_scroll_delta,
                        previous_rows,
                    )
                {
                    if prev_idx != row_index {
                        last_scroll_delta = Some(prev_idx as isize - row_index as isize);
                    }
                    let line = Arc::clone(&previous.lines[prev_idx]);
                    let meta = PreviousRowMeta {
                        id: row_id,
                        raw_row: Some(raw_row),
                        raw_cells: previous_rows[prev_idx].raw_cells.clone(),
                        raw_cells_hash: raw_hash,
                        content_hash: previous_rows[prev_idx].content_hash,
                    };
                    if rebuild_all {
                        if row_index < row_count {
                            lines.push(line);
                            next_rows_meta.push(meta);
                        }
                    } else if let Some(existing) = lines.get_mut(row_index) {
                        *existing = line;
                        if let Some(existing_meta) = next_rows_meta.get_mut(row_index) {
                            *existing_meta = meta;
                        }
                    }
                    row.set_dirty(false)?;
                    row_index += 1;
                    continue;
                }

                let mut cell_iteration = self.cells.update(row)?;
                self.cells_scratch.clear();
                self.cells_scratch.reserve(usize::from(columns));
                self.hyperlinks_scratch.clear();
                let mut prev_raw: Option<GhosttyCell> = None;
                let mut iter_next_expected = 0usize;
                for (col_idx, &raw_cell) in cells_raw.iter().enumerate() {
                    if known_blank_raw == Some(raw_cell) {
                        self.cells_scratch.push(default_blank_cell.clone());
                        prev_raw = Some(raw_cell);
                        continue;
                    }
                    if !row_flags.grapheme
                        && !row_flags.hyperlink
                        && prev_raw == Some(raw_cell)
                        && let Some(prev_snapshot) = self.cells_scratch.last()
                    {
                        self.cells_scratch.push(prev_snapshot.clone());
                        continue;
                    }
                    let cell = if iter_next_expected == col_idx {
                        cell_iteration
                            .next()
                            .ok_or(ghostty_vt::Error::InvalidValue)?
                    } else {
                        cell_iteration.select(col_idx as u16)?
                    };
                    iter_next_expected = col_idx + 1;

                    if row_flags.hyperlink && raw_cell.has_hyperlink()? {
                        let column = col_idx as u16;
                        let reference =
                            terminal.grid_ref(ghostty_vt::terminal::Point::Viewport(
                                ghostty_vt::terminal::PointCoordinate {
                                    x: column,
                                    y: row_index as u32,
                                },
                            ))?;
                        let length = match reference.hyperlink_uri(&mut self.hyperlink_scratch) {
                            Err(ghostty_vt::Error::OutOfSpace { required })
                                if required <= 65536 =>
                            {
                                self.hyperlink_scratch.resize(required, 0);
                                reference
                                    .hyperlink_uri(&mut self.hyperlink_scratch)
                                    .unwrap_or(0)
                            }
                            result => result.unwrap_or(0),
                        };
                        if let Ok(uri) = std::str::from_utf8(&self.hyperlink_scratch[..length]) {
                            if let Some(last) = self
                                .hyperlinks_scratch
                                .last_mut()
                                .filter(|last| last.end == column && last.uri == uri)
                            {
                                last.end += 1;
                            } else if !uri.is_empty() {
                                self.hyperlinks_scratch.push(HyperlinkSpan {
                                    start: column,
                                    end: column + 1,
                                    uri: uri.to_owned(),
                                });
                            }
                        }
                    }

                    self.grapheme_scratch.clear();
                    cell.graphemes_utf8(&mut self.grapheme_scratch)?;

                    if !row_flags.styled || !cell.has_styling()? {
                        let cell_bg = if self.grapheme_scratch.is_empty() {
                            cell.bg_color()?
                        } else {
                            None
                        };
                        if self.grapheme_scratch.is_empty() && cell_bg.is_none() {
                            if known_blank_raw.is_none()
                                && (!row_flags.hyperlink || !raw_cell.has_hyperlink()?)
                                && raw_cell.wide()? == ghostty_vt::screen::CellWide::Narrow
                            {
                                known_blank_raw = Some(raw_cell);
                            }
                            self.cells_scratch.push(default_blank_cell.clone());
                        } else {
                            let background = own_rgb(cell_bg.unwrap_or(colors.background));
                            let (drawn_foreground, faint) = ink.ink(
                                &self.grapheme_scratch,
                                foreground,
                                background,
                                false,
                                false,
                            );
                            self.cells_scratch.push(CellSnapshot {
                                text: CellText::new(&self.grapheme_scratch),
                                foreground: drawn_foreground,
                                background,
                                style: CellStyle {
                                    faint,
                                    ..CellStyle::default()
                                },
                            });
                        }
                    } else {
                        let style = cell.style()?;
                        let mut cell_foreground =
                            resolve_style_color(style.fg_color, &colors.palette, colors.foreground);
                        let mut cell_background = if self.grapheme_scratch.is_empty() {
                            cell.bg_color()?.unwrap_or(colors.background)
                        } else {
                            resolve_style_color(style.bg_color, &colors.palette, colors.background)
                        };
                        if style.inverse {
                            std::mem::swap(&mut cell_foreground, &mut cell_background);
                        }
                        let themed = themed_text(&style);
                        let background = own_rgb(cell_background);
                        let (drawn_foreground, faint) = ink.ink(
                            &self.grapheme_scratch,
                            own_rgb(cell_foreground),
                            background,
                            themed,
                            style.faint,
                        );
                        self.cells_scratch.push(CellSnapshot {
                            text: CellText::new(&self.grapheme_scratch),
                            foreground: drawn_foreground,
                            background,
                            style: CellStyle {
                                bold: style.bold,
                                italic: style.italic,
                                faint,
                                blink: style.blink,
                                invisible: style.invisible,
                                strikethrough: style.strikethrough,
                                overline: style.overline,
                                underline: map_underline(style.underline),
                            },
                        });
                    }
                    prev_raw = Some(raw_cell);
                }

                localize_file_links(&mut self.hyperlinks_scratch, &local_host);
                let content_hash = hash_row_content(
                    row_flags.wrapped,
                    &self.cells_scratch,
                    &self.hyperlinks_scratch,
                );
                let line = match previous_same_dims.and_then(|previous| {
                    find_reusable_content_row(
                        row_index,
                        row_id,
                        row_flags.wrapped,
                        &self.cells_scratch,
                        &self.hyperlinks_scratch,
                        content_hash,
                        last_scroll_delta,
                        &previous.lines,
                        previous_rows,
                    )
                    .map(|prev_idx| {
                        if prev_idx != row_index {
                            last_scroll_delta = Some(prev_idx as isize - row_index as isize);
                        }
                        Arc::clone(&previous.lines[prev_idx])
                    })
                }) {
                    Some(existing) => existing,
                    None => Arc::new(RowSnapshot {
                        cells: self.cells_scratch.clone(),
                        wrapped: row_flags.wrapped,
                        hyperlinks: std::mem::take(&mut self.hyperlinks_scratch),
                    }),
                };
                let meta = PreviousRowMeta {
                    id: row_id,
                    raw_row: Some(raw_row),
                    raw_cells: unstyled_fast.then(|| Arc::from(cells_raw)),
                    raw_cells_hash: raw_hash,
                    content_hash,
                };
                if rebuild_all {
                    if row_index < row_count {
                        lines.push(line);
                        next_rows_meta.push(meta);
                    }
                } else if let Some(existing) = lines.get_mut(row_index) {
                    *existing = line;
                    if let Some(existing_meta) = next_rows_meta.get_mut(row_index) {
                        *existing_meta = meta;
                    }
                }
            }

            // Global and row damage are independent in Ghostty. Clearing one
            // never clears the other, so every visited row is acknowledged.
            row.set_dirty(false)?;
            row_index += 1;
        }

        if rebuild_all {
            // The iterator normally yields exactly `row_count` rows. Preserve the
            // prior defensive defaults if the backend ever yields fewer.
            lines.resize_with(row_count, || Arc::new(RowSnapshot::default()));
            next_rows_meta.resize_with(row_count, PreviousRowMeta::empty);
        }

        snapshot.set_dirty(Dirty::Clean)?;

        if !should_publish {
            return Ok(None);
        }

        // A program that hides the cursor still takes text where it is, and an
        // input method has to know that place.
        let cursor_state = snapshot.cursor_state()?;
        let cursor = cursor_state.viewport.map(|position| CursorSnapshot {
            column: position.x,
            row: position.y,
            shape: map_cursor(cursor_state.visual_style),
            color: own_rgb(colors.cursor.unwrap_or(colors.foreground)),
            visible: cursor_state.visible,
            blinking: cursor_state.blinking,
        });

        let owned = Arc::new(RenderSnapshot {
            generation,
            activity,
            columns,
            rows,
            foreground,
            background,
            cursor,
            scroll,
            lines: Arc::from(lines),
            detached: false,
        });
        self.published_minimum_contrast = minimum_contrast;
        self.previous = Some(Arc::clone(&owned));
        self.previous_rows = next_rows_meta;
        self.previous_palette = Some(colors.palette);
        Ok(Some(owned))
    }

    pub(crate) fn can_reuse_published_rows(
        &self,
        base: &RenderSnapshot,
        minimum_contrast: TerminalMinimumContrast,
    ) -> bool {
        self.published_minimum_contrast == minimum_contrast
            && self
                .previous
                .as_deref()
                .is_some_and(|previous| std::ptr::eq(previous, base))
    }
}

fn find_reusable_unstyled_row(
    row_index: usize,
    row_id: RowId,
    raw_row: GhosttyRow,
    cells_raw: &[GhosttyCell],
    raw_hash: u64,
    last_scroll_delta: Option<isize>,
    previous_rows: &[PreviousRowMeta],
) -> Option<usize> {
    let matches = |idx: usize| -> bool {
        previous_rows.get(idx).is_some_and(|prev| {
            prev.raw_row == Some(raw_row)
                && prev.raw_cells_hash == raw_hash
                && prev.raw_cells.as_deref() == Some(cells_raw)
        })
    };
    if matches(row_index) {
        return Some(row_index);
    }
    if let Some(delta) = last_scroll_delta
        && let Some(shifted) = row_index.checked_add_signed(delta)
        && shifted != row_index
        && matches(shifted)
    {
        return Some(shifted);
    }
    if let Some(idx) = previous_rows.iter().position(|prev| prev.id == row_id)
        && matches(idx)
    {
        return Some(idx);
    }
    previous_rows.iter().enumerate().find_map(|(idx, prev)| {
        (prev.raw_cells_hash == raw_hash
            && prev.raw_row == Some(raw_row)
            && prev.raw_cells.as_deref() == Some(cells_raw))
        .then_some(idx)
    })
}

fn find_reusable_content_row(
    row_index: usize,
    row_id: RowId,
    wrapped: bool,
    cells: &[CellSnapshot],
    hyperlinks: &[HyperlinkSpan],
    content_hash: u64,
    last_scroll_delta: Option<isize>,
    previous_lines: &[Arc<RowSnapshot>],
    previous_rows: &[PreviousRowMeta],
) -> Option<usize> {
    let matches = |idx: usize| -> bool {
        previous_lines.get(idx).is_some_and(|prev| {
            prev.wrapped == wrapped && prev.cells == cells && prev.hyperlinks == hyperlinks
        })
    };
    if matches(row_index) {
        return Some(row_index);
    }
    if previous_rows.len() != previous_lines.len() {
        return None;
    }
    if let Some(delta) = last_scroll_delta
        && let Some(shifted) = row_index.checked_add_signed(delta)
        && shifted != row_index
        && previous_rows
            .get(shifted)
            .is_some_and(|meta| meta.content_hash == content_hash)
        && matches(shifted)
    {
        return Some(shifted);
    }
    if let Some(idx) = previous_rows.iter().position(|meta| meta.id == row_id)
        && previous_rows[idx].content_hash == content_hash
        && matches(idx)
    {
        return Some(idx);
    }
    previous_rows
        .iter()
        .enumerate()
        .find_map(|(idx, meta)| (meta.content_hash == content_hash && matches(idx)).then_some(idx))
}

/// Respells links to this machine's files by its host name in the host-less
/// form, which a snapshot's reader opens as a local path. The terminal host
/// does this because it is the machine the terminal's programs ran on and
/// named; a window attached to a remote device runs on another. Links naming
/// any other host stay as they are, for readers to refuse.
///
/// `local_host` is looked up at most once per capture, and only once a link
/// names a file by host.
fn localize_file_links(
    hyperlinks: &mut [HyperlinkSpan],
    local_host: &std::cell::OnceCell<Option<String>>,
) {
    for span in hyperlinks {
        // Leave every other link unparsed: the common ones are web links and
        // host-less file links.
        let names_host = span
            .uri
            .get(..7)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file://"))
            && !span.uri[7..].starts_with('/');
        if !names_host {
            continue;
        }
        let Ok(mut url) = url::Url::parse(&span.uri) else {
            continue;
        };
        if crate::file_url::localize(&mut url, || {
            local_host
                .get_or_init(crate::file_url::host_name)
                .as_deref()
        }) {
            span.uri = url.into();
        }
    }
}

/// Whether a cell's text is one of the theme's sixteen ANSI colors on the
/// terminal's own background: the theme chose both, so where they are the
/// same color the program did not mean to hide the text. Black on black is
/// a program's choice, and stays hidden.
pub(super) fn themed_text(style: &ghostty_vt::style::Style) -> bool {
    use ghostty_vt::style::StyleColor;
    let (text, ground) = if style.inverse {
        (style.bg_color, style.fg_color)
    } else {
        (style.fg_color, style.bg_color)
    };
    matches!(text, StyleColor::Palette(index) if index.0 < 16) && ground == StyleColor::None
}

fn map_underline(value: GhosttyUnderline) -> Underline {
    match value {
        GhosttyUnderline::None => Underline::None,
        GhosttyUnderline::Single => Underline::Single,
        GhosttyUnderline::Double => Underline::Double,
        GhosttyUnderline::Curly => Underline::Curly,
        GhosttyUnderline::Dotted => Underline::Dotted,
        GhosttyUnderline::Dashed => Underline::Dashed,
        _ => Underline::Single,
    }
}

fn map_cursor(value: CursorVisualStyle) -> CursorShape {
    match value {
        CursorVisualStyle::Bar => CursorShape::Bar,
        CursorVisualStyle::Block => CursorShape::Block,
        CursorVisualStyle::Underline => CursorShape::Underline,
        CursorVisualStyle::BlockHollow => CursorShape::HollowBlock,
        _ => CursorShape::Block,
    }
}

struct ViewportCapture {
    frame: Arc<RenderSnapshot>,
    /// Storage charged to each row, including inline cluster bytes.
    row_bytes: Vec<usize>,
    bytes: usize,
    palette: Palette,
    minimum_contrast: TerminalMinimumContrast,
    history_end: u64,
}

struct CachedViewport {
    capture: ViewportCapture,
    current: bool,
    history: Option<HistorySpan>,
}

impl CachedViewport {
    fn is_current(&self, base: &RenderSnapshot) -> bool {
        self.current && self.capture.frame.generation == base.generation
    }
}

struct HistorySpan {
    first: TrackedGridRef,
    last: TrackedGridRef,
}

impl HistorySpan {
    fn track(terminal: &Terminal<'static>, capture: &ViewportCapture) -> Option<Self> {
        let scroll = capture.frame.scroll;
        let end = scroll.offset + scroll.len;
        // Edits to a wide cell at the top of the active area can also edit
        // its spacer in the newest history row.
        if scroll.alternate_screen
            || scroll.len == 0
            || end >= capture.history_end
            || terminal.has_failed_resize()
            || terminal.mode(Mode::ENABLE_MODE3).ok()?
            || capture.frame.lines.iter().any(|line| has_file_links(line))
        {
            return None;
        }
        let track = |row: u64| {
            terminal
                .track_grid_ref(Point::History(PointCoordinate {
                    x: 0,
                    y: row.try_into().ok()?,
                }))
                .ok()
        };
        Some(Self {
            first: track(scroll.offset)?,
            last: track(end - 1)?,
        })
    }

    fn start(&self, len: u64, history_end: u64) -> Option<u64> {
        let start = u64::from(self.first.history_row().ok()??);
        let last = u64::from(self.last.history_row().ok()??);
        (start + len == last + 1 && last + 1 < history_end).then_some(start)
    }
}

fn has_file_links(line: &RowSnapshot) -> bool {
    // Localized file links may depend on the host name at capture time.
    line.hyperlinks.iter().any(|span| {
        span.uri
            .get(..5)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
    })
}

/// A recent independent viewport. Exact repeats can share the snapshot and
/// overlapping views can share rows. Older history can survive PTY output
/// while Ghostty still tracks the same rows.
#[derive(Default)]
pub(crate) struct ViewportCache {
    window: Option<CachedViewport>,
    last_read: Option<Instant>,
    mode_sequence: PrivateModeSequence,
}

#[derive(Default)]
enum PrivateModeSequence {
    #[default]
    Ground,
    Escape,
    Csi,
    Private {
        parameter: u8,
        changes_columns: bool,
    },
    OtherPrivate,
}

impl PrivateModeSequence {
    /// Tracks DEC private-mode sequences across writes. Without a retained
    /// window only the trailing partial sequence matters; every ESC and
    /// eight-bit CSI restarts the state, so the scan can begin at the last one.
    fn may_change_columns(&mut self, mut bytes: &[u8], retained: bool) -> bool {
        use PrivateModeSequence::*;

        if !retained && let Some(last) = memchr::memrchr2(0x1b, 0x9b, bytes) {
            bytes = &bytes[last..];
        }
        let mut changes_columns = false;
        let mut index = 0;
        while index < bytes.len() {
            // Ground text cannot start a sequence; skip to the next introducer.
            if matches!(self, Ground) {
                let Some(skip) = memchr::memchr2(0x1b, 0x9b, &bytes[index..]) else {
                    break;
                };
                index += skip;
            }
            let byte = bytes[index];
            index += 1;
            *self = match (&*self, byte) {
                (_, 0x1b) => Escape,
                // Ghostty also accepts eight-bit CSI in non-ground states.
                (_, 0x9b) | (Escape, b'[') => Csi,
                (Csi, b'?') => Private {
                    parameter: 0,
                    changes_columns: false,
                },
                // Ghostty executes or ignores these without leaving the CSI.
                (
                    Escape | Csi | Private { .. } | OtherPrivate,
                    0x00..=0x17 | 0x19 | 0x1c..=0x1f | 0x7f,
                ) => {
                    continue;
                }
                (
                    Private {
                        parameter,
                        changes_columns,
                    },
                    b'0'..=b'9',
                ) => Private {
                    parameter: parameter.saturating_mul(10).saturating_add(byte - b'0'),
                    changes_columns: *changes_columns,
                },
                (
                    Private {
                        parameter,
                        changes_columns,
                    },
                    b';',
                ) => Private {
                    parameter: 0,
                    changes_columns: *changes_columns || matches!(parameter, 3 | 40),
                },
                // Restoring a saved DEC mode can also change the width.
                (
                    Private {
                        parameter,
                        changes_columns: seen,
                    },
                    b'h' | b'l' | b'r',
                ) => {
                    changes_columns |= *seen || matches!(parameter, 3 | 40);
                    Ground
                }
                (Private { .. } | OtherPrivate, 0x20..=0x3f) => OtherPrivate,
                _ => Ground,
            };
        }
        changes_columns || matches!(self, Private { .. } | OtherPrivate)
    }
}

impl ViewportCache {
    pub(crate) fn clear(&mut self) {
        self.window = None;
        self.last_read = None;
    }

    pub(crate) fn write_output(&mut self, terminal: &mut Terminal<'static>, bytes: &[u8]) {
        // DECCOLM can reflow history even if a later command in the same
        // write restores the original width. Carry a partial CSI separately
        // from the retained window so it survives a clear or idle expiry.
        let mode_sequence = self
            .mode_sequence
            .may_change_columns(bytes, self.window.is_some());
        let mode3_enabled =
            self.window.is_some() && terminal.mode(Mode::ENABLE_MODE3).unwrap_or(true);
        terminal.vt_write(bytes);
        if let Some(window) = &mut self.window {
            if window.history.is_none()
                || mode_sequence
                || mode3_enabled
                || terminal.mode(Mode::ENABLE_MODE3).unwrap_or(true)
            {
                self.clear();
            } else {
                window.current = false;
            }
        }
    }

    pub(crate) fn expire_idle(&mut self, now: impl FnOnce() -> Instant) -> Option<Duration> {
        const IDLE_RETENTION: Duration = Duration::from_secs(2);
        let delay = (self.last_read? + IDLE_RETENTION).saturating_duration_since(now());
        if delay.is_zero() {
            self.clear();
            None
        } else {
            Some(delay)
        }
    }

    pub(crate) fn capture(
        &mut self,
        terminal: &Terminal<'static>,
        base: &RenderSnapshot,
        offset: Option<u64>,
        rows: u16,
        share_rows: bool,
        reuse_published: bool,
        minimum_contrast: TerminalMinimumContrast,
    ) -> Result<Arc<RenderSnapshot>, ghostty_vt::Error> {
        const MAX_BYTES: usize = 1024 * 1024;
        let rows = rows.clamp(1, 500);
        let previous = self
            .window
            .as_ref()
            .filter(|window| window.capture.minimum_contrast == minimum_contrast);
        let prior_frame = previous
            .filter(|window| window.is_current(base))
            .map(|window| &window.capture.frame);
        if let Some(frame) = prior_frame.filter(|frame| frame.rows == rows)
            && viewport_offset(offset, frame.scroll.total, frame.scroll.len) == frame.scroll.offset
        {
            self.last_read = Some(Instant::now());
            return Ok(Arc::clone(frame));
        }
        let capture = capture_viewport_rows::<true>(
            terminal,
            base,
            offset,
            rows,
            previous,
            reuse_published,
            minimum_contrast,
        )?;
        let covered = prior_frame.is_some_and(|frame| {
            frame.scroll.offset <= capture.frame.scroll.offset
                && frame.scroll.offset + frame.scroll.len
                    >= capture.frame.scroll.offset + capture.frame.scroll.len
        });
        // A single normal-sized window helps multi-client readers without
        // keeping exceptional grids or large OSC links alive on idle workers.
        let frame = Arc::clone(&capture.frame);
        if covered {
            self.last_read = Some(Instant::now());
        } else if capture.bytes <= MAX_BYTES {
            let history = HistorySpan::track(terminal, &capture);
            if share_rows || history.is_some() {
                self.window = Some(CachedViewport {
                    capture,
                    current: true,
                    history,
                });
                self.last_read = Some(Instant::now());
            }
        }
        Ok(frame)
    }
}

fn viewport_offset(offset: Option<u64>, total: u64, len: u64) -> u64 {
    let bottom = total.saturating_sub(len);
    offset.unwrap_or(bottom).min(bottom)
}

/// Reads an independent viewport without moving Ghostty's viewport or consuming
/// its damage. Only the worker thread can borrow the parser; all returned rows
/// own their text, styles and links.
pub(crate) fn capture_viewport(
    terminal: &Terminal<'static>,
    base: &RenderSnapshot,
    offset: Option<u64>,
    rows: u16,
    minimum_contrast: TerminalMinimumContrast,
) -> Result<Arc<RenderSnapshot>, ghostty_vt::Error> {
    capture_viewport_rows::<false>(terminal, base, offset, rows, None, false, minimum_contrast)
        .map(|capture| capture.frame)
}

fn capture_viewport_rows<const RETAIN: bool>(
    terminal: &Terminal<'static>,
    base: &RenderSnapshot,
    offset: Option<u64>,
    rows: u16,
    previous: Option<&CachedViewport>,
    reuse_published: bool,
    minimum_contrast: TerminalMinimumContrast,
) -> Result<ViewportCapture, ghostty_vt::Error> {
    let mut snapshot = base.clone();
    snapshot.columns = terminal.cols()?;
    snapshot.rows = rows.clamp(1, 500);
    snapshot.scroll.total = terminal.total_rows()? as u64;
    snapshot.scroll.mouse_tracking = terminal.is_mouse_tracking()?;
    snapshot.scroll.bracketed_paste = terminal.mode(ghostty_vt::terminal::Mode::BRACKETED_PASTE)?;
    snapshot.scroll.len = u64::from(snapshot.rows).min(snapshot.scroll.total);
    snapshot.scroll.alternate_screen =
        terminal.active_screen()? == ghostty_vt::screen::Screen::Alternate;
    snapshot.scroll.offset = viewport_offset(offset, snapshot.scroll.total, snapshot.scroll.len);
    let history_end = snapshot
        .scroll
        .total
        .saturating_sub(u64::from(terminal.rows()?));
    let palette = terminal.color_palette()?;
    let foreground = terminal.fg_color()?.map(own_rgb).unwrap_or(base.foreground);
    let background = terminal.bg_color()?.map(own_rgb).unwrap_or(base.background);
    snapshot.foreground = foreground;
    snapshot.background = background;
    let color = |value: StyleColor, default| match value {
        StyleColor::None => default,
        StyleColor::Rgb(rgb) => own_rgb(rgb),
        StyleColor::Palette(index) => own_rgb(palette.get(index)),
    };
    let total_viewport_rows = snapshot.scroll.len as usize;
    let mut lines = Vec::with_capacity(total_viewport_rows);
    let previous = previous.and_then(|window| {
        let capture = &window.capture;
        let frame = &capture.frame;
        if frame.columns != snapshot.columns {
            return None;
        }
        let start = if window.is_current(base) {
            frame.scroll.offset
        } else {
            if snapshot.scroll.alternate_screen
                || frame.foreground != foreground
                || frame.background != background
                || capture.palette != palette
                || capture.minimum_contrast != minimum_contrast
            {
                return None;
            }
            window
                .history
                .as_ref()?
                .start(frame.scroll.len, history_end)?
        };
        Some((start, capture))
    });
    // The visible worker has settled its capture before offering the base.
    // Hidden reads may use older metadata, so they always read the parser.
    let reuse_published = reuse_published
        && base.columns == snapshot.columns
        && base.scroll.total == snapshot.scroll.total
        && base.scroll.alternate_screen == snapshot.scroll.alternate_screen
        && base.foreground == foreground
        && base.background == background;

    // Identify cache hits up front so every missing row is resolved in a single
    // page-list walk instead of one walk per row.
    let mut cached_lines: Vec<Option<(Arc<RowSnapshot>, usize)>> = vec![None; total_viewport_rows];
    let mut first_miss: Option<usize> = None;
    let mut last_miss = 0usize;
    for (index, slot) in cached_lines.iter_mut().enumerate() {
        let row = snapshot.scroll.offset + index as u64;
        if RETAIN {
            if let Some((old, bytes)) = previous.and_then(|(start, capture)| {
                let prev_index = row.checked_sub(start)? as usize;
                capture
                    .frame
                    .lines
                    .get(prev_index)
                    .zip(capture.row_bytes.get(prev_index))
            }) {
                *slot = Some((Arc::clone(old), *bytes));
                continue;
            }
            if reuse_published
                && let Some(line) = row
                    .checked_sub(base.scroll.offset)
                    .filter(|&i| i < base.scroll.len)
                    .and_then(|i| base.lines.get(i as usize))
                && line.cells.len() == usize::from(snapshot.columns)
                && !has_file_links(line)
                && !line.cells.iter().any(|cell| {
                    // Ghostty exposes erased-cell backgrounds only in the
                    // rendered view.
                    cell.text.as_str().is_empty() && cell.background != background
                })
            {
                let text_bytes = line.cells.iter().map(|cell| cell.text.as_str().len()).sum();
                *slot = Some((Arc::clone(line), retained_row_bytes(line, text_bytes)));
                continue;
            }
        }
        first_miss.get_or_insert(index);
        last_miss = index;
    }

    let miss_refs = if let Some(first) = first_miss {
        terminal.screen_row_refs(
            snapshot.scroll.offset + first as u64,
            last_miss - first + 1,
            snapshot.columns.saturating_sub(1),
        )?
    } else {
        Vec::new()
    };

    let mut row_bytes = Vec::with_capacity(if RETAIN { total_viewport_rows } else { 0 });
    let mut graphemes = if first_miss.is_some() {
        vec!['\0'; 32]
    } else {
        Vec::new()
    };
    let mut text = String::new();
    let mut uri = if first_miss.is_some() {
        vec![0; 1024]
    } else {
        Vec::new()
    };
    let local_host = std::cell::OnceCell::new();
    let mut ink = LegibleInk::new(minimum_contrast);
    let (default_blank_fg, default_blank_faint) = ink.ink("", foreground, background, false, false);
    let default_blank_cell = CellSnapshot {
        text: CellText::default(),
        foreground: default_blank_fg,
        background,
        style: CellStyle {
            faint: default_blank_faint,
            ..CellStyle::default()
        },
    };
    let mut known_blank_raw: Option<GhosttyCell> = None;

    for (index, cached) in cached_lines.into_iter().enumerate() {
        if let Some((line, bytes)) = cached {
            lines.push(line);
            if RETAIN {
                row_bytes.push(bytes);
            }
            continue;
        }
        let mut cells = Vec::with_capacity(snapshot.columns as usize);
        let mut hyperlinks: Vec<HyperlinkSpan> = Vec::new();
        let mut text_bytes = 0usize;
        let last = &miss_refs[index - first_miss.unwrap()];
        let row_flags = last.row()?.flags()?;
        let mut prev_raw: Option<GhosttyCell> = None;
        for column in 0..snapshot.columns {
            let reference = last.at_column(column)?;
            let raw_cell = reference.cell()?;
            if known_blank_raw == Some(raw_cell) {
                cells.push(default_blank_cell.clone());
                prev_raw = Some(raw_cell);
                continue;
            }
            if !row_flags.grapheme
                && !row_flags.hyperlink
                && prev_raw == Some(raw_cell)
                && let Some(prev_cell) = cells.last()
            {
                let cloned = prev_cell.clone();
                if RETAIN {
                    text_bytes = text_bytes.saturating_add(cloned.text.as_str().len());
                }
                cells.push(cloned);
                continue;
            }

            let cell_has_text = raw_cell.has_text()?;
            let cell_has_styling = row_flags.styled && raw_cell.has_styling()?;
            let cell_has_hyperlink = row_flags.hyperlink && raw_cell.has_hyperlink()?;
            if !cell_has_text && !cell_has_styling {
                if known_blank_raw.is_none()
                    && !cell_has_hyperlink
                    && raw_cell.wide()? == ghostty_vt::screen::CellWide::Narrow
                    && !raw_cell.is_bg_color_only()?
                {
                    known_blank_raw = Some(raw_cell);
                }
                cells.push(default_blank_cell.clone());
            } else {
                text.clear();
                if cell_has_text {
                    if !row_flags.grapheme {
                        if let Some(character) = raw_cell.codepoint()? {
                            text.push(character);
                        }
                    } else {
                        let length = match reference.graphemes(&mut graphemes) {
                            Err(ghostty_vt::Error::OutOfSpace { required }) => {
                                graphemes.resize(required, '\0');
                                reference.graphemes(&mut graphemes)?
                            }
                            result => result?,
                        };
                        text.extend(&graphemes[..length]);
                    }
                    if RETAIN {
                        text_bytes = text_bytes.saturating_add(text.len());
                    }
                }
                if !cell_has_styling {
                    let (drawn_foreground, faint) =
                        ink.ink(&text, foreground, background, false, false);
                    cells.push(CellSnapshot {
                        text: CellText::new(&text),
                        foreground: drawn_foreground,
                        background,
                        style: CellStyle {
                            faint,
                            ..CellStyle::default()
                        },
                    });
                } else {
                    let style = reference.style()?;
                    let mut fg = color(style.fg_color, foreground);
                    let mut bg = color(style.bg_color, background);
                    if style.inverse {
                        std::mem::swap(&mut fg, &mut bg);
                    }
                    let (drawn_foreground, faint) =
                        ink.ink(&text, fg, bg, themed_text(&style), style.faint);
                    cells.push(CellSnapshot {
                        text: CellText::new(&text),
                        foreground: drawn_foreground,
                        background: bg,
                        style: CellStyle {
                            bold: style.bold,
                            italic: style.italic,
                            faint,
                            blink: style.blink,
                            invisible: style.invisible,
                            strikethrough: style.strikethrough,
                            overline: style.overline,
                            underline: map_underline(style.underline),
                        },
                    });
                }
            }
            if cell_has_hyperlink {
                let length = match reference.hyperlink_uri(&mut uri) {
                    Err(ghostty_vt::Error::OutOfSpace { required }) if required <= 65536 => {
                        uri.resize(required, 0);
                        reference.hyperlink_uri(&mut uri)?
                    }
                    result => result.unwrap_or(0),
                };
                if let Ok(link) = std::str::from_utf8(&uri[..length])
                    && !link.is_empty()
                {
                    if let Some(last_span) = hyperlinks
                        .last_mut()
                        .filter(|last_span| last_span.end == column && last_span.uri == link)
                    {
                        last_span.end += 1;
                    } else {
                        hyperlinks.push(HyperlinkSpan {
                            start: column,
                            end: column + 1,
                            uri: link.into(),
                        });
                    }
                }
            }
            prev_raw = Some(raw_cell);
        }
        localize_file_links(&mut hyperlinks, &local_host);
        let line = Arc::new(RowSnapshot {
            cells,
            wrapped: row_flags.wrapped,
            hyperlinks,
        });
        if RETAIN {
            row_bytes.push(retained_row_bytes(&line, text_bytes));
        }
        lines.push(line);
    }
    snapshot.lines = lines.into();
    if let Some(cursor) = &mut snapshot.cursor {
        let absolute = history_end + u64::from(terminal.cursor_y()?);
        cursor.visible &= absolute >= snapshot.scroll.offset
            && absolute < snapshot.scroll.offset + snapshot.scroll.len;
        cursor.row = absolute.saturating_sub(snapshot.scroll.offset) as u16;
        cursor.column = terminal.cursor_x()?;
    }
    let bytes = if RETAIN {
        let window = size_of::<RenderSnapshot>()
            + 4 * size_of::<usize>()
            + snapshot.lines.len() * size_of::<Arc<RowSnapshot>>()
            + row_bytes.capacity() * size_of::<usize>();
        row_bytes
            .iter()
            .copied()
            .fold(window, usize::saturating_add)
    } else {
        0
    };
    Ok(ViewportCapture {
        frame: Arc::new(snapshot),
        row_bytes,
        bytes,
        palette,
        minimum_contrast,
        history_end,
    })
}

fn retained_row_bytes(line: &RowSnapshot, text_bytes: usize) -> usize {
    let storage = size_of::<RowSnapshot>()
        + 2 * size_of::<usize>()
        + line.cells.capacity() * size_of::<CellSnapshot>()
        + line.hyperlinks.capacity() * size_of::<HyperlinkSpan>();
    line.hyperlinks
        .iter()
        .fold(storage.saturating_add(text_bytes), |bytes, span| {
            bytes.saturating_add(span.uri.capacity())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ghostty_vt::TerminalOptions;

    fn cached_history() -> (
        Terminal<'static>,
        VisualResources,
        ViewportCache,
        Arc<RenderSnapshot>,
    ) {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 80,
            rows: 4,
            max_scrollback: 1024 * 1024,
        })
        .unwrap();
        terminal.vt_write(b"history\r\n".repeat(40).as_slice());
        let mut visual = VisualResources::new().unwrap();
        let live = visual
            .capture(&terminal, 1, true, None, TerminalMinimumContrast::default())
            .unwrap()
            .unwrap();
        let mut cache = ViewportCache::default();
        let first = cache
            .capture(
                &terminal,
                &live,
                Some(0),
                4,
                false,
                false,
                TerminalMinimumContrast::default(),
            )
            .unwrap();
        assert!(cache.window.as_ref().unwrap().history.is_some());
        (terminal, visual, cache, first)
    }

    #[test]
    fn a_hidden_cursor_keeps_its_place() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 80,
            rows: 4,
            max_scrollback: 1024 * 1024,
        })
        .unwrap();
        let mut visual = VisualResources::new().unwrap();
        let mut cursor = |output: &[u8], generation| {
            terminal.vt_write(output);
            let live = visual
                .capture(
                    &terminal,
                    generation,
                    true,
                    None,
                    TerminalMinimumContrast::default(),
                )
                .unwrap()
                .unwrap();
            let cursor = live.cursor.expect("the cursor is in view");
            (cursor.column, cursor.row, cursor.visible)
        };
        assert_eq!(cursor(b"one\r\n> \x1b[?25l", 1), (2, 1, false));
        assert_eq!(cursor(b"\x1b[?25h", 2), (2, 1, true));
    }

    #[test]
    fn synchronized_output_and_cursor_modes_keep_history_rows_cached() {
        let (mut terminal, mut visual, mut cache, mut previous) = cached_history();
        for generation in 2..=3 {
            cache.write_output(
                &mut terminal,
                b"\x1b[?2026;25hhttps://example.test/?q=1\r\n\x1b[?25l\x1b[?2026l",
            );
            let live = visual
                .capture(
                    &terminal,
                    generation,
                    false,
                    None,
                    TerminalMinimumContrast::default(),
                )
                .unwrap()
                .unwrap();
            let captured = cache
                .capture(
                    &terminal,
                    &live,
                    Some(0),
                    4,
                    false,
                    false,
                    TerminalMinimumContrast::default(),
                )
                .unwrap();
            assert_eq!(captured.generation, generation);
            assert!(Arc::ptr_eq(&captured.lines[0], &previous.lines[0]));
            previous = captured;
        }
    }

    #[test]
    fn column_modes_clear_the_cache_even_when_width_is_restored() {
        let (mut terminal, _, mut cache, _) = cached_history();
        cache.write_output(&mut terminal, b"\x1b[?25;40h\x1b[?3h\x1b[?3l\x1b[?40l");
        assert_eq!(terminal.cols().unwrap(), 80);
        assert!(!terminal.mode(Mode::ENABLE_MODE3).unwrap());
        assert!(cache.window.is_none());

        let (mut terminal, _, mut cache, _) = cached_history();
        terminal.vt_write(b"\x1b[?40h");
        cache.write_output(&mut terminal, b"continued output");
        assert!(cache.window.is_none());
    }

    #[test]
    fn split_private_mode_sequence_clears_a_repopulated_cache() {
        let (mut terminal, mut visual, mut cache, _) = cached_history();
        cache.write_output(&mut terminal, b"\x1b[");
        assert!(cache.window.is_some());
        cache.write_output(&mut terminal, b"?25;");
        assert!(cache.window.is_none());

        let live = visual
            .capture(&terminal, 2, true, None, TerminalMinimumContrast::default())
            .unwrap()
            .unwrap();
        cache
            .capture(
                &terminal,
                &live,
                Some(0),
                4,
                false,
                false,
                TerminalMinimumContrast::default(),
            )
            .unwrap();
        assert!(cache.window.is_some());
        cache.write_output(&mut terminal, b"3;25h");
        assert_eq!(terminal.cols().unwrap(), 80);
        assert!(cache.window.is_none());
    }

    #[test]
    fn private_mode_tracking_skips_text_and_keeps_only_the_trailing_partial_sequence() {
        let text = "plain ▛ output ".repeat(64);
        let mut sequence = PrivateModeSequence::default();
        // A retained window sees a column mode between runs of text.
        let chunk = format!("{text}\x1b[?25l{text}\x1b[?3h{text}");
        assert!(sequence.may_change_columns(chunk.as_bytes(), true));
        assert!(matches!(sequence, PrivateModeSequence::Ground));
        assert!(!sequence.may_change_columns(text.as_bytes(), true));

        // Without one, only the state left by the last introducer survives.
        let chunk = format!("{text}\x1b[?3h{text}\x1b[?4");
        sequence.may_change_columns(chunk.as_bytes(), false);
        assert!(sequence.may_change_columns(b"0h", true));
        assert!(matches!(sequence, PrivateModeSequence::Ground));
        sequence.may_change_columns(b"\x1b[?3h done", false);
        assert!(!sequence.may_change_columns(b"more text", true));
    }

    #[test]
    fn viewport_cache_follows_successive_overlapping_windows() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 200,
            rows: 100,
            max_scrollback: 8 * 1024 * 1024,
        })
        .unwrap();
        for line in 0..168 {
            terminal.vt_write(format!("build output line {line}\r\n").as_bytes());
        }
        let mut visual = VisualResources::new().unwrap();
        let live = visual
            .capture(&terminal, 1, true, None, TerminalMinimumContrast::default())
            .unwrap()
            .unwrap();
        let mut cache = ViewportCache::default();
        let mut previous = cache
            .capture(
                &terminal,
                &live,
                Some(0),
                100,
                true,
                true,
                TerminalMinimumContrast::default(),
            )
            .unwrap();
        for offset in 1..=48 {
            let snapshot = cache
                .capture(
                    &terminal,
                    &live,
                    Some(offset),
                    100,
                    true,
                    true,
                    TerminalMinimumContrast::default(),
                )
                .unwrap();
            assert_eq!(snapshot.scroll.offset, offset);
            assert!(Arc::ptr_eq(&previous.lines[99], &snapshot.lines[98]));
            previous = snapshot;
        }
        assert_eq!(
            previous,
            capture_viewport(
                &terminal,
                &live,
                Some(48),
                100,
                TerminalMinimumContrast::default()
            )
            .unwrap()
        );
        let last_read = cache.last_read.unwrap();
        assert_eq!(
            cache.expire_idle(|| last_read),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            cache.expire_idle(|| last_read + Duration::from_secs(2)),
            None
        );
        let expired = cache
            .capture(
                &terminal,
                &live,
                Some(48),
                100,
                true,
                true,
                TerminalMinimumContrast::default(),
            )
            .unwrap();
        assert_eq!(previous, expired);
        assert!(!Arc::ptr_eq(&previous, &expired));
    }

    #[test]
    fn offset_viewport_reuses_published_rows_with_clusters_and_links() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 24,
            rows: 4,
            max_scrollback: 64,
        })
        .unwrap();
        terminal
            .set_default_fg_color(Some(GhosttyRgb {
                r: 230,
                g: 230,
                b: 230,
            }))
            .unwrap();
        terminal
            .set_default_bg_color(Some(GhosttyRgb {
                r: 10,
                g: 10,
                b: 10,
            }))
            .unwrap();
        terminal.vt_write(b"old\r\nnew\r\n");
        terminal.vt_write(
            "\x1b[?2027h漢👩‍💻 \x1b]8;;https://example.test\x1b\\link\x1b]8;;\x1b\\\r\n\x1b[41m\x1b[K\x1b[0m\r\nlast"
                .as_bytes(),
        );
        let mut visual = VisualResources::new().unwrap();
        let live = visual
            .capture(&terminal, 1, true, None, TerminalMinimumContrast::default())
            .unwrap()
            .unwrap();
        let offset = Some(live.scroll.offset.checked_sub(1).unwrap());
        let history = capture_viewport(
            &terminal,
            &live,
            offset,
            4,
            TerminalMinimumContrast::default(),
        )
        .unwrap();
        let shared = ViewportCache::default()
            .capture(
                &terminal,
                &live,
                offset,
                4,
                false,
                true,
                TerminalMinimumContrast::default(),
            )
            .unwrap();
        assert_eq!(shared, history);
        assert!(!Arc::ptr_eq(&shared.lines[0], &live.lines[0]));
        assert!(Arc::ptr_eq(&shared.lines[2], &live.lines[1]));
        assert_eq!(shared.lines[2].cells[0].text, "漢");
        assert_eq!(shared.lines[2].cells[2].text, "👩‍💻");
        assert_eq!(shared.lines[2].hyperlinks[0].uri, "https://example.test");
        assert_ne!(shared.lines[3], live.lines[2], "erased-cell background");

        terminal.vt_write(b"\x1b[?5h");
        let reverse = visual
            .capture(&terminal, 2, true, None, TerminalMinimumContrast::default())
            .unwrap()
            .unwrap();
        let shared = ViewportCache::default()
            .capture(
                &terminal,
                &reverse,
                offset,
                4,
                false,
                true,
                TerminalMinimumContrast::default(),
            )
            .unwrap();
        assert_eq!(
            shared,
            capture_viewport(
                &terminal,
                &reverse,
                offset,
                4,
                TerminalMinimumContrast::default()
            )
            .unwrap()
        );
        assert!(!Arc::ptr_eq(&shared.lines[2], &reverse.lines[1]));

        // Every row takes the colors of before, not only the one written to.
        terminal.vt_write(b"\x1b[?5l\x1b[4;1Hchanged");
        let restored = visual
            .capture(
                &terminal,
                3,
                false,
                None,
                TerminalMinimumContrast::default(),
            )
            .unwrap()
            .unwrap();
        assert!(visual.can_reuse_published_rows(&restored, TerminalMinimumContrast::default()));
        let shared = ViewportCache::default()
            .capture(
                &terminal,
                &restored,
                offset,
                4,
                false,
                visual.can_reuse_published_rows(&restored, TerminalMinimumContrast::default()),
                TerminalMinimumContrast::default(),
            )
            .unwrap();
        assert_eq!(
            shared,
            capture_viewport(
                &terminal,
                &restored,
                offset,
                4,
                TerminalMinimumContrast::default()
            )
            .unwrap()
        );
    }

    #[test]
    fn a_history_viewport_is_unchanged_by_output_below_it() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 12,
            rows: 3,
            max_scrollback: 64,
        })
        .unwrap();
        for line in 0..20 {
            terminal.vt_write(format!("line-{line:02}\r\n").as_bytes());
        }
        let mut visual = VisualResources::new().unwrap();
        let live = visual
            .capture(&terminal, 1, true, None, TerminalMinimumContrast::default())
            .unwrap()
            .unwrap();
        let first = capture_viewport(
            &terminal,
            &live,
            Some(0),
            3,
            TerminalMinimumContrast::default(),
        )
        .unwrap();
        for line in 20..25 {
            terminal.vt_write(format!("line-{line:02}\r\n").as_bytes());
        }
        let live = visual
            .capture(
                &terminal,
                2,
                false,
                None,
                TerminalMinimumContrast::default(),
            )
            .unwrap()
            .unwrap();
        let mut second = (*capture_viewport(
            &terminal,
            &live,
            Some(0),
            3,
            TerminalMinimumContrast::default(),
        )
        .unwrap())
        .clone();
        assert_eq!(first.scroll.offset, 0);
        assert_eq!(second.scroll.offset, 0);
        assert!(second.scroll.total > first.scroll.total);
        assert_eq!(second.lines, first.lines);

        second.share_unchanged_rows(&first);

        assert!(
            second
                .lines
                .iter()
                .zip(first.lines.iter())
                .all(|(next, previous)| Arc::ptr_eq(next, previous))
        );
    }

    #[test]
    fn a_history_viewport_keeps_wide_clusters_and_links() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 24,
            rows: 4,
            max_scrollback: 64,
        })
        .unwrap();
        let uri = format!("https://example.com/{}", "a".repeat(1200));
        terminal.vt_write(
            format!("\x1b]8;;{uri}\x1b\\linked\x1b]8;;\x1b\\\r\na漢b\r\n\x1b[?2027ha👩‍💻b")
                .as_bytes(),
        );
        let mut visual = VisualResources::new().unwrap();
        let live = visual
            .capture(&terminal, 1, true, None, TerminalMinimumContrast::default())
            .unwrap()
            .unwrap();
        assert_eq!(live.lines[0].hyperlinks[0].uri, uri);
        assert_eq!(live.lines[1].cells[1].text, "漢");
        assert_eq!(live.lines[2].cells[1].text, "👩‍💻");
        for _ in 0..8 {
            terminal.vt_write(b"\r\nline");
        }
        let bottom = visual
            .capture(
                &terminal,
                2,
                false,
                None,
                TerminalMinimumContrast::default(),
            )
            .unwrap()
            .unwrap();
        assert!(bottom.scroll.offset > 0);
        let history = capture_viewport(
            &terminal,
            &bottom,
            Some(0),
            4,
            TerminalMinimumContrast::default(),
        )
        .unwrap();

        for (history, live) in history.lines[..3].iter().zip(live.lines[..3].iter()) {
            assert_eq!(
                history
                    .cells
                    .iter()
                    .map(|cell| &cell.text)
                    .collect::<Vec<_>>(),
                live.cells.iter().map(|cell| &cell.text).collect::<Vec<_>>()
            );
            assert_eq!(history.hyperlinks, live.hyperlinks);
        }
    }

    #[test]
    fn capture_keeps_wrap_flags_and_coalesces_osc8_spans() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 8,
            rows: 3,
            max_scrollback: 16,
        })
        .unwrap();
        terminal.vt_write(b"\x1b]8;;https://example.com/\x1b\\abcdefghij\x1b]8;;\x1b\\\r\nnext");
        let mut visual = VisualResources::new().unwrap();
        let snapshot = visual
            .capture(&terminal, 1, true, None, TerminalMinimumContrast::default())
            .unwrap()
            .unwrap();
        assert!(snapshot.lines[0].wrapped);
        assert!(!snapshot.lines[1].wrapped);
        assert_eq!(
            snapshot.lines[0].hyperlinks,
            vec![HyperlinkSpan {
                start: 0,
                end: 8,
                uri: "https://example.com/".into()
            }]
        );
        assert_eq!(snapshot.lines[1].hyperlinks[0].end, 2);
    }

    #[test]
    fn file_links_naming_this_machine_lose_the_host_and_others_keep_it() {
        let span = |uri: &str| HyperlinkSpan {
            start: 0,
            end: 1,
            uri: uri.into(),
        };
        let mut spans = [
            "file://Workstation/tmp/a%20b#L2",
            "FILE://WORKSTATION/tmp/b",
            "file://elsewhere/tmp/c",
            "file://localhost/tmp/d",
            "file:///tmp/e",
            "https://workstation/f",
        ]
        .map(span);
        localize_file_links(
            &mut spans,
            &std::cell::OnceCell::from(Some("workstation".to_owned())),
        );
        assert_eq!(
            spans.map(|span| span.uri),
            [
                "file:///tmp/a%20b#L2",
                "file:///tmp/b",
                "file://elsewhere/tmp/c",
                "file://localhost/tmp/d",
                "file:///tmp/e",
                "https://workstation/f",
            ]
        );
        // Rows without a file link named by host never look the name up.
        let unasked = std::cell::OnceCell::new();
        let mut spans = [
            "file:///tmp/e",
            "https://workstation/f",
            "file://localhost/d",
        ]
        .map(span);
        localize_file_links(&mut spans, &unasked);
        assert_eq!(unasked.get(), None);
    }

    #[test]
    fn live_and_scrolled_back_captures_localize_file_links() {
        // `ls --hyperlink` spells its links with this machine's own name.
        let Some(host) = crate::file_url::test_host_name() else {
            eprintln!("skipped: this machine has no name a file URL can carry");
            return;
        };
        let links = [
            format!("file://{}/tmp/a%20b", host.to_ascii_uppercase()),
            "file://elsewhere/tmp/c".into(),
        ];
        let expected = ["file:///tmp/a%20b", "file://elsewhere/tmp/c"];
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 8,
            rows: 3,
            max_scrollback: 64,
        })
        .unwrap();
        for link in &links {
            terminal.vt_write(format!("\x1b]8;;{link}\x1b\\name\x1b]8;;\x1b\\\r\n").as_bytes());
        }
        let uris = |snapshot: &RenderSnapshot| {
            snapshot.lines[..links.len()]
                .iter()
                .map(|line| {
                    let [span] = line.hyperlinks.as_slice() else {
                        panic!("one link per row: {:?}", line.hyperlinks);
                    };
                    assert_eq!((span.start, span.end), (0, 4));
                    span.uri.clone()
                })
                .collect::<Vec<_>>()
        };
        let mut visual = VisualResources::new().unwrap();
        let live = visual
            .capture(&terminal, 1, true, None, TerminalMinimumContrast::default())
            .unwrap()
            .unwrap();
        assert_eq!(uris(&live), expected);
        // Push the links off the screen; only history holds them now.
        for _ in 0..8 {
            terminal.vt_write(b"line\r\n");
        }
        let live = visual
            .capture(
                &terminal,
                2,
                false,
                None,
                TerminalMinimumContrast::default(),
            )
            .unwrap()
            .unwrap();
        assert!(live.lines.iter().all(|line| line.hyperlinks.is_empty()));
        assert!(live.scroll.offset > 0);
        let history = capture_viewport(
            &terminal,
            &live,
            Some(0),
            3,
            TerminalMinimumContrast::default(),
        )
        .unwrap();
        assert_eq!(history.scroll.offset, 0);
        assert_eq!(uris(&history), expected);
    }

    #[test]
    fn scroll_metadata_tracks_output_absolute_boundaries_and_alternate_screen() {
        use ghostty_vt::terminal::ScrollViewport;
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 8,
            rows: 3,
            max_scrollback: 32,
        })
        .unwrap();
        let mut visual = VisualResources::new().unwrap();
        let initial = visual
            .capture(&terminal, 1, true, None, TerminalMinimumContrast::default())
            .unwrap()
            .unwrap();
        assert!(!initial.scroll.scrollable());
        for _ in 0..10 {
            terminal.vt_write(b"line\r\n");
        }
        let bottom = visual
            .capture(
                &terminal,
                2,
                false,
                None,
                TerminalMinimumContrast::default(),
            )
            .unwrap()
            .unwrap();
        assert!(bottom.scroll.scrollable());
        assert_eq!(bottom.scroll.len, 3);
        assert_eq!(bottom.scroll.offset, bottom.scroll.max_offset());
        terminal.scroll_viewport(ScrollViewport::Row(0));
        let top = visual
            .capture(
                &terminal,
                3,
                false,
                None,
                TerminalMinimumContrast::default(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(top.scroll.offset, 0);
        terminal.scroll_viewport(ScrollViewport::Row(usize::MAX));
        let clamped = visual
            .capture(
                &terminal,
                4,
                false,
                None,
                TerminalMinimumContrast::default(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(clamped.scroll.offset, bottom.scroll.max_offset());
        terminal.vt_write(b"\x1b[?1049h\x1b[?1000h");
        let alternate = visual
            .capture(
                &terminal,
                5,
                false,
                None,
                TerminalMinimumContrast::default(),
            )
            .unwrap()
            .unwrap();
        assert!(alternate.scroll.alternate_screen);
        assert!(alternate.scroll.mouse_tracking);
        assert!(!alternate.scroll.scrollable());
        terminal.vt_write(b"\x1b[?1000l\x1b[?1049l");
        let restored = visual
            .capture(
                &terminal,
                6,
                false,
                None,
                TerminalMinimumContrast::default(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(restored.scroll, bottom.scroll);
        assert!(
            visual
                .capture(
                    &terminal,
                    7,
                    false,
                    None,
                    TerminalMinimumContrast::default()
                )
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn terminal_parse_produces_owned_styled_cells() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 12,
            rows: 2,
            max_scrollback: 16,
        })
        .unwrap();
        terminal.vt_write(b"plain \x1b[31mred\x1b[0m");

        let mut visual = VisualResources::new().unwrap();
        let snapshot = visual
            .capture(&terminal, 1, true, None, TerminalMinimumContrast::default())
            .unwrap()
            .unwrap();

        assert_eq!(snapshot.generation, 1);
        assert_eq!(snapshot.columns, 12);
        assert_eq!(snapshot.lines[0].cells[0].text, "p");
        assert_eq!(snapshot.lines[0].cells[6].text, "r");
        assert_ne!(snapshot.lines[0].cells[6].foreground, snapshot.foreground);
    }

    #[test]
    fn osc_color_changes_repaint_defaults_and_indexed_cells_but_preserve_truecolor() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 8,
            rows: 2,
            max_scrollback: 0,
        })
        .unwrap();
        terminal.vt_write(
            b"\x1b]10;#c0c0c0\x07\x1b]11;#101010\x07\
              \x1b]4;1;#ff5555;200;#ff55ff\x07\
              D\x1b[31mA\x1b[38;5;200mI\x1b[38;2;120;170;220mT\
              \x1b[0;48;5;200mB\x1b[0;7mR\x1b[0m",
        );
        let mut visual = VisualResources::new().unwrap();
        let first = visual
            .capture(&terminal, 1, true, None, TerminalMinimumContrast::default())
            .unwrap()
            .unwrap();
        let rgb = |red, green, blue| Rgb { red, green, blue };
        assert_eq!(first.lines[0].cells[1].foreground, rgb(0xff, 0x55, 0x55));
        assert_eq!(first.lines[0].cells[2].foreground, rgb(0xff, 0x55, 0xff));
        assert_eq!(first.lines[0].cells[4].background, rgb(0xff, 0x55, 0xff));
        terminal.vt_write(
            b"\x1b]10;#eeeeee\x07\x1b]11;#222222\x07\
              \x1b]4;1;#00bb00;200;#00bbbb\x07",
        );
        // No text is written and no forced capture is requested: palette/default
        // changes still have to invalidate previously resolved, cached rows.
        let changed = visual
            .capture(
                &terminal,
                2,
                false,
                None,
                TerminalMinimumContrast::default(),
            )
            .unwrap()
            .unwrap();
        let cells = &changed.lines[0].cells;
        assert_eq!(cells[0].foreground, rgb(0xee, 0xee, 0xee));
        assert_eq!(cells[0].background, rgb(0x22, 0x22, 0x22));
        assert_eq!(cells[1].foreground, rgb(0, 0xbb, 0));
        assert_eq!(cells[2].foreground, rgb(0, 0xbb, 0xbb));
        assert_eq!(cells[3].foreground, rgb(120, 170, 220));
        assert_eq!(cells[4].background, rgb(0, 0xbb, 0xbb));
        assert_eq!(cells[5].foreground, rgb(0x22, 0x22, 0x22));
        assert_eq!(cells[5].background, rgb(0xee, 0xee, 0xee));
        assert!(
            visual
                .capture(
                    &terminal,
                    3,
                    false,
                    None,
                    TerminalMinimumContrast::default()
                )
                .unwrap()
                .is_none()
        );
    }

    /// The Dark palette's black and bright black on its own background,
    /// as text and as backgrounds, in the live capture and in a scrolled
    /// back read of the same rows.
    #[test]
    fn faint_palette_text_is_lifted_and_its_backgrounds_are_kept() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 8,
            rows: 2,
            max_scrollback: 16,
        })
        .unwrap();
        terminal.vt_write(
            b"\x1b]11;#101010\x07\x1b]4;0;#3b4252;8;#4c566a;3;#ebcb8b\x07\
              \x1b[30mK\x1b[90mB\x1b[0;40m \x1b[100m \x1b[30;43mY\x1b[0;30m\xe2\x96\x80\x1b[30;40mH\x1b[0m",
        );
        let rgb = |value: u32| Rgb {
            red: (value >> 16) as u8,
            green: (value >> 8) as u8,
            blue: value as u8,
        };
        let mut visual = VisualResources::new().unwrap();
        let live = visual
            .capture(&terminal, 1, true, None, TerminalMinimumContrast::default())
            .unwrap()
            .unwrap();
        let history = capture_viewport(
            &terminal,
            &live,
            Some(0),
            2,
            TerminalMinimumContrast::default(),
        )
        .unwrap();
        for snapshot in [&live, &history] {
            let cells = &snapshot.lines[0].cells;
            for (index, was) in [(0, 0x3b4252), (1, 0x4c566a)] {
                let ink = crate::terminal::ThemeColor::from(cells[index].foreground);
                let reached = ink.contrast(cells[index].background.into());
                assert!(
                    (crate::terminal::MINIMUM_TEXT_CONTRAST..3.1).contains(&reached),
                    "cell {index} reads at {reached}"
                );
                assert_ne!(cells[index].foreground, rgb(was));
            }
            assert_eq!(cells[2].background, rgb(0x3b4252));
            assert_eq!(cells[3].background, rgb(0x4c566a));
            // Black on yellow already reads, and a half block is a drawing.
            assert_eq!(cells[4].foreground, rgb(0x3b4252));
            assert_eq!(cells[5].foreground, rgb(0x3b4252));
            // Black text on black was hidden on purpose.
            assert_eq!(cells[6].foreground, rgb(0x3b4252));
        }
    }

    #[test]
    fn incremental_repaints_preserve_untouched_rows_and_publish_late_output() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 8,
            rows: 3,
            max_scrollback: 16,
        })
        .unwrap();
        let mut visual = VisualResources::new().unwrap();
        terminal.vt_write(b"header\r\nwaiting\r\nfooter");
        let first = visual
            .capture(&terminal, 1, true, None, TerminalMinimumContrast::default())
            .unwrap()
            .unwrap();

        terminal.vt_write(b"\x1b[2;1H\x1b[2Kdone");
        let second = visual
            .capture(
                &terminal,
                2,
                false,
                None,
                TerminalMinimumContrast::default(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(second.lines[0].cells, first.lines[0].cells);
        assert_eq!(second.lines[2].cells, first.lines[2].cells);
        assert_eq!(second.lines[1].cells[0].text, "d");
        assert_eq!(second.lines[1].cells[3].text, "e");
        assert_ne!(second.lines[1].cells[4].text, "i");

        // More output after the previous damage was consumed must remain
        // visible without a forced refresh from mouse or keyboard input.
        terminal.vt_write(b"\x1b[3;1H\x1b[2Kfinal");
        let third = visual
            .capture(
                &terminal,
                3,
                false,
                None,
                TerminalMinimumContrast::default(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(third.lines[1].cells, second.lines[1].cells);
        assert_eq!(third.lines[2].cells[0].text, "f");
        assert_eq!(third.lines[2].cells[4].text, "l");
        assert!(
            visual
                .capture(
                    &terminal,
                    4,
                    false,
                    None,
                    TerminalMinimumContrast::default()
                )
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_wide_cluster_is_never_stored_as_narrow_ascii() {
        // The draw layer coalesces a run of cells into one shaped primitive
        // only where every cell is narrow ASCII, because that is the only case
        // in which each cell advances by exactly one column. A wide cluster
        // consumes two columns, so it must fail that test or the cells after it
        // would be drawn a column to the left.
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 8,
            rows: 1,
            max_scrollback: 0,
        })
        .unwrap();
        terminal.vt_write("a漢b".as_bytes());
        let mut visual = VisualResources::new().unwrap();
        let snapshot = visual
            .capture(&terminal, 1, true, None, TerminalMinimumContrast::default())
            .unwrap()
            .unwrap();
        let cells = &snapshot.lines[0].cells;

        assert!(cells[0].text.is_narrow_ascii(), "plain ASCII must coalesce");
        assert_eq!(cells[1].text, "漢");
        assert!(
            !cells[1].text.is_narrow_ascii(),
            "a wide cluster must be shaped on its own"
        );
    }

    #[test]
    fn snapshot_generation_is_supplied_by_publisher() {
        let terminal = Terminal::new(TerminalOptions {
            cols: 4,
            rows: 1,
            max_scrollback: 0,
        })
        .unwrap();
        let mut visual = VisualResources::new().unwrap();

        let first = visual
            .capture(&terminal, 7, true, None, TerminalMinimumContrast::default())
            .unwrap()
            .unwrap();
        let second = visual
            .capture(&terminal, 8, true, None, TerminalMinimumContrast::default())
            .unwrap()
            .unwrap();

        assert_eq!(first.generation, 7);
        assert_eq!(second.generation, 8);
        assert!(Arc::ptr_eq(&first.lines, &second.lines) || first.lines == second.lines);
    }

    #[test]
    fn capture_and_viewport_apply_minimum_contrast_sgr2_dim_and_box_drawing() {
        use crate::terminal::{ENHANCED_TEXT_CONTRAST, MINIMUM_TEXT_CONTRAST, ThemeColor};

        let mut terminal = Terminal::new(TerminalOptions {
            cols: 12,
            rows: 2,
            max_scrollback: 100,
        })
        .unwrap();
        // Dark background (#101010) with:
        // col 0: low-contrast truecolor text (#4c566a)
        // col 1: SGR 2 dim text (#d8d8d8 with faint)
        // col 2: SGR 2 dim box-drawing glyph (─ with #4c566a and faint)
        terminal.vt_write(
            b"\x1b]11;#101010\x07\x1b]10;#d8d8d8\x07\
              \x1b[38;2;76;86;106mA\x1b[0m\
              \x1b[2mB\x1b[0m\
              \x1b[2;38;2;76;86;106m\xe2\x94\x80\x1b[0m",
        );

        let mut visual = VisualResources::new().unwrap();
        let off = visual
            .capture(&terminal, 1, true, None, TerminalMinimumContrast::Off)
            .unwrap()
            .unwrap();
        assert_eq!(
            off.lines[0].cells[0].foreground,
            Rgb {
                red: 76,
                green: 86,
                blue: 106
            }
        );
        assert!(off.lines[0].cells[1].style.faint);
        assert!(off.lines[0].cells[2].style.faint);

        // Switching to Standard (3:1) without new terminal damage forces a full rebuild.
        let std_snap = visual
            .capture(&terminal, 2, false, None, TerminalMinimumContrast::Standard)
            .unwrap()
            .expect("contrast change must rebuild snapshot even without terminal damage");
        let bg = ThemeColor::from(std_snap.lines[0].cells[0].background);
        assert!(
            ThemeColor::from(std_snap.lines[0].cells[0].foreground).contrast(bg)
                >= MINIMUM_TEXT_CONTRAST
        );
        assert!(
            !std_snap.lines[0].cells[1].style.faint,
            "SGR 2 dim text is composited before contrast enforcement"
        );
        assert!(
            ThemeColor::from(std_snap.lines[0].cells[1].foreground).contrast(bg)
                >= MINIMUM_TEXT_CONTRAST
        );
        // Box-drawing preserves exact color and faint alpha.
        assert_eq!(
            std_snap.lines[0].cells[2].foreground,
            Rgb {
                red: 76,
                green: 86,
                blue: 106
            }
        );
        assert!(std_snap.lines[0].cells[2].style.faint);

        // Switching to High (4.5:1) lifts both normal and SGR 2 dim text to >= 4.5,
        // and independent viewport capture matches live capture.
        let high = visual
            .capture(&terminal, 3, false, None, TerminalMinimumContrast::High)
            .unwrap()
            .expect("4.5:1 contrast change must rebuild snapshot");
        assert!(
            ThemeColor::from(high.lines[0].cells[0].foreground).contrast(bg)
                >= ENHANCED_TEXT_CONTRAST
        );
        assert!(
            ThemeColor::from(high.lines[0].cells[1].foreground).contrast(bg)
                >= ENHANCED_TEXT_CONTRAST
        );
        assert!(!high.lines[0].cells[1].style.faint);
        assert!(high.lines[0].cells[2].style.faint);

        let viewport_high =
            capture_viewport(&terminal, &high, Some(0), 2, TerminalMinimumContrast::High).unwrap();
        assert_eq!(viewport_high.lines[0].cells, high.lines[0].cells);

        let mut cache = ViewportCache::default();
        let cached_std = cache
            .capture(
                &terminal,
                &std_snap,
                Some(0),
                2,
                true,
                true,
                TerminalMinimumContrast::Standard,
            )
            .unwrap();
        let cached_high = cache
            .capture(
                &terminal,
                &std_snap,
                Some(0),
                2,
                true,
                false,
                TerminalMinimumContrast::High,
            )
            .unwrap();
        assert_ne!(
            cached_std.lines[0].cells[0].foreground,
            cached_high.lines[0].cells[0].foreground
        );
    }

    #[test]
    fn capture_shares_unchanged_dirty_rows_and_preserves_hyperlinks() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 120,
            rows: 40,
            max_scrollback: 1024 * 1024,
        })
        .unwrap();
        let mut frame = String::new();
        for row in 0..40 {
            if row == 10 {
                frame.push_str("\x1b]8;;https://example.test/docs\x1b\\linked-row\x1b]8;;\x1b\\");
            } else {
                frame.push_str(&format!("row-{row:02}: steady TUI content"));
            }
            if row + 1 < 40 {
                frame.push_str("\r\n");
            }
        }
        terminal.vt_write(frame.as_bytes());
        let mut visual = VisualResources::new().unwrap();
        let first = visual
            .capture(&terminal, 1, true, None, TerminalMinimumContrast::default())
            .unwrap()
            .unwrap();
        assert_eq!(first.lines[10].hyperlinks.len(), 1);
        assert_eq!(
            first.lines[10].hyperlinks[0].uri,
            "https://example.test/docs"
        );

        // Full-screen TUI repaint where only rows 0 and 39 change: Ghostty
        // marks every repainted row dirty, yet unchanged rows must keep their
        // previous Arc so TerminalSnapshot::diff sends only the 2 changed rows.
        let mut repaint = String::from("\x1b[H");
        for row in 0..40 {
            if row == 0 {
                repaint.push_str("row-00: updated header\x1b[K");
            } else if row == 10 {
                repaint.push_str(
                    "\x1b]8;;https://example.test/docs\x1b\\linked-row\x1b]8;;\x1b\\\x1b[K",
                );
            } else if row == 39 {
                repaint.push_str("row-39: updated status\x1b[K");
            } else {
                repaint.push_str(&format!("row-{row:02}: steady TUI content\x1b[K"));
            }
            if row + 1 < 40 {
                repaint.push_str("\r\n");
            }
        }
        let started = std::time::Instant::now();
        terminal.vt_write(repaint.as_bytes());
        let second = visual
            .capture(
                &terminal,
                2,
                false,
                None,
                TerminalMinimumContrast::default(),
            )
            .unwrap()
            .unwrap();
        let elapsed = started.elapsed();

        let shared = first
            .lines
            .iter()
            .zip(second.lines.iter())
            .filter(|(a, b)| Arc::ptr_eq(a, b))
            .count();
        assert_eq!(
            shared, 38,
            "38 unchanged rows must share their previous Arc across a full-screen repaint"
        );
        assert!(!Arc::ptr_eq(&first.lines[0], &second.lines[0]));
        assert!(!Arc::ptr_eq(&first.lines[39], &second.lines[39]));
        assert!(Arc::ptr_eq(&first.lines[10], &second.lines[10]));
        let delta = crate::terminal::ipc::TerminalSnapshot::diff(&second, &first);
        match delta.content {
            crate::terminal::ipc::SnapshotContent::Delta { rows, .. } => {
                assert_eq!(
                    rows.len(),
                    2,
                    "wire delta must contain only the 2 changed rows"
                );
            }
            crate::terminal::ipc::SnapshotContent::Full { .. } => {
                panic!("expected wire delta for same-dimension TUI repaint");
            }
        }
        eprintln!(
            "TUI 40x120 full-screen repaint capture (38/40 shared, 2 wire rows): {elapsed:?}"
        );
    }

    #[test]
    fn capture_reuses_shifted_row_arcs_across_scrolling_and_matches_forced_rebuild() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 80,
            rows: 20,
            max_scrollback: 1024 * 1024,
        })
        .unwrap();
        terminal.vt_write(b"\x1b[?2027h");
        for row in 0..20u32 {
            match row % 5 {
                0 => terminal.vt_write(format!("plain build line {row:02}").as_bytes()),
                1 => terminal.vt_write(
                    format!("\x1b[1;32mCompiling\x1b[0m crate-{row:02} \x1b[38;2;120;180;240m(0.4s)\x1b[0m")
                        .as_bytes(),
                ),
                2 => terminal.vt_write(
                    format!("wide 漢 emoji 👩‍💻 combining e\u{301} row {row:02}").as_bytes(),
                ),
                3 => terminal.vt_write(
                    format!("\x1b]8;;https://example.test/row/{row}\x1b\\link-{row:02}\x1b]8;;\x1b\\")
                        .as_bytes(),
                ),
                _ => terminal.vt_write(b"\x1b[44m\x1b[K\x1b[0m"),
            }
            if row + 1 < 20 {
                terminal.vt_write(b"\r\n");
            }
        }

        let mut visual = VisualResources::new().unwrap();
        let first = visual
            .capture(&terminal, 1, true, None, TerminalMinimumContrast::default())
            .unwrap()
            .unwrap();

        // Scroll up by 1 line: rows 1..20 move to 0..19.
        terminal.vt_write(b"\r\nnew scrolled line 20");
        let second = visual
            .capture(
                &terminal,
                2,
                false,
                None,
                TerminalMinimumContrast::default(),
            )
            .unwrap()
            .unwrap();

        // Every shifted row must reuse its previous Arc<RowSnapshot>.
        for row in 0..19 {
            assert!(
                Arc::ptr_eq(&second.lines[row], &first.lines[row + 1]),
                "row {row} did not reuse shifted Arc from previous row {}",
                row + 1
            );
        }
        assert!(!Arc::ptr_eq(&second.lines[19], &first.lines[19]));

        // Must match a fresh forced capture byte-for-byte.
        let mut fresh = VisualResources::new().unwrap();
        let expected = fresh
            .capture(&terminal, 2, true, None, TerminalMinimumContrast::default())
            .unwrap()
            .unwrap();
        assert_eq!(*second, *expected);

        // Scroll up by 5 lines at once: rows 5..20 move to 0..15.
        for n in 21..=25u32 {
            terminal.vt_write(format!("\r\n\x1b[33mwarn\x1b[0m line {n}").as_bytes());
        }
        let third = visual
            .capture(
                &terminal,
                3,
                false,
                None,
                TerminalMinimumContrast::default(),
            )
            .unwrap()
            .unwrap();
        for row in 0..15 {
            assert!(
                Arc::ptr_eq(&third.lines[row], &second.lines[row + 5]),
                "row {row} did not reuse 5-line shifted Arc from previous row {}",
                row + 5
            );
        }
        let mut fresh = VisualResources::new().unwrap();
        let expected = fresh
            .capture(&terminal, 3, true, None, TerminalMinimumContrast::default())
            .unwrap()
            .unwrap();
        assert_eq!(*third, *expected);
    }

    /// Rows kept from one capture to the next are what a capture that kept none
    /// would show, whatever the colors, size or screen did in between.
    #[test]
    fn captured_rows_kept_across_palette_size_and_screen_changes_match_a_fresh_capture() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 24,
            rows: 6,
            max_scrollback: 1024 * 1024,
        })
        .unwrap();
        let (r, g, b) = (200, 200, 200);
        terminal
            .set_default_fg_color(Some(GhosttyRgb { r, g, b }))
            .unwrap();
        let (r, g, b) = (10, 10, 10);
        terminal
            .set_default_bg_color(Some(GhosttyRgb { r, g, b }))
            .unwrap();
        let mut visual = VisualResources::new().unwrap();
        let mut generation = 0;
        let mut compare = |terminal: &Terminal<'static>, after: &str| {
            generation += 1;
            let minimum_contrast = TerminalMinimumContrast::default();
            let kept = visual
                .capture(terminal, generation, false, None, minimum_contrast)
                .unwrap()
                .unwrap_or_else(|| panic!("nothing to show after {after}"));
            let fresh = VisualResources::new()
                .unwrap()
                .capture(terminal, generation, true, None, minimum_contrast)
                .unwrap()
                .unwrap();
            assert_eq!(*kept, *fresh, "after {after}");
        };
        let content = "plain\r\n\x1b[31mred\x1b[0m and \x1b[38;5;200mpink\x1b[0m\r\n\
                       \x1b[44m\x1b[K\x1b[0m\r\nwide 漢 e\u{301}\r\n\
                       \x1b]8;;https://example.test/\x1b\\link\x1b]8;;\x1b\\\r\nlast";
        terminal.vt_write(content.as_bytes());
        compare(&terminal, "the first lines");

        // Each change is captured by itself and, the second time, together
        // with the rows moving up, which is when they are looked for elsewhere.
        for (scroll, moved) in [("", ""), ("\r\nplain\r\n\x1b[31mred\x1b[0m", ", moved up")] {
            for (change, name) in [
                (
                    "\x1b]4;1;#00bb00;4;#00bbbb;200;#123456\x07",
                    "another palette",
                ),
                ("\x1b]104\x07", "the palette back"),
                (
                    "\x1b]10;#eeeeee\x07\x1b]11;#222222\x07",
                    "other default colors",
                ),
                ("\x1b]110\x07\x1b]111\x07", "the default colors back"),
                ("\x1b[?5h", "reversed colors"),
                ("\x1b[?5l", "the colors as they were"),
            ] {
                terminal.vt_write(format!("{change}{scroll}").as_bytes());
                compare(&terminal, &format!("{name}{moved}"));
                // Rows kept through that still serve the next capture.
                terminal.vt_write(b"\r\nplain");
                compare(&terminal, &format!("a line after {name}{moved}"));
            }
        }

        terminal.vt_write(format!("\r\n{content}").as_bytes());
        compare(&terminal, "the lines again");
        for (columns, rows) in [(10, 6), (24, 6), (24, 3), (24, 9), (40, 6), (24, 6)] {
            terminal.resize(columns, rows, 8, 16).unwrap();
            compare(&terminal, &format!("a resize to {columns}x{rows}"));
            terminal.vt_write(b"\r\nplain");
            compare(&terminal, &format!("a line at {columns}x{rows}"));
        }

        // The same words on both screens, in other places and colors.
        for (change, name) in [
            ("\x1b[?1049h\x1b[2J\x1b[H", "the alternate screen"),
            (content, "the lines on the alternate screen"),
            ("\x1b]4;1;#00bb00;4;#00bbbb\x07", "a palette change there"),
            ("\x1b[2;1H\x1b[Mplain", "a deleted line there"),
            ("\x1b[?1049l", "the main screen again"),
            ("\x1b[?1049h", "the alternate screen again"),
            ("\x1b[?1049l\r\nplain", "a line on the main screen"),
        ] {
            terminal.vt_write(change.as_bytes());
            compare(&terminal, name);
        }
    }

    #[test]
    fn capture_detects_in_place_style_change_on_a_scrolled_row() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 16,
            rows: 4,
            max_scrollback: 1024,
        })
        .unwrap();
        terminal.vt_write(b"line0\r\nline1\r\nline2\r\n\x1b[31mA\x1b[0m");
        let mut visual = VisualResources::new().unwrap();
        let first = visual
            .capture(&terminal, 1, true, None, TerminalMinimumContrast::Off)
            .unwrap()
            .unwrap();

        // Overwrite the same character with a different color (potentially
        // reusing the page's style_id slot) and scroll it up in one write.
        terminal.vt_write(b"\x1b[4;1H\x1b[34mA\x1b[0m\r\nline4");
        let second = visual
            .capture(&terminal, 2, false, None, TerminalMinimumContrast::Off)
            .unwrap()
            .unwrap();
        let mut fresh = VisualResources::new().unwrap();
        let expected = fresh
            .capture(&terminal, 2, true, None, TerminalMinimumContrast::Off)
            .unwrap()
            .unwrap();
        assert_eq!(*second, *expected);
        assert_ne!(
            second.lines[2].cells[0].foreground,
            first.lines[3].cells[0].foreground
        );
    }

    #[test]
    fn capture_and_viewport_preserve_repeated_char_separated_by_blank_cells() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 16,
            rows: 4,
            max_scrollback: 64,
        })
        .unwrap();
        // Row 0 teaches `known_blank_raw`; rows 1 and 2 place identical
        // characters around empty (tab / CUF-skipped) cells, plus a wide char
        // spacer on row 0 to confirm SpacerTail does not hijack known_blank_raw.
        terminal.vt_write("漢\r\na\ta\r\nb\x1b[2Cb\r\nend".as_bytes());
        let mut visual = VisualResources::new().unwrap();
        let live = visual
            .capture(&terminal, 1, true, None, TerminalMinimumContrast::default())
            .unwrap()
            .unwrap();
        let viewport = capture_viewport(
            &terminal,
            &live,
            Some(0),
            4,
            TerminalMinimumContrast::default(),
        )
        .unwrap();
        for snap in [&live, &viewport] {
            assert_eq!(snap.lines[0].cells[0].text, "漢");
            assert_eq!(snap.lines[1].cells[0].text, "a");
            assert_eq!(snap.lines[1].cells[1].text, "");
            assert_eq!(snap.lines[1].cells[8].text, "a");
            assert_eq!(snap.lines[2].cells[0].text, "b");
            assert_eq!(snap.lines[2].cells[1].text, "");
            assert_eq!(snap.lines[2].cells[3].text, "b");
        }
    }

    #[test]
    fn cold_scrolled_viewport_matches_deep_scrollback_at_top_middle_and_bottom() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 60,
            rows: 10,
            max_scrollback: 8 * 1024 * 1024,
        })
        .unwrap();
        terminal.vt_write(b"\x1b[?2027h");
        for i in 0..800u32 {
            match i % 4 {
                0 => terminal.vt_write(format!("plain-{i:04}\r\n").as_bytes()),
                1 => terminal.vt_write(format!("\x1b[1;36mstyled-{i:04}\x1b[0m\r\n").as_bytes()),
                2 => terminal.vt_write(format!("wide-漢-👩‍💻-{i:04}\r\n").as_bytes()),
                _ => terminal.vt_write(
                    format!("\x1b]8;;https://example.test/{i}\x1b\\link-{i:04}\x1b]8;;\x1b\\\r\n")
                        .as_bytes(),
                ),
            }
        }
        let mut visual = VisualResources::new().unwrap();
        let live = visual
            .capture(&terminal, 1, true, None, TerminalMinimumContrast::default())
            .unwrap()
            .unwrap();
        let total = live.scroll.total;
        assert!(total > 600);

        for offset in [0u64, total / 2 - 5, total.saturating_sub(25)] {
            let cold = capture_viewport(
                &terminal,
                &live,
                Some(offset),
                12,
                TerminalMinimumContrast::default(),
            )
            .unwrap();
            assert_eq!(cold.scroll.offset, offset);
            assert_eq!(cold.lines.len(), 12);
            for (i, row) in cold.lines.iter().enumerate() {
                let abs = offset + i as u64;
                if abs < 800 {
                    let expected_prefix = match abs % 4 {
                        0 => format!("plain-{abs:04}"),
                        1 => format!("styled-{abs:04}"),
                        2 => "wide-".to_owned(),
                        _ => format!("link-{abs:04}"),
                    };
                    let got_prefix: String = row
                        .cells
                        .iter()
                        .take(expected_prefix.len())
                        .map(|c| c.text.as_str())
                        .collect();
                    assert_eq!(got_prefix, expected_prefix, "mismatch at abs row {abs}");
                    if abs % 4 == 3 {
                        assert_eq!(row.hyperlinks.len(), 1);
                        assert_eq!(row.hyperlinks[0].uri, format!("https://example.test/{abs}"));
                    }
                }
            }
        }
    }

    #[test]
    #[ignore]
    fn benchmark_capture_scrolling_and_cold_viewport() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 120,
            rows: 50,
            max_scrollback: 16 * 1024 * 1024,
        })
        .unwrap();
        for i in 0..50u32 {
            terminal.vt_write(format!("Compiling crate-{i:04} v0.1.0\r\n").as_bytes());
        }
        let mut visual = VisualResources::new().unwrap();
        let _ = visual
            .capture(&terminal, 1, true, None, TerminalMinimumContrast::default())
            .unwrap();

        let started = Instant::now();
        for frame in 2..=201u64 {
            terminal.vt_write(format!("Compiling crate-{frame:04} v0.1.0\r\n").as_bytes());
            let snap = visual
                .capture(
                    &terminal,
                    frame,
                    false,
                    None,
                    TerminalMinimumContrast::default(),
                )
                .unwrap()
                .unwrap();
            std::hint::black_box(snap);
        }
        println!(
            "scrolling 50x120 x 200 frames: total={:?} per_frame={:?}",
            started.elapsed(),
            started.elapsed() / 200
        );

        for i in 0..15_000u32 {
            terminal.vt_write(format!("log line {i:05} ok\r\n").as_bytes());
        }
        let live = visual
            .capture(
                &terminal,
                202,
                true,
                None,
                TerminalMinimumContrast::default(),
            )
            .unwrap()
            .unwrap();
        let mid = live.scroll.total / 2;
        let started = Instant::now();
        for step in 0..20u64 {
            let snap = capture_viewport(
                &terminal,
                &live,
                Some(mid + step * 50),
                50,
                TerminalMinimumContrast::default(),
            )
            .unwrap();
            std::hint::black_box(snap);
        }
        println!(
            "cold viewport 50x120 on {} rows x 20 reads: total={:?} per_read={:?}",
            live.scroll.total,
            started.elapsed(),
            started.elapsed() / 20
        );
    }
}

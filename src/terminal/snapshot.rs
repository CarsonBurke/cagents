use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rgb {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Underline {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CellStyle {
    pub bold: bool,
    pub italic: bool,
    pub faint: bool,
    pub blink: bool,
    pub invisible: bool,
    pub strikethrough: bool,
    pub overline: bool,
    pub underline: Underline,
}

/// Inline storage for one cell's grapheme cluster.
///
/// A terminal grid is the hottest allocation site in the process: a full
/// 200x50 capture used to perform one `String` allocation per cell, ten
/// thousand per frame, and scattered every cell's text behind its own heap
/// pointer so the render loop took a cache miss per column. Every cluster a
/// terminal actually emits fits in `INLINE_CAPACITY` bytes, so the common case
/// is stored inline and `Vec<CellSnapshot>` becomes one flat contiguous array.
/// Pathological clusters (long ZWJ emoji sequences) still round-trip exactly,
/// through the spilled variant, rather than being truncated.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CellText(CellTextRepr);

/// Chosen so that `CellTextRepr` costs no more than the `Box<str>` it must be
/// able to hold alongside a discriminant, making the inline case free.
const INLINE_CAPACITY: usize = 22;

#[derive(Clone, Debug, PartialEq, Eq)]
enum CellTextRepr {
    Inline {
        length: u8,
        bytes: [u8; INLINE_CAPACITY],
    },
    Spilled(Box<str>),
}

impl Default for CellTextRepr {
    fn default() -> Self {
        Self::Inline {
            length: 0,
            bytes: [0; INLINE_CAPACITY],
        }
    }
}

impl CellText {
    pub fn new(text: &str) -> Self {
        if text.len() <= INLINE_CAPACITY {
            let mut bytes = [0; INLINE_CAPACITY];
            bytes[..text.len()].copy_from_slice(text.as_bytes());
            Self(CellTextRepr::Inline {
                length: text.len() as u8,
                bytes,
            })
        } else {
            Self(CellTextRepr::Spilled(Box::from(text)))
        }
    }

    pub fn as_str(&self) -> &str {
        match &self.0 {
            // The bytes were copied from a `&str` and the length is the same
            // one that slice reported, so this range is always a UTF-8 prefix.
            CellTextRepr::Inline { length, bytes } => {
                debug_assert!(std::str::from_utf8(&bytes[..usize::from(*length)]).is_ok());
                unsafe { std::str::from_utf8_unchecked(&bytes[..usize::from(*length)]) }
            }
            CellTextRepr::Spilled(text) => text,
        }
    }

    pub fn is_empty(&self) -> bool {
        match &self.0 {
            CellTextRepr::Inline { length, .. } => *length == 0,
            CellTextRepr::Spilled(text) => text.is_empty(),
        }
    }

    /// True when the cluster is exactly one printable ASCII scalar, the only
    /// case for which a run of cells is guaranteed to advance by exactly one
    /// cell width per glyph and may therefore be shaped as a single text run.
    pub fn is_narrow_ascii(&self) -> bool {
        matches!(self.as_str().as_bytes(), [byte] if byte.is_ascii_graphic() || *byte == b' ')
    }
}

impl From<&str> for CellText {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl PartialEq<str> for CellText {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for CellText {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl serde::Serialize for CellText {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for CellText {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = CellText;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a cell grapheme cluster")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(CellText::new(value))
            }
        }

        deserializer.deserialize_str(Visitor)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CellSnapshot {
    pub text: CellText,
    pub foreground: Rgb,
    pub background: Rgb,
    pub style: CellStyle,
    pub selected: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowSnapshot {
    pub cells: Vec<CellSnapshot>,
    /// The next row continues this logical line without a hard line break.
    pub wrapped: bool,
    pub hyperlinks: Vec<HyperlinkSpan>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HyperlinkSpan {
    pub start: u16,
    pub end: u16,
    pub uri: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CursorShape {
    Bar,
    #[default]
    Block,
    Underline,
    HollowBlock,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorSnapshot {
    pub column: u16,
    pub row: u16,
    pub shape: CursorShape,
    pub color: Rgb,
    pub visible: bool,
    pub blinking: bool,
}

/// Ghostty's exact viewport position, captured only with visible snapshots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScrollSnapshot {
    pub total: u64,
    pub offset: u64,
    pub len: u64,
    pub alternate_screen: bool,
    pub mouse_tracking: bool,
    pub bracketed_paste: bool,
    /// Rows dropped from the front of the history since the terminal started.
    /// `offset` and `total` count from the oldest row still kept, so they name
    /// other text once one is dropped; adding this makes a row's name last.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_pruned_rows",
        deserialize_with = "pruned_rows"
    )]
    pub pruned: u64,
}

/// Reads the dropped rows, which a source from before
/// [`TERMINAL_PRUNED_ROWS`](crate::terminal_ipc::TERMINAL_PRUNED_ROWS) never
/// encodes.
fn pruned_rows<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    if crate::terminal_ipc::decoding_before(crate::terminal_ipc::TERMINAL_PRUNED_ROWS) {
        return Ok(0);
    }
    serde::Deserialize::deserialize(deserializer)
}

impl ScrollSnapshot {
    /// The lasting name of the first row in view.
    pub fn top(self) -> u64 {
        self.pruned.saturating_add(self.offset)
    }

    /// The lasting name the next row after the grid would have.
    pub fn end(self) -> u64 {
        self.pruned.saturating_add(self.total)
    }

    pub fn max_offset(self) -> u64 {
        self.total.saturating_sub(self.len)
    }

    pub fn scrollable(self) -> bool {
        !self.alternate_screen && self.len > 0 && self.max_offset() > 0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderSnapshot {
    pub generation: u64,
    pub activity: Option<crate::model::TerminalOutputActivity>,
    pub columns: u16,
    pub rows: u16,
    pub foreground: Rgb,
    pub background: Rgb,
    pub cursor: Option<CursorSnapshot>,
    pub scroll: ScrollSnapshot,
    pub lines: Arc<[Arc<RowSnapshot>]>,
    pub detached: bool,
}

impl RenderSnapshot {
    pub fn empty() -> Self {
        Self {
            generation: 0,
            activity: None,
            columns: 0,
            rows: 0,
            foreground: Rgb::default(),
            background: Rgb::default(),
            cursor: None,
            scroll: ScrollSnapshot::default(),
            lines: Vec::<Arc<RowSnapshot>>::new().into(),
            detached: false,
        }
    }

    pub fn detached(generation: u64) -> Self {
        Self {
            generation,
            detached: true,
            ..Self::empty()
        }
    }

    #[cfg(feature = "host")]
    pub fn share_unchanged_rows(&mut self, base: &RenderSnapshot) {
        if self.columns != base.columns
            || self.rows != base.rows
            || self.lines.len() != base.lines.len()
        {
            return;
        }

        let mut lines = None;
        for (index, (next, previous)) in self.lines.iter().zip(base.lines.iter()).enumerate() {
            if !Arc::ptr_eq(next, previous) && **next == **previous {
                let lines = lines.get_or_insert_with(|| self.lines.to_vec());
                lines[index] = Arc::clone(previous);
            }
        }
        if let Some(lines) = lines {
            self.lines = lines.into();
        }
    }
}

#[cfg(all(test, feature = "host"))]
mod tests {
    use super::*;

    #[test]
    fn share_unchanged_rows_reuses_equal_rows_and_keeps_changed_ones() {
        let snapshot = |texts: [&str; 3]| RenderSnapshot {
            columns: 1,
            rows: 3,
            lines: texts
                .map(|text| {
                    Arc::new(RowSnapshot {
                        cells: vec![CellSnapshot {
                            text: text.into(),
                            ..CellSnapshot::default()
                        }],
                        ..RowSnapshot::default()
                    })
                })
                .into(),
            ..RenderSnapshot::empty()
        };
        let base = snapshot(["a", "b", "c"]);
        let mut next = snapshot(["a", "d", "c"]);
        assert!(
            next.lines
                .iter()
                .zip(base.lines.iter())
                .all(|(next, previous)| !Arc::ptr_eq(next, previous))
        );
        let changed = Arc::clone(&next.lines[1]);

        next.share_unchanged_rows(&base);

        assert!(Arc::ptr_eq(&next.lines[0], &base.lines[0]));
        assert!(!Arc::ptr_eq(&next.lines[1], &base.lines[1]));
        assert!(Arc::ptr_eq(&next.lines[1], &changed));
        assert!(Arc::ptr_eq(&next.lines[2], &base.lines[2]));
    }

    #[test]
    fn share_unchanged_rows_ignores_a_resized_base() {
        let base = RenderSnapshot {
            columns: 1,
            rows: 3,
            lines: (0..3).map(|_| Arc::new(RowSnapshot::default())).collect(),
            ..RenderSnapshot::empty()
        };
        let mut next = RenderSnapshot {
            columns: 2,
            lines: base
                .lines
                .iter()
                .map(|row| Arc::new((**row).clone()))
                .collect(),
            ..base.clone()
        };
        let original = Arc::clone(&next.lines);

        next.share_unchanged_rows(&base);

        assert!(Arc::ptr_eq(&next.lines, &original));
        for (next, previous) in next.lines.iter().zip(base.lines.iter()) {
            assert!(!Arc::ptr_eq(next, previous));
        }
    }

    #[test]
    fn cell_text_stores_short_clusters_inline_and_long_ones_exactly() {
        let ascii = CellText::new("a");
        assert!(matches!(ascii.0, CellTextRepr::Inline { length: 1, .. }));
        assert_eq!(ascii.as_str(), "a");
        assert!(ascii.is_narrow_ascii());

        let boundary = "x".repeat(INLINE_CAPACITY);
        let inline = CellText::new(&boundary);
        assert!(matches!(inline.0, CellTextRepr::Inline { .. }));
        assert_eq!(inline.as_str(), boundary);

        // One byte past the inline budget must spill rather than truncate.
        let spilled_source = "x".repeat(INLINE_CAPACITY + 1);
        let spilled = CellText::new(&spilled_source);
        assert!(matches!(spilled.0, CellTextRepr::Spilled(_)));
        assert_eq!(spilled.as_str(), spilled_source);
    }

    #[test]
    fn cell_text_recognizes_only_single_width_ascii_as_coalescable() {
        assert!(CellText::new(" ").is_narrow_ascii());
        assert!(CellText::new("~").is_narrow_ascii());
        assert!(!CellText::new("").is_narrow_ascii());
        // Wide and multi-scalar clusters have font-dependent advances, so a run
        // containing them cannot be shaped as one text primitive.
        assert!(!CellText::new("漢").is_narrow_ascii());
        assert!(!CellText::new("é").is_narrow_ascii());
        assert!(!CellText::new("\u{1f1fa}\u{1f1f8}").is_narrow_ascii());
        assert!(!CellText::new("\t").is_narrow_ascii());
    }

    #[test]
    fn an_older_peer_neither_gets_nor_sends_the_dropped_rows() {
        use crate::terminal_ipc::{TERMINAL_PRUNED_ROWS, decoding_from, encoding_for};
        const OLDER: u16 = TERMINAL_PRUNED_ROWS - 1;
        let scroll = ScrollSnapshot {
            total: 90,
            offset: 40,
            len: 24,
            pruned: 700,
            ..ScrollSnapshot::default()
        };
        // What follows shows that neither side lost its place.
        let next = 42u8;
        let sent = encoding_for(OLDER, || postcard::to_allocvec(&(scroll, next))).unwrap();
        let read: (ScrollSnapshot, u8) =
            decoding_from(OLDER, || postcard::from_bytes(&sent)).unwrap();
        assert_eq!(
            read,
            (
                ScrollSnapshot {
                    pruned: 0,
                    ..scroll
                },
                next
            )
        );

        let sent = postcard::to_allocvec(&(scroll, next)).unwrap();
        assert_eq!(
            postcard::from_bytes::<(ScrollSnapshot, u8)>(&sent).unwrap(),
            (scroll, next)
        );
    }
}

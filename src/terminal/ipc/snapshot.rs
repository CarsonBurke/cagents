use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::{TERMINAL_CLIPBOARD_WRITES, TERMINAL_COPY_ERRORS, encoding_before};
use crate::{
    model::TerminalOutputActivity,
    terminal::{
        CellSnapshot, CellStyle, CellText, CursorShape, CursorSnapshot, RenderSnapshot, Rgb,
        RowSnapshot, ScrollSnapshot, TerminalEvent, Underline,
    },
};

/// A terminal repaint on the wire.
///
/// `VisualResources::capture` already rebuilds only the rows Ghostty marked
/// dirty and reuses the `Arc<RowSnapshot>` of every clean row, so a cursor
/// blink or a single appended line changes one row out of fifty. Sending the
/// whole grid discarded that knowledge and made every repaint cost the full
/// grid; `content` preserves it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSnapshot {
    pub generation: u64,
    pub activity: Option<TerminalOutputActivity>,
    pub columns: u16,
    pub rows: u16,
    pub foreground: WireRgb,
    pub background: WireRgb,
    pub cursor: Option<WireCursorSnapshot>,
    pub scroll: ScrollSnapshot,
    pub content: SnapshotContent,
    pub detached: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SnapshotContent {
    /// Every row, self-contained. Always valid to apply.
    Full { lines: Vec<WireRowSnapshot> },
    /// Only the rows that differ from `base_generation`. The receiver must hold
    /// exactly that generation, at these dimensions, or ask for a full repaint.
    Delta {
        base_generation: u64,
        rows: Vec<WireRowDelta>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireRowDelta {
    pub index: u16,
    pub row: WireRowSnapshot,
}

impl TerminalSnapshot {
    /// Builds a full repaint from an owned capture.
    pub fn full(value: &RenderSnapshot) -> Self {
        Self {
            generation: value.generation,
            activity: value.activity,
            columns: value.columns,
            rows: value.rows,
            foreground: value.foreground.into(),
            background: value.background.into(),
            cursor: value.cursor.map(Into::into),
            scroll: value.scroll,
            content: SnapshotContent::Full {
                lines: value
                    .lines
                    .iter()
                    .map(|row| WireRowSnapshot::from(row.as_ref()))
                    .collect(),
            },
            detached: value.detached,
        }
    }

    /// Builds the smallest repaint that carries `value` to a receiver already
    /// holding `base`, falling back to a full repaint when a delta cannot
    /// describe the change.
    ///
    /// Row identity is compared by pointer: `capture` hands back the very same
    /// `Arc` for a row it did not rebuild, so this diff is a pointer scan over
    /// the row list rather than a cell comparison.
    pub fn diff(value: &RenderSnapshot, base: &RenderSnapshot) -> Self {
        if value.detached
            || base.detached
            || base.columns != value.columns
            || base.rows != value.rows
            || base.lines.len() != value.lines.len()
        {
            return Self::full(value);
        }

        let rows = value
            .lines
            .iter()
            .zip(base.lines.iter())
            .enumerate()
            .filter(|(_, (next, previous))| !Arc::ptr_eq(next, previous))
            .map(|(index, (next, _))| WireRowDelta {
                index: index as u16,
                row: WireRowSnapshot::from(next.as_ref()),
            })
            .collect::<Vec<_>>();

        Self {
            generation: value.generation,
            activity: value.activity,
            columns: value.columns,
            rows: value.rows,
            foreground: value.foreground.into(),
            background: value.background.into(),
            cursor: value.cursor.map(Into::into),
            scroll: value.scroll,
            content: SnapshotContent::Delta {
                base_generation: base.generation,
                rows,
            },
            detached: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireRgb {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
}

impl From<Rgb> for WireRgb {
    fn from(value: Rgb) -> Self {
        Self {
            red: value.red,
            green: value.green,
            blue: value.blue,
        }
    }
}

impl From<WireRgb> for Rgb {
    fn from(value: WireRgb) -> Self {
        Self {
            red: value.red,
            green: value.green,
            blue: value.blue,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireCursorSnapshot {
    pub column: u16,
    pub row: u16,
    pub shape: WireCursorShape,
    pub color: WireRgb,
    pub visible: bool,
    pub blinking: bool,
}

impl From<CursorSnapshot> for WireCursorSnapshot {
    fn from(value: CursorSnapshot) -> Self {
        Self {
            column: value.column,
            row: value.row,
            shape: value.shape.into(),
            color: value.color.into(),
            visible: value.visible,
            blinking: value.blinking,
        }
    }
}

impl From<WireCursorSnapshot> for CursorSnapshot {
    fn from(value: WireCursorSnapshot) -> Self {
        Self {
            column: value.column,
            row: value.row,
            shape: value.shape.into(),
            color: value.color.into(),
            visible: value.visible,
            blinking: value.blinking,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireCursorShape {
    Bar,
    Block,
    Underline,
    HollowBlock,
}

impl From<CursorShape> for WireCursorShape {
    fn from(value: CursorShape) -> Self {
        match value {
            CursorShape::Bar => Self::Bar,
            CursorShape::Block => Self::Block,
            CursorShape::Underline => Self::Underline,
            CursorShape::HollowBlock => Self::HollowBlock,
        }
    }
}

impl From<WireCursorShape> for CursorShape {
    fn from(value: WireCursorShape) -> Self {
        match value {
            WireCursorShape::Bar => Self::Bar,
            WireCursorShape::Block => Self::Block,
            WireCursorShape::Underline => Self::Underline,
            WireCursorShape::HollowBlock => Self::HollowBlock,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireRowSnapshot {
    pub cells: Vec<WireCellSnapshot>,
    pub wrapped: bool,
    pub hyperlinks: Vec<crate::terminal::snapshot::HyperlinkSpan>,
}

impl From<&RowSnapshot> for WireRowSnapshot {
    fn from(value: &RowSnapshot) -> Self {
        Self {
            wrapped: value.wrapped,
            hyperlinks: value.hyperlinks.clone(),
            cells: value.cells.iter().map(Into::into).collect(),
        }
    }
}

impl From<WireRowSnapshot> for RowSnapshot {
    fn from(value: WireRowSnapshot) -> Self {
        Self {
            wrapped: value.wrapped,
            hyperlinks: value.hyperlinks,
            cells: value.cells.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireCellSnapshot {
    pub text: CellText,
    pub foreground: WireRgb,
    pub background: WireRgb,
    pub style: WireCellStyle,
    /// Always false: each view draws its own selection. Kept for the encoding.
    pub selected: bool,
}

impl From<&CellSnapshot> for WireCellSnapshot {
    fn from(value: &CellSnapshot) -> Self {
        Self {
            text: value.text.clone(),
            foreground: value.foreground.into(),
            background: value.background.into(),
            style: value.style.into(),
            selected: false,
        }
    }
}

impl From<WireCellSnapshot> for CellSnapshot {
    fn from(value: WireCellSnapshot) -> Self {
        Self {
            text: value.text,
            foreground: value.foreground.into(),
            background: value.background.into(),
            style: value.style.into(),
        }
    }
}

bitflags::bitflags! {
    /// The boolean half of a cell's style, packed so that a cell costs two
    /// wire bytes instead of nine and so that comparing two cells' styles —
    /// which the renderer does for every column to build text runs — is a
    /// single integer compare.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct WireStyleFlags: u8 {
        const BOLD = 1 << 0;
        const ITALIC = 1 << 1;
        const FAINT = 1 << 2;
        const BLINK = 1 << 3;
        const INVISIBLE = 1 << 4;
        const STRIKETHROUGH = 1 << 5;
        const OVERLINE = 1 << 6;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireCellStyle {
    pub flags: WireStyleFlags,
    pub underline: WireUnderline,
}

impl From<CellStyle> for WireCellStyle {
    fn from(value: CellStyle) -> Self {
        let mut flags = WireStyleFlags::empty();
        flags.set(WireStyleFlags::BOLD, value.bold);
        flags.set(WireStyleFlags::ITALIC, value.italic);
        flags.set(WireStyleFlags::FAINT, value.faint);
        flags.set(WireStyleFlags::BLINK, value.blink);
        flags.set(WireStyleFlags::INVISIBLE, value.invisible);
        flags.set(WireStyleFlags::STRIKETHROUGH, value.strikethrough);
        flags.set(WireStyleFlags::OVERLINE, value.overline);
        Self {
            flags,
            underline: value.underline.into(),
        }
    }
}

impl From<WireCellStyle> for CellStyle {
    fn from(value: WireCellStyle) -> Self {
        Self {
            bold: value.flags.contains(WireStyleFlags::BOLD),
            italic: value.flags.contains(WireStyleFlags::ITALIC),
            faint: value.flags.contains(WireStyleFlags::FAINT),
            blink: value.flags.contains(WireStyleFlags::BLINK),
            invisible: value.flags.contains(WireStyleFlags::INVISIBLE),
            strikethrough: value.flags.contains(WireStyleFlags::STRIKETHROUGH),
            overline: value.flags.contains(WireStyleFlags::OVERLINE),
            underline: value.underline.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireUnderline {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

impl From<Underline> for WireUnderline {
    fn from(value: Underline) -> Self {
        match value {
            Underline::None => Self::None,
            Underline::Single => Self::Single,
            Underline::Double => Self::Double,
            Underline::Curly => Self::Curly,
            Underline::Dotted => Self::Dotted,
            Underline::Dashed => Self::Dashed,
        }
    }
}

impl From<WireUnderline> for Underline {
    fn from(value: WireUnderline) -> Self {
        match value {
            WireUnderline::None => Self::None,
            WireUnderline::Single => Self::Single,
            WireUnderline::Double => Self::Double,
            WireUnderline::Curly => Self::Curly,
            WireUnderline::Dotted => Self::Dotted,
            WireUnderline::Dashed => Self::Dashed,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireTerminalEvent {
    TitleChanged {
        title: String,
    },
    ResumeHintChanged {
        hint: Option<String>,
    },
    Bell,
    Exited {
        exit_code: u32,
        signal: Option<String>,
        #[serde(default)]
        intentional: bool,
    },
    Error {
        operation: String,
        message: String,
    },
    AgentActivityChanged {
        #[serde(serialize_with = "crate::agent::absent_where_unknown")]
        activity: Option<crate::agent::Activity>,
    },
    Completed {
        exit_code: u32,
        signal: Option<String>,
        intentional: bool,
    },
    ConversationTitleChanged {
        title: String,
    },
    WorkingDirectoryChanged {
        path: std::path::PathBuf,
    },
    ClipboardText {
        request: uuid::Uuid,
        text: String,
    },
    SearchResults {
        request: u64,
        query: String,
        matches: Vec<crate::terminal::SearchMatch>,
        truncated: bool,
    },
    InputNotice {
        operation: String,
        message: String,
    },
    ClipboardError {
        request: uuid::Uuid,
        message: String,
    },
    ClipboardWrite {
        clipboard: crate::terminal::ProgramClipboard,
        text: String,
    },
}

impl WireTerminalEvent {
    pub(super) fn serialize_for_peer<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        if let Self::ClipboardError { message, .. } = self
            && encoding_before(TERMINAL_COPY_ERRORS)
        {
            return Self::Error {
                operation: "copy terminal selection".into(),
                message: message.clone(),
            }
            .serialize(serializer);
        }
        // Nothing an older client knows could stand for it.
        if matches!(self, Self::ClipboardWrite { .. }) && encoding_before(TERMINAL_CLIPBOARD_WRITES)
        {
            return Err(serde::ser::Error::custom(format!(
                "a program's clipboard write needs protocol {TERMINAL_CLIPBOARD_WRITES}"
            )));
        }
        self.serialize(serializer)
    }
}

impl From<TerminalEvent> for WireTerminalEvent {
    fn from(value: TerminalEvent) -> Self {
        match value {
            TerminalEvent::TitleChanged(title) => Self::TitleChanged { title },
            TerminalEvent::ClipboardText { request, result } => match result {
                Ok(text) => Self::ClipboardText { request, text },
                Err(message) => Self::ClipboardError { request, message },
            },
            TerminalEvent::SearchResults {
                request,
                query,
                matches,
                truncated,
                ..
            } => Self::SearchResults {
                request,
                query,
                matches,
                truncated,
            },
            TerminalEvent::ClipboardWrite { clipboard, text } => {
                Self::ClipboardWrite { clipboard, text }
            }
            TerminalEvent::WorkingDirectoryChanged(path) => Self::WorkingDirectoryChanged { path },
            TerminalEvent::ConversationTitleChanged(title) => {
                Self::ConversationTitleChanged { title }
            }
            TerminalEvent::Completed {
                exit_code,
                signal,
                intentional,
            } => Self::Completed {
                exit_code,
                signal,
                intentional,
            },
            #[cfg(feature = "host")]
            TerminalEvent::CompletedWithoutStatus => Self::Error {
                operation: "wait for child".into(),
                message: "the terminal's holder ended before it reported the exit status".into(),
            },
            TerminalEvent::ResumeHintChanged(hint) => Self::ResumeHintChanged { hint },
            TerminalEvent::AgentActivityChanged(activity) => {
                Self::AgentActivityChanged { activity }
            }
            TerminalEvent::Bell => Self::Bell,
            TerminalEvent::InputNotice { operation, message } => Self::InputNotice {
                operation: operation.to_owned(),
                message,
            },
            TerminalEvent::Exited {
                exit_code,
                signal,
                intentional,
            } => Self::Exited {
                exit_code,
                signal,
                intentional,
            },
            // InputRejected is client-local. If serialized by a future caller,
            // preserve the conservative existing wire Error semantics; a bare
            // wire event must never issue trusted nonfatal admission evidence.
            TerminalEvent::Error { operation, message }
            | TerminalEvent::InputRejected { operation, message } => Self::Error {
                operation: operation.to_owned(),
                message,
            },
        }
    }
}

impl From<WireTerminalEvent> for TerminalEvent {
    fn from(value: WireTerminalEvent) -> Self {
        match value {
            WireTerminalEvent::TitleChanged { title } => Self::TitleChanged(title),
            WireTerminalEvent::ClipboardText { request, text } => Self::ClipboardText {
                request,
                result: Ok(text),
            },
            WireTerminalEvent::ClipboardError { request, message } => Self::ClipboardText {
                request,
                result: Err(message),
            },
            WireTerminalEvent::SearchResults {
                request,
                query,
                matches,
                truncated,
            } => Self::SearchResults {
                owner: None,
                request,
                query,
                matches,
                truncated,
            },
            WireTerminalEvent::ClipboardWrite { clipboard, text } => {
                Self::ClipboardWrite { clipboard, text }
            }
            WireTerminalEvent::WorkingDirectoryChanged { path } => {
                Self::WorkingDirectoryChanged(path)
            }
            WireTerminalEvent::ConversationTitleChanged { title } => {
                Self::ConversationTitleChanged(title)
            }
            WireTerminalEvent::Completed {
                exit_code,
                signal,
                intentional,
            } => Self::Completed {
                exit_code,
                signal,
                intentional,
            },
            WireTerminalEvent::ResumeHintChanged { hint } => Self::ResumeHintChanged(hint),
            WireTerminalEvent::AgentActivityChanged { activity } => {
                Self::AgentActivityChanged(activity)
            }
            WireTerminalEvent::Bell => Self::Bell,
            WireTerminalEvent::InputNotice { operation, message } => Self::InputNotice {
                operation: match operation.as_str() {
                    "cancel terminal input" => "cancel terminal input",
                    "write terminal input" => "write terminal input",
                    "write encoded key" => "write encoded key",
                    "write terminal paste" => "write terminal paste",
                    "write encoded mouse event" => "write encoded mouse event",
                    "write terminal response" => "write terminal response",
                    "interrupt terminal" => "interrupt terminal",
                    _ => "terminal input",
                },
                message,
            },
            WireTerminalEvent::Exited {
                exit_code,
                signal,
                intentional,
            } => Self::Exited {
                exit_code,
                signal,
                intentional,
            },
            WireTerminalEvent::Error { operation, message } => Self::Error {
                operation: match operation.as_str() {
                    "read PTY" => "read PTY",
                    "write terminal input" => "write terminal input",
                    "encode key" => "encode key",
                    "encode mouse" => "encode mouse",
                    "resize terminal" => "resize terminal",
                    "wait for child" => "wait for child",
                    "wait for processes left running" => "wait for processes left running",
                    "terminate child" => "terminate child",
                    "reap child" => "reap child",
                    "write transcript" => "write transcript",
                    "search terminal" => "search terminal",
                    "retain completed terminal history" => "retain completed terminal history",
                    "retain completed terminal screen" => "retain completed terminal screen",
                    "review completed terminal" => "review completed terminal",
                    _ => "remote terminal",
                },
                message,
            },
        }
    }
}

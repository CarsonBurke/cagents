//! Render terminal snapshots and turn widget input into hosted terminal commands.

mod widget;

pub use widget::{
    CellMetrics, ReviewInputBarrier, SnapshotPreview, TerminalWidget, drop_faces_without_advances,
    monospace_font,
};

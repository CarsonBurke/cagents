//! Render terminal snapshots and turn widget input into hosted terminal commands.

const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

mod widget;

pub use widget::{
    CellMetrics, ClipboardPaste, ReviewInputBarrier, SnapshotPreview, TerminalWidget,
    TerminalWidgetCommand, drop_faces_without_advances, monospace_font,
};

cagents::test_binary_setup!();

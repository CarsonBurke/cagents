//! The UI's widgets and views below the application: controls, the sidebar,
//! the editor, repository and review views. The
//! application (`cagents-ui`) composes them into windows; the standalone
//! editor (`ceditor`) uses them without it.

// Track the configured checkout identity in compiler dep-info, including when
// another worktree's source mtimes predate the shared cached artifact.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

// These modules name the shared library's modules from this crate's root, as
// they did when they and the application were one crate.
use cagents::*;
pub use cagents_pull_request_signals as pull_request_signals;

#[cfg(all(test, target_os = "linux"))]
mod accessibility_bus_tests;
pub mod attachment_face;
pub mod attachment_tile;
pub mod bot;
pub mod capability;
pub mod code_fence;
pub mod command_text;
pub mod context_tree;
pub mod design;
#[doc(hidden)]
pub mod desktop_cursor_blink;
pub mod device_folders;
pub mod dialog_ui;
pub mod diff_view;
pub mod document_render;
pub mod editor;
#[doc(hidden)]
pub mod editor_assistance;
pub(crate) mod editor_highlight;
#[doc(hidden)]
pub mod editor_history;
pub mod editor_indent;
pub mod editor_search;
pub mod external_editor;
pub mod file_drop;
pub mod file_icon;
pub mod file_manager;
pub mod file_search {
    pub use cagents::file_search::*;
    mod window;
    pub use window::*;
}
pub mod file_watch {
    pub use cagents::file_watch::*;
    pub mod device;
    mod window;
    pub use window::FileWatch;
}
#[doc(hidden)]
pub mod fingerprint;
#[cfg(test)]
mod grammar_tests;
pub mod image_clipboard;
pub mod image_references;
pub mod image_surface;
pub mod input_trace;
pub mod inspector;
pub mod installed_fonts;
pub mod interaction;
#[cfg(feature = "latency-harness")]
pub mod latency_fixture;
pub mod lifecycle;
pub mod line_target;
pub mod live_read;
pub mod lsp;
pub mod markdown_links;
pub mod markdown_source;
pub mod math;
pub mod operation_recovery;
pub mod pane_frame;
pub mod pdf_viewer;
pub mod picture_grid;
pub mod project_search;
pub mod project_search_ui;
pub mod prompt_answering_ui;
pub mod pull_request_observations;
pub mod question;
pub mod reorder;
pub mod repository_widget;
pub mod retained_subtree;
#[doc(hidden)]
pub mod revision;
pub mod section_reorder;
pub mod separator;
pub mod settings_widgets;
pub mod shortcut_hints;
pub mod sidebar;
pub mod splitter;
pub mod startup_window;
pub mod steward_ui;
#[doc(hidden)]
pub mod sticky_tree;
pub(crate) mod syntax_theme;
pub mod tab_history;
pub mod tab_strip;
pub mod table_layout;
pub mod text_selection;
pub mod theme;
#[cfg(test)]
mod tooltip_audit;
pub mod ui_controls;
pub mod ui_memory;
pub mod ui_trace;
pub mod update {
    pub use cagents::update::*;
    pub mod startup;
}
pub mod usage_limit;
pub mod window_system;
pub mod workspace;
pub mod workspace_widget;
pub mod worktree_creation {
    pub use cagents::worktree_creation::*;
    mod window;
    pub use window::*;
}

cagents::test_binary_setup!();

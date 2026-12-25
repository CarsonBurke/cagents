//! The UI's widgets and views below the application: controls, the sidebar,
//! the editor, repository and review views. The
//! application (`cagents-ui`) composes them into windows; the standalone
//! editor (`ceditor`) uses them without it.

#![cfg_attr(
    test,
    allow(
        clippy::cloned_ref_to_slice_refs,
        reason = "an assertion's expected `[value.clone()]` reads as the value it expects"
    )
)]

// Track the configured checkout identity in compiler dep-info, including when
// another worktree's source mtimes predate the shared cached artifact.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

// These modules name the shared library's modules from this crate's root, as
// they did when they and the application were one crate.
use cagents::*;
#[cfg(test)]
use cagents_window_store as persistence;

// The daemon runs the same search for a window on another computer.
pub use cagents::file_search::text as project_search;

#[cfg(all(test, target_os = "linux"))]
mod accessibility_bus_tests;
pub mod automation_ui;
pub mod candidates_ui;
pub mod capability;
pub mod code_fence;
pub mod command_text;
pub mod command_ui;
pub mod context_tree;
pub mod design;
#[doc(hidden)]
pub mod desktop_cursor_blink;
pub mod device_folders;
pub mod dialog_ui;
pub mod dictation;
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
#[doc(hidden)]
pub mod fingerprint;
pub mod github_markdown;
pub mod image_clipboard;
pub mod image_surface;
pub mod input_trace;
pub mod inspector;
pub mod interaction;
#[cfg(feature = "latency-harness")]
pub mod latency_fixture;
pub mod launch_form;
pub mod lifecycle;
pub mod line_target;
pub mod live_read;
pub mod lsp;
pub mod markdown_links;
pub mod notifications_ui;
pub mod operation_recovery;
pub mod pdf_viewer;
pub mod picture_grid;
pub mod project_search_ui;
pub mod prompt_answering_ui;
pub mod pull_request_observations;
pub mod pull_request_review;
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
mod sticky_tree;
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
pub mod usage_limit;
pub mod window_system;
pub mod work_ui;
pub mod workspace;
pub mod workspace_widget;
pub mod worktrees_ui;

cagents::test_binary_setup!();

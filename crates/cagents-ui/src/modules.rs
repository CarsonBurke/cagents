// Track the configured checkout identity in compiler dep-info, including when
// another worktree's source mtimes predate the shared cached artifact.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

// The application modules name the shared library's modules from this crate's
// root, as they did when both were one crate.
use cagents::*;
use cagents_fixture_workspace as fixture_workspace;
use cagents_git_watch as git_watch;
use cagents_window_store as persistence;
pub use cagents_window_store::session;

pub mod app;
#[cfg(target_os = "linux")]
pub mod browser;
mod browser_cache;
pub mod dictation;
#[cfg(target_os = "linux")]
pub mod gpu_wake;
pub mod page_snapshot;
pub mod take_over;
pub mod termination;
#[cfg(target_os = "linux")]
pub mod window_keeper;
#[cfg(target_os = "linux")]
pub mod window_scope;

pub use cagents_ui_automation::{automation_ui, command_ui, launch_form};
pub use cagents_ui_work::{candidates_ui, work_ui, worktrees_ui};

// The widgets and views live in cagents-ui-kit, so that editing the
// application does not recompile them. They keep their paths here, as
// `crate::sidebar` or `cagents_ui::editor`, from when they were this crate's.
#[cfg(feature = "latency-harness")]
pub use cagents_ui_kit::latency_fixture;
pub use cagents_ui_kit::{
    capability, code_fence, context_tree, design, device_folders, dialog_ui, diff_view,
    document_render, editor, editor_search, external_editor, file_drop, file_icon, file_manager,
    input_trace, inspector, interaction, lifecycle, line_target, live_read, lsp,
    operation_recovery, pdf_viewer, project_search, project_search_ui, prompt_answering_ui,
    pull_request_observations, pull_request_review, question, reorder, repository_widget,
    section_reorder, separator, settings_widgets, shortcut_hints, sidebar, splitter,
    startup_window, steward_ui, tab_history, tab_strip, text_selection, theme, ui_controls,
    ui_memory, ui_trace, usage_limit, window_system, workspace, workspace_widget,
};
pub(crate) use cagents_ui_kit::{
    desktop_cursor_blink, editor_assistance, editor_history, fingerprint, revision,
};

//! The pull-request review pane and GitHub Markdown reader.
//!
//! They build on `cagents` (`features = ["ui"]`) and `cagents-ui-kit` without
//! depending on the application (`cagents-ui`), so editing them does not
//! recompile the application and panes that never show a pull-request review
//! never compile them.

// Track the configured checkout identity in compiler dep-info, including when
// another worktree's source mtimes predate the shared cached artifact.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

// These modules name the shared library's modules and the kit's from this
// crate's root, as they did when they lived in `cagents-ui-kit`.
use cagents::*;
#[cfg(test)]
use cagents_ui_kit::diff_view;
use cagents_ui_kit::{
    code_fence, design, file_icon, interaction, live_read, picture_grid, pull_request_observations,
    question, repository_widget, shortcut_hints, sidebar, steward_ui, sticky_tree, table_layout,
    text_selection, ui_controls, workspace_widget, worktree_creation,
};

pub mod github_markdown;
pub mod pull_request_review;

cagents::test_binary_setup!();

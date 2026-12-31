//! The Automations and Commands panes and their shared launch form.
//!
//! They build on `cagents` (`features = ["ui"]`) and `cagents-ui-kit` without
//! depending on the application (`cagents-ui`), so editing them does not
//! recompile the application and `ceditor` never compiles them.

// Track the configured checkout identity in compiler dep-info, including when
// another worktree's source mtimes predate the shared cached artifact.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

// These modules name the shared library's modules and the kit's from this
// crate's root, as they did when they lived in `cagents-ui-kit`.
use cagents::*;
use cagents_ui_kit::{
    code_fence, design, diff_view, interaction, live_read, question, retained_subtree,
    settings_widgets, sidebar, steward_ui, ui_controls,
};

pub mod automation_ui;
pub mod command_ui;
pub mod launch_form;

cagents::test_binary_setup!();

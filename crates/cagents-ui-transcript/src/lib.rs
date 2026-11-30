//! The chat pane's rendering leaves: Markdown and the transcript's other
//! text, tool titles, patches, folds and hovers, the composer's attachments,
//! and the widgets that lay the transcript out (its virtualized column, its
//! retained rows and its reading column, generic over the message type). They
//! name neither the application's state nor its messages,
//! so the application (`cagents-ui`) composes them without this crate
//! depending on it: editing the application does not recompile them, and
//! their tests build without it.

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

// These modules name the shared library's modules and the kit's from this
// crate's root, as they did when they were the application's.
use cagents::*;
use cagents_ui_kit::{
    diff_view, editor_history, interaction, sidebar, ui_controls, workspace_widget,
};

pub mod chat_ui;
pub mod command_text;

cagents::test_binary_setup!();

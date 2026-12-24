//! The chat pane's rendering leaves: Markdown, the prose documents rows share
//! and the transcript's other text, tool titles, patches, folds and hovers,
//! images and the composer's attachments, the order copies reach the
//! clipboard in, and the widgets that lay the transcript out (its virtualized
//! column, its retained rows and its reading column, generic over the message
//! type).
//! They name neither the application's state nor its messages, so the
//! application (`cagents-ui`) composes them without this crate depending on
//! it: editing the application does not recompile them, and their tests
//! build without it.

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
    design, diff_view, editor_history, interaction, repository_widget, sidebar, text_selection,
    ui_controls, workspace_widget,
};

pub mod chat_ui;
pub mod command_text;

cagents::test_binary_setup!();

#[cfg(test)]
mod tests {
    /// A headless `cosmic::Renderer` with the application's tests' 14 px
    /// default text, so a test moved here measures text as it did there.
    /// With no graphics device it falls back to tiny-skia.
    pub(crate) fn headless_renderer() -> cosmic::Renderer {
        use cosmic::iced::advanced::renderer::Headless;
        use cosmic::iced::{Font, Pixels};

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("executor")
            .block_on(cosmic::Renderer::new(
                Font::default(),
                Pixels(14.0),
                Some("tiny-skia"),
            ))
            .expect("a headless renderer")
    }
}

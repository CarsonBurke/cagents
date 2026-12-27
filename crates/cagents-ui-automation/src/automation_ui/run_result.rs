//! What a run said, drawn as the Markdown agents write rather than as they
//! type it.

use super::Action;
use crate::{
    code_fence::{self, Fences},
    settings::SyntaxTheme,
};
use cosmic::{Element, widget::markdown};
use std::sync::Arc;

/// More than this is drawn as typed: a result may be a megabyte, and it is
/// read on the interface's thread.
const LONGEST: usize = 128 * 1024;

/// The open run's result, read once however often the run is.
pub(super) struct RunResult {
    text: String,
    theme: SyntaxTheme,
    items: Arc<[markdown::Item]>,
    fences: Fences,
}

impl Default for RunResult {
    fn default() -> Self {
        Self {
            text: String::new(),
            theme: SyntaxTheme::default(),
            items: Arc::from([]),
            fences: Fences::default(),
        }
    }
}

impl RunResult {
    pub(super) fn show(&mut self, text: &str) {
        if self.text == text {
            return;
        }
        text.clone_into(&mut self.text);
        self.items = if text.len() > LONGEST {
            Arc::from([code_fence::as_typed(text)])
        } else {
            code_fence::parse(text)
        };
        self.fences.sync(self.theme, [&self.items]);
    }

    pub(super) fn restyle(&mut self, theme: SyntaxTheme) {
        if self.theme != theme {
            self.theme = theme;
            self.fences.sync(theme, [&self.items]);
        }
    }

    pub(super) fn view(&self) -> Element<'_, Action> {
        code_fence::view(
            &self.items,
            crate::design::markdown_settings(
                &cosmic::theme::active(),
                crate::design::text_transcript(),
            ),
            &self.fences,
        )
        .map(|uri| Action::OpenLink(uri.to_string()))
    }
}

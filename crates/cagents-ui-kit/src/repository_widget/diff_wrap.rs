//! Wrapping a comparison's long lines at the pane's width.
//!
//! A comparison mounts only the rows on screen, so it has to know how tall
//! the others are. A worker breaks every long line where the shaper that
//! draws it would, and the rows are drawn at the width that was measured, not
//! at the pane's: while the pane is resized, text and rows agree until the
//! next measurement lands.

use super::{
    diff_layout::{WrapKey, Wrapped},
    *,
};

/// Narrower than this, a wrapped line would hold a word or less.
const NARROWEST: f32 = 120.0;

/// A measurement on its way.
#[derive(Debug)]
pub(super) struct Measuring {
    key: WrapKey,
    cancellation: CancellationToken,
}

impl Drop for Measuring {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

impl RepositoryRuntime {
    /// Whether the comparison wraps its long lines: as the reader chose in
    /// this pane, or else as the editor does for such a file.
    pub fn wraps_diff(&self) -> bool {
        self.wrap_diff.unwrap_or_else(|| {
            let prose = self.selected.as_ref().is_some_and(|file| {
                language::markdown_by_name(&file.path).unwrap_or(false)
                    || file.path.extension().is_some_and(|extension| {
                        extension.eq_ignore_ascii_case("txt")
                            || extension.eq_ignore_ascii_case("text")
                    })
            });
            self.wrap.wraps(prose)
        })
    }

    pub(super) fn toggle_diff_wrap(&mut self) -> Task<RepositoryAction> {
        self.wrap_diff = Some(!self.wraps_diff());
        self.unwrap_diffs()
    }

    /// Puts every row back on one line where lines no longer wrap, keeping
    /// the row the reader is on.
    pub(super) fn unwrap_diffs(&mut self) -> Task<RepositoryAction> {
        if self.wraps_diff() {
            return Task::none();
        }
        self.measuring_wrap = None;
        let anchor = self.current_diff_viewport();
        let mut changed = false;
        let kept = self.stale_diff.as_mut().map(|kept| &mut kept.state);
        for state in self.diffs.iter_mut().map(|(_, state)| state).chain(kept) {
            if let DiffState::Ready(_, layout) = state {
                for mode in [DiffMode::Inline, DiffMode::Split] {
                    if layout.wrapped(mode).is_some() {
                        layout.set_wrapped(mode, None);
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            return Task::none();
        }
        self.apply_diff_viewport(anchor);
        self.capture_diff_viewport();
        self.restore_visible_scroll()
    }

    /// What wrapping the comparison on screen in `available` would be
    /// measured for, or `None` where it doesn't wrap.
    fn wrap_key(&self, available: f32) -> Option<WrapKey> {
        if !self.wraps_diff() || !available.is_finite() {
            return None;
        }
        let Some(DiffState::Ready(RenderedDiff::Text { model, .. }, _)) =
            self.diff_state(&self.diff_basis)
        else {
            return None;
        };
        let typography = self.diff_typography();
        Some(WrapKey {
            model: Arc::clone(model),
            mode: self.diff_mode,
            // Whole pixels, so that padding added to the width and taken off
            // again leaves the width that was measured.
            width: available.floor().max(NARROWEST),
            size: typography.size,
            font: typography.font,
            dark: cosmic::theme::is_dark(),
        })
    }

    /// Whether the comparison's lines have yet to be broken for `available`.
    pub(super) fn needs_diff_wrap(&self, available: f32) -> bool {
        let Some(key) = self.wrap_key(available) else {
            return false;
        };
        let measured = self
            .diff_layout()
            .and_then(|layout| layout.wrapped(key.mode))
            .and_then(|wrapped| wrapped.key.as_ref());
        // One at a time: a pane being resized asks again as each lands.
        measured != Some(&key)
            && self
                .measuring_wrap
                .as_ref()
                .is_none_or(|measuring| !Arc::ptr_eq(&measuring.key.model, &key.model))
    }

    pub(super) fn measure_diff_wrap(
        &mut self,
        card: CardId,
        available: f32,
    ) -> Task<RepositoryAction> {
        if !self.needs_diff_wrap(available) {
            return Task::none();
        }
        let Some(key) = self.wrap_key(available) else {
            return Task::none();
        };
        let cancellation = CancellationToken::new();
        self.measuring_wrap = Some(Measuring {
            key: key.clone(),
            cancellation: cancellation.clone(),
        });
        cosmic::task::future(async move {
            let work = key.clone();
            let rows = tokio::task::spawn_blocking(move || measure(&work, &cancellation))
                .await
                .ok()
                .flatten();
            RepositoryAction::DiffWrapMeasured {
                card,
                measured: Box::new(DiffWrapMeasured { key, rows }),
            }
        })
    }

    /// What the measurement on its way will find.
    #[cfg(test)]
    pub(super) fn measured_diff_wrap(&self) -> Option<DiffWrapMeasured> {
        let measuring = self.measuring_wrap.as_ref()?;
        Some(DiffWrapMeasured {
            key: measuring.key.clone(),
            rows: measure(&measuring.key, &measuring.cancellation),
        })
    }

    pub(super) fn install_diff_wrap(
        &mut self,
        measured: DiffWrapMeasured,
    ) -> Task<RepositoryAction> {
        let DiffWrapMeasured { key, rows } = measured;
        if self
            .measuring_wrap
            .as_ref()
            .is_none_or(|measuring| measuring.key != key)
        {
            return Task::none();
        }
        self.measuring_wrap = None;
        let mode = key.mode;
        let anchor = self.current_diff_viewport();
        let Some((_, DiffState::Ready(RenderedDiff::Text { model, .. }, layout))) = self
            .diffs
            .iter_mut()
            .find(|(basis, _)| *basis == self.diff_basis)
        else {
            return Task::none();
        };
        // Highlighting that arrived meanwhile left the rows as they were.
        if !Arc::ptr_eq(&model.before, &key.model.before)
            || !Arc::ptr_eq(&model.after, &key.model.after)
            || model.row_count(mode) != key.model.row_count(mode)
        {
            return Task::none();
        }
        layout.set_wrapped(
            mode,
            Some(Wrapped {
                width: key.width,
                // A worker that failed leaves one line to a row, and isn't
                // asked the same again.
                rows: rows.unwrap_or_default(),
                key: Some(key),
            }),
        );
        if mode != self.diff_mode {
            return Task::none();
        }
        self.apply_diff_viewport(anchor);
        self.capture_diff_viewport();
        self.restore_visible_scroll()
    }
}

fn measure(key: &WrapKey, cancellation: &CancellationToken) -> Option<Vec<(usize, u16)>> {
    crate::diff_view::wrapped_rows(
        &key.model,
        key.mode,
        key.font,
        key.size,
        key.width,
        key.dark,
        cancellation,
    )
    .ok()
}

/// Where a comparison's lines break, measured for what `key` says.
#[derive(Debug, Clone)]
pub struct DiffWrapMeasured {
    key: WrapKey,
    rows: Option<Vec<(usize, u16)>>,
}

//! Ranges of the grid.

use crate::{ffi, screen::GridRef};

/// The cells from one grid reference to another, valid as long as both are.
///
/// Format it only with the terminal its references came from: the lifetime
/// ties it to a borrow of a terminal, not to which one.
#[derive(Clone, Debug)]
pub struct Selection<'t> {
    pub(crate) inner: ffi::Selection,
    _refs: std::marker::PhantomData<GridRef<'t>>,
}

impl<'t> Selection<'t> {
    /// The cells from `start` to `end`: running across rows in reading order,
    /// or the columns between them on every row when `rectangle` is set.
    #[must_use]
    pub fn new(start: GridRef<'t>, end: GridRef<'t>, rectangle: bool) -> Self {
        Self {
            inner: ffi::Selection {
                start: start.inner,
                end: end.inner,
                rectangle,
            },
            _refs: std::marker::PhantomData,
        }
    }
}

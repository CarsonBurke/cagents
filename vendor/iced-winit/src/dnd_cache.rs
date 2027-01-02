//! Per-window cache of registered drag-and-drop destination rectangles.
//!
//! `UserInterface::build` collects destination rectangles on every window
//! rebuild; comparing them against the last list registered with the platform
//! clipboard avoids redundant cross-thread DnD registrations on unchanged
//! frames.

pub use dnd::{DndAction, DndDestinationRectangle, Rectangle};

/// Tracks the last DnD destination rectangles registered for a window.
#[derive(Debug, Default, Clone)]
pub struct DndRectanglesCache {
    last: Vec<DndDestinationRectangle>,
}

impl DndRectanglesCache {
    /// Creates an empty cache with no registered destinations.
    pub fn new() -> Self {
        Self::default()
    }

    /// Suggested capacity for collecting the next frame's rectangles.
    pub fn capacity(&self) -> usize {
        self.last.len()
    }

    /// Compares `next` against the last registered rectangles.
    ///
    /// Returns `Some(next)` and updates the cache when the platform
    /// registration must change, or `None` when the rectangles are identical
    /// (including an initial empty-to-empty frame) and registration can be
    /// skipped.
    pub fn update(
        &mut self,
        next: Vec<DndDestinationRectangle>,
    ) -> Option<Vec<DndDestinationRectangle>> {
        if dnd_rectangles_eq(&self.last, &next) {
            return None;
        }
        self.last = next.clone();
        Some(next)
    }

    /// Clears the cached registration so the next build re-registers its
    /// rectangles if any are present.
    pub fn clear(&mut self) {
        self.last.clear();
    }
}

fn dnd_rectangles_eq(
    a: &[DndDestinationRectangle],
    b: &[DndDestinationRectangle],
) -> bool {
    a.len() == b.len()
        && a.iter().zip(b.iter()).all(|(left, right)| {
            left.id == right.id
                && left.rectangle.x.to_bits() == right.rectangle.x.to_bits()
                && left.rectangle.y.to_bits() == right.rectangle.y.to_bits()
                && left.rectangle.width.to_bits()
                    == right.rectangle.width.to_bits()
                && left.rectangle.height.to_bits()
                    == right.rectangle.height.to_bits()
                && left.actions == right.actions
                && left.preferred == right.preferred
                && left.mime_types == right.mime_types
        })
}

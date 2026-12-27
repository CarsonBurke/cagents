//! Where Find's matches are in the whole conversation, as data passed to the
//! scrollbar ticks renderer.

/// How finely the unloaded history on either side is told apart: more so
/// than any scrollbar is tall, so that what is kept of its matches is
/// bounded and no less is seen.
pub const PARTS: f32 = 4096.0;

/// Where a match is.
#[derive(Clone, Debug, PartialEq)]
pub enum Place {
    /// This part of the way through the history before the loaded window.
    Before(f32),
    /// In this item of the window, or this part of the way through it where
    /// no row says where the item is.
    Loaded(String, f32),
    /// This part of the way through the history after the window.
    After(f32),
}

impl Place {
    /// Whether no scrollbar would show the two apart, wherever the rows are.
    pub fn meets(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Before(one), Self::Before(two)) | (Self::After(one), Self::After(two)) => {
                (one * PARTS) as u32 == (two * PARTS) as u32
            }
            _ => false,
        }
    }
}

/// What the ticks are made from, which says when they are to be made anew.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Source {
    /// Changes with the listed matches and their places.
    pub listing: u64,
    /// Which of them the reader is at.
    pub current: Option<usize>,
    /// The first item of the window, and the one after its last.
    pub window: (u64, u64),
    /// How many items there are before the window and after it.
    pub around: (u64, u64),
}

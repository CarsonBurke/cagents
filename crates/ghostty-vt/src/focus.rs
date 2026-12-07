//! Focus reports (mode 1004).

use crate::{
    error::{Result, from_result_with_len},
    ffi,
};

/// The terminal gained or lost focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    #[expect(missing_docs, reason = "self-explanatory")]
    Gained,
    #[expect(missing_docs, reason = "self-explanatory")]
    Lost,
}

impl Event {
    /// Writes the report into `buf` and returns its length.
    pub fn encode(self, buf: &mut [u8]) -> Result<usize> {
        let event = match self {
            Self::Gained => ffi::FocusEvent::GAINED,
            Self::Lost => ffi::FocusEvent::LOST,
        };
        let mut written = 0;
        // SAFETY: `buf` is writable for its length.
        let result = unsafe {
            ffi::ghostty_focus_encode(event, buf.as_mut_ptr(), buf.len(), &raw mut written)
        };
        from_result_with_len(result, written)
    }
}

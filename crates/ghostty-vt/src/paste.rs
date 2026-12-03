//! Encoding pasted text.

use crate::{
    error::{Result, from_result_with_len},
    ffi,
};

/// Writes `data` as a paste into `buf` and returns its length: framed when
/// `bracketed`, and with the control characters that could act on the
/// terminal or the tty replaced. `data` is rewritten in the process.
pub fn encode(data: &mut [u8], bracketed: bool, buf: &mut [u8]) -> Result<usize> {
    let mut written = 0;
    // SAFETY: both buffers are writable for their lengths.
    let result = unsafe {
        ffi::ghostty_paste_encode(
            data.as_mut_ptr().cast(),
            data.len(),
            bracketed,
            buf.as_mut_ptr(),
            buf.len(),
            &raw mut written,
        )
    };
    from_result_with_len(result, written)
}

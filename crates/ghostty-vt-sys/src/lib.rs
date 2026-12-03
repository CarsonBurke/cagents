//! Raw bindings to [libghostty-vt](https://lib.ghostty.org/vt/)'s C ABI,
//! generated from the headers of the release `upstream/SHA256SUMS` pins.
//!
//! The ABI is stable across 1.x: later minor releases only add functions,
//! types, enum values and trailing fields of sized structs, so these bindings
//! stay valid against any later 1.x library. The `ghostty-vt` crate wraps the
//! parts the terminal uses.
#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals)]
#![allow(clippy::all, rustdoc::all, missing_docs, unsafe_op_in_unsafe_fn)]

// Track the compilation in this checkout; see docs/development.md.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

mod bindings;

pub use bindings::*;

/// A sized FFI struct with its `size` field set, as the C API requires.
#[macro_export]
macro_rules! sized {
    ($ty:ty) => {{
        let mut value = <$ty as ::std::default::Default>::default();
        value.size = ::std::mem::size_of::<$ty>();
        value
    }};
}

impl From<&str> for bindings::String {
    fn from(value: &str) -> Self {
        Self {
            ptr: value.as_ptr(),
            len: value.len(),
        }
    }
}

impl bindings::String {
    /// The bytes this string points at.
    ///
    /// # Safety
    ///
    /// The string must point at `len` initialized bytes that outlive `'a`.
    pub unsafe fn as_bytes<'a>(self) -> &'a [u8] {
        if self.len == 0 {
            &[]
        } else {
            // SAFETY: upheld by the caller.
            unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
        }
    }
}

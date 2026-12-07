//! The errors libghostty-vt reports.

use crate::ffi;

/// A libghostty-vt result.
pub type Result<T> = std::result::Result<T, Error>;

/// Why a libghostty-vt call failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// An allocation failed.
    OutOfMemory,
    /// An argument was invalid, or the library does not know the request.
    InvalidValue,
    /// A buffer was too small.
    OutOfSpace {
        /// The bytes or elements the call needs, when it reports them.
        required: usize,
    },
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OutOfMemory => f.write_str("out of memory"),
            Self::InvalidValue => f.write_str("invalid value"),
            Self::OutOfSpace { required } => write!(f, "out of space, {required} bytes required"),
        }
    }
}

impl std::error::Error for Error {}

fn error(code: ffi::Result::Type, required: usize) -> Error {
    match code {
        ffi::Result::OUT_OF_MEMORY => Error::OutOfMemory,
        ffi::Result::OUT_OF_SPACE => Error::OutOfSpace { required },
        _ => Error::InvalidValue,
    }
}

pub(crate) fn from_result(code: ffi::Result::Type) -> Result<()> {
    match code {
        ffi::Result::SUCCESS => Ok(()),
        code => Err(error(code, 0)),
    }
}

/// `NO_VALUE` is `None`.
pub(crate) fn from_optional_result<T>(code: ffi::Result::Type, value: T) -> Result<Option<T>> {
    match code {
        ffi::Result::SUCCESS => Ok(Some(value)),
        ffi::Result::NO_VALUE => Ok(None),
        code => Err(error(code, 0)),
    }
}

/// `len` is what the call wrote, or on `OUT_OF_SPACE` what it needs.
pub(crate) fn from_result_with_len(code: ffi::Result::Type, len: usize) -> Result<usize> {
    match code {
        ffi::Result::SUCCESS => Ok(len),
        code => Err(error(code, len)),
    }
}

/// Checks a setter that only fails for arguments this crate's types rule out,
/// such as a null handle or an enumeration value the library does not know.
pub(crate) fn infallible(code: ffi::Result::Type) {
    debug_assert_eq!(
        code,
        ffi::Result::SUCCESS,
        "libghostty-vt rejected a typed argument"
    );
}

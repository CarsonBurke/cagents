//! Access the clipboard.
use window_clipboard::mime::{AllowedMimeTypes, AsMimeTypes};

use crate::core::clipboard::Kind;
pub use crate::core::clipboard::{
    ReadError, ReadResult, WriteError, WriteResult,
};
use crate::futures::futures::channel::oneshot;
use crate::task::{self, Task};

/// A clipboard action to be performed by some [`Task`].
///
/// [`Task`]: crate::Task
pub enum Action {
    /// Read the clipboard and produce `String` with the result.
    Read {
        /// The clipboard target.
        target: Kind,
        /// The channel to send the read contents.
        channel: oneshot::Sender<ReadResult<String>>,
    },

    /// Write the given contents to the clipboard.
    Write {
        /// The clipboard target.
        target: Kind,
        /// The contents to be written.
        contents: String,
    },

    /// Write to the standard clipboard if the guard permits it at delivery.
    WriteIf {
        /// The contents to be written.
        contents: String,
        /// The guard evaluated by the windowing shell before writing.
        is_current: Box<dyn FnOnce() -> bool + Send>,
        /// The channel to send the outcome, if anyone asked. It is dropped
        /// when the guard refuses the write.
        written: Option<oneshot::Sender<WriteResult>>,
    },

    /// Write the given contents to the clipboard.
    WriteData(Box<dyn AsMimeTypes + Send + Sync + 'static>, Kind),

    /// Write MIME data to the standard clipboard if the guard permits it at delivery.
    WriteDataIf {
        /// The contents to be written.
        contents: Box<dyn AsMimeTypes + Send + Sync + 'static>,
        /// The guard evaluated by the windowing shell before writing.
        is_current: Box<dyn FnOnce() -> bool + Send>,
        /// The channel to send the outcome, if anyone asked. It is dropped
        /// when the guard refuses the write.
        written: Option<oneshot::Sender<WriteResult>>,
    },

    #[allow(clippy::type_complexity)]
    /// Read the clipboard and produce `T` with the result.
    ReadData(
        Vec<String>,
        oneshot::Sender<ReadResult<(Vec<u8>, String)>>,
        Kind,
    ),
}

impl std::fmt::Debug for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read { channel: _, target } => {
                write!(f, "Action::Read{target:?}")
            }
            Self::Write {
                contents: _,
                target,
            } => {
                write!(f, "Action::Write({target:?})")
            }
            Self::WriteIf { .. } => write!(f, "Action::WriteIf"),
            Self::WriteData(_, target) => {
                write!(f, "Action::WriteData({target:?})")
            }
            Self::WriteDataIf { .. } => write!(f, "Action::WriteDataIf"),
            Self::ReadData(_, _, target) => {
                write!(f, "Action::ReadData({target:?})")
            }
        }
    }
}

/// Read the current contents of the clipboard.
pub fn read() -> Task<Option<String>> {
    read_result().map(Result::unwrap_or_default)
}

/// Read clipboard text and distinguish transfer failure from missing text.
pub fn read_result() -> Task<ReadResult<String>> {
    read_text(Kind::Standard)
}

/// Read the current contents of the primary clipboard.
pub fn read_primary() -> Task<Option<String>> {
    read_text(Kind::Primary).map(Result::unwrap_or_default)
}

fn read_text(target: Kind) -> Task<ReadResult<String>> {
    task::oneshot(|channel| {
        crate::Action::Clipboard(Action::Read { target, channel })
    })
}

/// Write the given contents to the clipboard.
pub fn write<T>(contents: String) -> Task<T> {
    task::effect(crate::Action::Clipboard(Action::Write {
        target: Kind::Standard,
        contents,
    }))
}

/// Write the contents if the guard still permits it when the shell writes.
pub fn write_if<T>(
    contents: String,
    is_current: impl FnOnce() -> bool + Send + 'static,
) -> Task<T> {
    task::effect(crate::Action::Clipboard(Action::WriteIf {
        contents,
        is_current: Box::new(is_current),
        written: None,
    }))
}

/// Like [`write_if`], and produces the outcome of the write, or nothing when
/// the guard refuses it.
pub fn write_if_result(
    contents: String,
    is_current: impl FnOnce() -> bool + Send + 'static,
) -> Task<WriteResult> {
    task::oneshot(|written| {
        crate::Action::Clipboard(Action::WriteIf {
            contents,
            is_current: Box::new(is_current),
            written: Some(written),
        })
    })
}

/// Write the given contents to the primary clipboard.
pub fn write_primary<Message>(contents: String) -> Task<Message> {
    task::effect(crate::Action::Clipboard(Action::Write {
        target: Kind::Primary,
        contents,
    }))
}
/// Read the current contents of the clipboard.
pub fn read_data<T: AllowedMimeTypes>() -> Task<Option<T>> {
    read_data_result().map(Result::unwrap_or_default)
}

/// Read typed clipboard data and distinguish transfer failure from missing data.
pub fn read_data_result<T: AllowedMimeTypes>() -> Task<ReadResult<T>> {
    read_typed(Kind::Standard)
}

fn read_typed<T: AllowedMimeTypes>(kind: Kind) -> Task<ReadResult<T>> {
    task::oneshot(|tx| {
        crate::Action::Clipboard(Action::ReadData(
            T::allowed().into(),
            tx,
            kind,
        ))
    })
    .map(|result| {
        result.map(|data| data.and_then(|data| T::try_from(data).ok()))
    })
}

/// Write the given contents to the clipboard.
pub fn write_data<Message>(
    contents: impl AsMimeTypes + std::marker::Sync + std::marker::Send + 'static,
) -> Task<Message> {
    task::effect(crate::Action::Clipboard(Action::WriteData(
        Box::new(contents),
        Kind::Standard,
    )))
}

/// Write MIME data if the guard still permits it when the shell writes.
pub fn write_data_if<Message>(
    contents: impl AsMimeTypes + Send + Sync + 'static,
    is_current: impl FnOnce() -> bool + Send + 'static,
) -> Task<Message> {
    task::effect(crate::Action::Clipboard(Action::WriteDataIf {
        contents: Box::new(contents),
        is_current: Box::new(is_current),
        written: None,
    }))
}

/// Like [`write_data_if`], and produces the outcome of the write, or nothing
/// when the guard refuses it.
pub fn write_data_if_result(
    contents: impl AsMimeTypes + Send + Sync + 'static,
    is_current: impl FnOnce() -> bool + Send + 'static,
) -> Task<WriteResult> {
    task::oneshot(|written| {
        crate::Action::Clipboard(Action::WriteDataIf {
            contents: Box::new(contents),
            is_current: Box::new(is_current),
            written: Some(written),
        })
    })
}

/// Read from the primary clipboard
pub fn read_primary_data<T: AllowedMimeTypes>() -> Task<Option<T>> {
    read_typed(Kind::Primary).map(Result::unwrap_or_default)
}

/// Write the given contents to the clipboard.
pub fn write_primary_data<Message>(
    contents: impl AsMimeTypes + std::marker::Sync + std::marker::Send + 'static,
) -> Task<Message> {
    task::effect(crate::Action::Clipboard(Action::WriteData(
        Box::new(contents),
        Kind::Primary,
    )))
}

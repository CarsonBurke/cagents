//! A picture pasted in a chat on another computer. Until that computer has it,
//! this window is all that does, so it is in a file beside the window's store
//! before it starts on its way.

use std::{
    io,
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
};

use cagents_window_store::{CarriedFile, CarriedFiles};

use super::clipboard_image::{Image, StagingError};

const UNREADABLE: &str = "The pasted image can't be read any more. Paste it again.";

/// Its clones are one picture: wherever a draft went with it, it is in its
/// file as soon as one of them is.
#[derive(Clone, Debug)]
pub(in crate::app) struct Picture(Arc<Pasted>);

#[derive(Debug)]
struct Pasted {
    mime: String,
    byte_len: usize,
    /// The picture itself, until it is in its file.
    memory: Mutex<Option<Image>>,
    file: OnceLock<CarriedFile>,
}

impl PartialEq for Picture {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl From<Image> for Picture {
    fn from(image: Image) -> Self {
        Self(Arc::new(Pasted {
            mime: image.mime().to_owned(),
            byte_len: image.bytes().len(),
            memory: Mutex::new(Some(image)),
            file: OnceLock::new(),
        }))
    }
}

#[cfg(test)]
impl Picture {
    /// One that holds `bytes`, in a file if there are `files`.
    pub(in crate::app) fn for_test(bytes: &[u8], files: Option<&CarriedFiles>) -> Self {
        let image = Image::try_from((bytes.to_vec(), "image/png".to_owned())).unwrap();
        let picture = Self::from(image);
        if let Some(files) = files {
            picture.keep(files).unwrap();
        }
        picture
    }

    pub(in crate::app) fn bytes_for_test(&self) -> Vec<u8> {
        self.load().unwrap().bytes().to_vec()
    }
}

impl Picture {
    /// One that an earlier process of this window put in `file`.
    pub(in crate::app) fn found(file: CarriedFile, mime: String) -> Self {
        Self(Arc::new(Pasted {
            mime,
            byte_len: usize::try_from(file.len()).unwrap_or(usize::MAX),
            memory: Mutex::new(None),
            file: OnceLock::from(file),
        }))
    }

    /// How much room it takes, in memory or on disk.
    pub(super) fn byte_len(&self) -> usize {
        self.0.byte_len
    }

    pub(in crate::app) fn mime(&self) -> &str {
        &self.0.mime
    }

    /// Where it is on disk, once it is.
    pub(in crate::app) fn file(&self) -> Option<&CarriedFile> {
        self.0.file.get()
    }

    fn memory(&self) -> MutexGuard<'_, Option<Image>> {
        self.0.memory.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The picture itself. May wait for the disk.
    pub(super) fn load(&self) -> Result<Image, StagingError> {
        let memory = self.memory().clone();
        if let Some(image) = memory {
            return Ok(image);
        }
        let unreadable = || StagingError::Refused(UNREADABLE.into());
        let file = self.file().ok_or_else(unreadable)?;
        let bytes = file.read().map_err(|error| {
            tracing::warn!(%error, "could not read a pasted picture again");
            match error.kind() {
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData => unreadable(),
                // It can still be sent from its file later.
                _ => StagingError::Failed("Could not read the pasted image.".into()),
            }
        })?;
        Image::try_from((bytes, self.0.mime.clone())).map_err(|_| unreadable())
    }

    /// Moves it from memory to a file among `files`. Waits for the disk.
    pub(super) fn keep(&self, files: &CarriedFiles) -> io::Result<()> {
        let Some(image) = self.memory().clone() else {
            return Ok(());
        };
        let file = files.keep(image.bytes())?;
        let _ = self.0.file.set(file);
        *self.memory() = None;
        Ok(())
    }
}

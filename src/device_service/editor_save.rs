//! Transfers an editor buffer that does not fit in one device request.
//! Only Finish can publish it, using the ordinary repository write.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::fs_safety::FileRevision;

pub const PART_BYTES: usize = crate::terminal_ipc::MAX_INPUT_BYTES;

/// The destination, expectation and integrity check for one save.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Start {
    pub worktree: PathBuf,
    pub path: PathBuf,
    pub revision: FileRevision,
    pub content_hash: Option<[u8; 32]>,
    pub total: u32,
    pub digest: [u8; 32],
}

/// Each connection can stage one save. The client opens a fresh connection per save.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Begin(Start),
    Append { offset: u32, bytes: Vec<u8> },
    Finish,
}

#[cfg(feature = "ui")]
pub(super) use send::send;

#[cfg(feature = "ui")]
mod send {
    use super::{PART_BYTES, Request, Start};
    use crate::{
        control::ControlError,
        device_service::{FileSaveFailure, Operation, Reply, editor_save_failure, reader_message},
        repository::{
            RepositoryReply, RepositoryRequest,
            editor_file::{
                FileReadReply, FileReadRequest, FileWriteOutcome, FileWriteRequest,
                MAX_EDITABLE_FILE_BYTES, SaveExpectation,
            },
        },
    };

    // Leave room for the device request envelope.
    const MAX_SAVE_REQUEST_BYTES: usize = crate::terminal_ipc::MAX_CLIENT_FRAME_BYTES - 4096;

    fn known(message: String) -> FileSaveFailure {
        FileSaveFailure {
            message,
            outcome_unknown: false,
        }
    }

    pub(in super::super) fn send(
        request: FileWriteRequest,
        multipart: bool,
        mut ask: impl FnMut(Operation) -> Result<Reply, ControlError>,
    ) -> Result<FileWriteOutcome, FileSaveFailure> {
        let name = request
            .path
            .file_name()
            .unwrap_or(request.path.as_os_str())
            .to_string_lossy();
        if request.content.len() as u64 > MAX_EDITABLE_FILE_BYTES {
            return Err(known(format!(
                "{name} is larger than the 8 MiB editor limit."
            )));
        }
        let paths = [&request.worktree, &request.path]
            .into_iter()
            .map(|path| json_string_len(&path.to_string_lossy()))
            .sum::<usize>();
        let fits_frame = request.content.len() <= MAX_SAVE_REQUEST_BYTES
            && json_string_len(&request.content) + paths + 1024 <= MAX_SAVE_REQUEST_BYTES;
        let reply = if fits_frame {
            let encoded = serde_json::to_string(&RepositoryRequest::WriteFile(request))
                .map_err(|error| known(error.to_string()))?;
            ask(Operation::Repository(encoded)).map_err(editor_save_failure)?
        } else if multipart {
            if request.unless_read_only && is_read_only(&request, &mut ask)? {
                return Ok(FileWriteOutcome::ReadOnly);
            }
            send_parts(request, ask)?
        } else {
            return Err(known(format!(
                "{name} is too large to save to the device from here. Edit it in a terminal on the device."
            )));
        };
        let outcome = match reply {
            Reply::Repository(encoded) => serde_json::from_str::<RepositoryReply>(&encoded)
                .map_err(|error| error.to_string())
                .and_then(RepositoryReply::into_file_written),
            _ => Err("The device answered the save with something else.".into()),
        };
        outcome.map_err(|error| FileSaveFailure {
            message: format!("The device's answer to the save could not be read: {error}"),
            outcome_unknown: true,
        })
    }

    /// How many bytes a JSON string takes, including quotes and escapes.
    fn json_string_len(text: &str) -> usize {
        text.bytes()
            .map(|byte| match byte {
                b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => 2,
                0..0x20 => 6,
                _ => 1,
            })
            .sum::<usize>()
            + 2
    }

    /// Whether the permissions of the file `request` replaces let nobody write
    /// it. The parts of a save can't carry that question, so it is asked just
    /// before them.
    fn is_read_only(
        request: &FileWriteRequest,
        ask: &mut impl FnMut(Operation) -> Result<Reply, ControlError>,
    ) -> Result<bool, FileSaveFailure> {
        let read = RepositoryRequest::ReadFile(FileReadRequest {
            worktree: request.worktree.clone(),
            path: request.path.clone(),
            offset: 0,
            expected: None,
        });
        let encoded = serde_json::to_string(&read).map_err(|error| known(error.to_string()))?;
        let reply =
            ask(Operation::Repository(encoded)).map_err(|error| known(reader_message(error)))?;
        let Reply::Repository(encoded) = reply else {
            return Err(known("The device answered with something else.".into()));
        };
        serde_json::from_str::<RepositoryReply>(&encoded)
            .map_err(|error| error.to_string())
            .and_then(RepositoryReply::into_file_part)
            .map(|part| {
                matches!(
                    part,
                    FileReadReply::Part {
                        read_only: true,
                        ..
                    }
                )
            })
            .map_err(known)
    }

    fn send_parts(
        request: FileWriteRequest,
        mut ask: impl FnMut(Operation) -> Result<Reply, ControlError>,
    ) -> Result<Reply, FileSaveFailure> {
        let SaveExpectation::Observed {
            revision,
            content_hash,
        } = request.expected
        else {
            return Err(known(
                "Reload this file from the device before saving.".into(),
            ));
        };
        let mut stage = |request| match ask(Operation::RepositorySave(request)) {
            Ok(Reply::RepositorySavePending) => Ok(()),
            Ok(_) => Err(known(
                "The device did not acknowledge a part of the save.".into(),
            )),
            Err(error) => Err(known(reader_message(error))),
        };
        let bytes = request.content.as_bytes();
        stage(Request::Begin(Start {
            worktree: request.worktree,
            path: request.path,
            revision,
            content_hash,
            total: bytes.len() as u32,
            digest: *blake3::hash(bytes).as_bytes(),
        }))?;
        for (index, part) in bytes.chunks(PART_BYTES).enumerate() {
            stage(Request::Append {
                offset: (index * PART_BYTES) as u32,
                bytes: part.to_vec(),
            })?;
        }
        ask(Operation::RepositorySave(Request::Finish)).map_err(editor_save_failure)
    }

    #[cfg(test)]
    mod tests;
}

#[cfg(feature = "host")]
pub use receive::{expire_idle, forget_connection, receive};

#[cfg(feature = "host")]
mod receive {
    use std::{
        collections::HashMap,
        sync::{Mutex, PoisonError},
        time::{Duration, Instant},
    };

    use super::{PART_BYTES, Request, Start};
    use crate::repository::editor_file::{
        FileWriteRequest, MAX_EDITABLE_FILE_BYTES, SaveExpectation,
    };

    const MAX_UPLOADS: usize = 4;
    const MAX_BUFFERED_BYTES: u64 = 2 * MAX_EDITABLE_FILE_BYTES;
    const IDLE: Duration =
        crate::control::DEVICE_OPERATION_DEADLINE.saturating_add(Duration::from_secs(30));
    const INTERRUPTED: &str = "The device did not receive the whole file. Save again.";

    struct Upload {
        start: Start,
        bytes: Vec<u8>,
        touched: Instant,
    }

    impl Upload {
        fn finish(self) -> Result<FileWriteRequest, String> {
            let Self { start, bytes, .. } = self;
            if bytes.len() != start.total as usize {
                return Err(INTERRUPTED.into());
            }
            if blake3::hash(&bytes).as_bytes() != &start.digest {
                return Err("The file changed on its way to the device. Save again.".into());
            }
            let content = String::from_utf8(bytes)
                .map_err(|_| "The device received invalid text. Save again.")?;
            Ok(FileWriteRequest {
                worktree: start.worktree,
                path: start.path,
                expected: SaveExpectation::Observed {
                    revision: start.revision,
                    content_hash: start.content_hash,
                },
                // Asked before the first part was sent.
                unless_read_only: false,
                content,
            })
        }
    }

    #[derive(Default)]
    struct Uploads {
        pending: HashMap<u64, Upload>,
        publishing: HashMap<u64, u32>,
    }

    impl Uploads {
        fn expire(&mut self, now: Instant) -> Option<Instant> {
            self.pending.retain(|_, upload| now < upload.touched + IDLE);
            self.pending
                .values()
                .map(|upload| upload.touched + IDLE)
                .min()
        }

        fn receive(
            &mut self,
            connection: u64,
            request: Request,
            now: Instant,
        ) -> Result<Option<Upload>, String> {
            self.expire(now);
            match request {
                Request::Begin(start) => {
                    let total = u64::from(start.total);
                    if total > MAX_EDITABLE_FILE_BYTES {
                        return Err("The file exceeds the device's 8 MiB editor limit.".into());
                    }
                    if self.pending.contains_key(&connection)
                        || self.publishing.contains_key(&connection)
                    {
                        return Err("This connection already has a save in progress.".into());
                    }
                    let reserved: u64 = self
                        .pending
                        .values()
                        .map(|upload| upload.start.total)
                        .chain(self.publishing.values().copied())
                        .map(u64::from)
                        .sum();
                    if self.pending.len() + self.publishing.len() >= MAX_UPLOADS
                        || reserved + total > MAX_BUFFERED_BYTES
                    {
                        return Err(
                            "The device is receiving other saves. Wait, then save again.".into(),
                        );
                    }
                    let bytes = Vec::with_capacity(total as usize);
                    self.pending.insert(
                        connection,
                        Upload {
                            start,
                            bytes,
                            touched: now,
                        },
                    );
                }
                Request::Append { offset, bytes } => {
                    let upload = self.pending.get_mut(&connection).ok_or(INTERRUPTED)?;
                    if offset as usize != upload.bytes.len()
                        || bytes.is_empty()
                        || bytes.len() > PART_BYTES
                        || upload.bytes.len() + bytes.len() > upload.start.total as usize
                    {
                        self.pending.remove(&connection);
                        return Err(INTERRUPTED.into());
                    }
                    upload.bytes.extend_from_slice(&bytes);
                    upload.touched = now;
                }
                Request::Finish => {
                    let upload = self.pending.remove(&connection).ok_or(INTERRUPTED)?;
                    self.publishing.insert(connection, upload.start.total);
                    return Ok(Some(upload));
                }
            }
            Ok(None)
        }
    }

    static UPLOADS: Mutex<Option<Uploads>> = Mutex::new(None);

    struct Publication(u64);

    impl Drop for Publication {
        fn drop(&mut self) {
            if let Some(uploads) = UPLOADS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_mut()
            {
                uploads.publishing.remove(&self.0);
            }
        }
    }

    pub fn receive<R>(
        connection: u64,
        request: Request,
        publish: impl FnOnce(FileWriteRequest) -> Result<R, String>,
    ) -> Result<Option<R>, String> {
        let (completed, arm_deadline) = {
            let mut uploads = UPLOADS.lock().unwrap_or_else(PoisonError::into_inner);
            let uploads = uploads.get_or_insert_with(Uploads::default);
            let was_empty = uploads.pending.is_empty();
            let completed = uploads.receive(connection, request, Instant::now())?;
            (completed, was_empty && !uploads.pending.is_empty())
        };
        if arm_deadline {
            crate::daemon::wake();
        }
        let Some(upload) = completed else {
            return Ok(None);
        };
        // Keep this buffer in the budget through digest checking and publication,
        // including any wait for the worktree or file lock.
        let _publication = Publication(connection);
        publish(upload.finish()?).map(Some)
    }

    pub fn expire_idle(now: Instant) -> Option<Instant> {
        UPLOADS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .and_then(|uploads| uploads.expire(now))
    }

    pub fn forget_connection(connection: u64) {
        if let Some(uploads) = UPLOADS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            uploads.pending.remove(&connection);
        }
    }

    #[cfg(test)]
    mod tests;
}

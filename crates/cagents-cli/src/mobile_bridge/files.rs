//! Files a phone sends to go with a message.
//!
//! A phone sends each file in parts, as a device window does, and the bridge
//! hands them to the daemon's store for such files
//! ([`cagents::device_service::file_upload`]), which writes them to disk as
//! they come, checks the whole file's digest and answers the attachment by its
//! path there. The provider then takes it as it takes any file attached on the
//! desktop.
//!
//! A staged file is this connection's alone, under an identifier the phone
//! chose and a folder the bridge did; nothing the phone sends is ever a path.
//! It leaves the [`Ledger`] with the one message that takes it, so the same
//! message can't be sent with it twice, and what no message took is removed
//! when the phone drops it or the connection ends. A bridge that is killed
//! leaves its files to the store, which keeps none for long.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use cagents::{
    agent::Provider,
    chat,
    control::{ControlClient, ControlError},
    device_service::{Operation, Reply, file_upload},
};
use cagents_mobile_api as api;
use uuid::Uuid;

use super::{Outbox, Welcomed, bad_request, conversation, not_given, work::error};

/// Parts that may wait for the one being stored. A phone sends the next once
/// the last was answered.
const WAITING_PARTS: usize = 2;

const INTERRUPTED: &str = "The file didn't arrive whole. Send it again.";

/// The files staged on one connection and not sent.
pub struct Ledger {
    held: Mutex<Held>,
    /// Where the daemon keeps them, from which it removes the unsent.
    store: Option<PathBuf>,
}

impl Default for Ledger {
    fn default() -> Self {
        Self {
            held: Mutex::default(),
            store: file_upload::store_directory(),
        }
    }
}

#[derive(Default)]
struct Held {
    /// The connection ended: nothing more is kept.
    closed: bool,
    files: HashMap<Uuid, File>,
}

struct File {
    /// Names its transfer to the store, which picks the file's folder itself.
    stored: Uuid,
    name: String,
    total: u64,
    sha256: String,
    received: u64,
    /// Where the store keeps it, once whole.
    path: Option<PathBuf>,
}

impl Ledger {
    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Removes the file the store keeps at `path`. It removes a partial one
    /// itself.
    fn remove(&self, path: Option<&Path>) {
        if let Some((store, path)) = self.store.as_deref().zip(path)
            && let Err(error) = file_upload::remove(store, path)
        {
            eprintln!("cagents daemon bridge --mobile: could not remove an unsent file: {error}");
        }
    }

    /// Admits `part`, `bytes` long, and answers what its file's transfer to
    /// the store is called.
    fn admit(&self, upload: Uuid, part: &api::FilePart, bytes: u64) -> Result<Uuid, api::Error> {
        let mut held = self.held();
        if held.closed {
            return Err(error(api::ErrorCode::Unavailable, INTERRUPTED));
        }
        if part.offset == 0 {
            if held.files.contains_key(&upload) {
                return Err(bad_request("That file was already sent."));
            }
            if held.files.len() >= api::MAX_UPLOAD_FILES {
                return Err(bad_request(&format!(
                    "Up to {} files go with one message.",
                    api::MAX_UPLOAD_FILES
                )));
            }
            let staged: u64 = held.files.values().map(|file| file.total).sum();
            if staged + part.total > api::MAX_STAGED_BYTES {
                return Err(bad_request(&format!(
                    "The files are over {} together.",
                    cagents::artifact::size_label(api::MAX_STAGED_BYTES)
                )));
            }
            let stored = Uuid::new_v4();
            held.files.insert(
                upload,
                File {
                    stored,
                    name: part.name.clone(),
                    total: part.total,
                    sha256: part.sha256.clone(),
                    received: 0,
                    path: None,
                },
            );
            return Ok(stored);
        }
        let expected = held.files.get(&upload).filter(|file| {
            file.path.is_none()
                && file.received == part.offset
                && bytes <= file.total - file.received
                && file.name == part.name
                && file.total == part.total
                && file.sha256 == part.sha256
        });
        match expected {
            Some(file) => Ok(file.stored),
            None => Err(bad_request(INTERRUPTED)),
        }
    }

    /// Records that the store has `received` bytes of `upload`, and all of it
    /// at `path` when it says so. A file dropped meanwhile is removed.
    fn advance(
        &self,
        upload: Uuid,
        received: u64,
        path: Option<PathBuf>,
    ) -> Result<(), api::Error> {
        let mut held = self.held();
        if let Some(file) = held.files.get_mut(&upload) {
            file.received = received;
            file.path = path;
            return Ok(());
        }
        drop(held);
        self.remove(path.as_deref());
        Err(error(api::ErrorCode::Unavailable, INTERRUPTED))
    }

    /// Drops `upload`, whole or not.
    fn discard(&self, upload: Uuid) {
        let file = self.held().files.remove(&upload);
        if let Some(file) = file {
            self.remove(file.path.as_deref());
        }
    }

    /// Drops `upload` if it isn't whole.
    fn abandon(&self, upload: Uuid) {
        self.held()
            .files
            .retain(|held, file| *held != upload || file.path.is_some());
    }

    /// Whether a file has begun and isn't whole.
    fn arriving(&self) -> bool {
        self.held().files.values().any(|file| file.path.is_none())
    }

    /// Forgets the files that weren't whole when the store's connection ended.
    fn interrupted(&self) {
        self.held().files.retain(|_, file| file.path.is_some());
    }

    /// Takes the whole files `uploads` name for one message.
    pub fn take(self: &Arc<Self>, uploads: &[String]) -> Result<Taken, api::Error> {
        let mut taken = Taken {
            ledger: self.clone(),
            files: Vec::with_capacity(uploads.len().min(api::MAX_UPLOAD_FILES)),
        };
        if uploads.is_empty() || uploads.len() > api::MAX_UPLOAD_FILES {
            return Err(bad_request(&format!(
                "Send 1 to {} files with a message.",
                api::MAX_UPLOAD_FILES
            )));
        }
        for upload in uploads {
            let mut held = self.held();
            let file = Uuid::parse_str(upload).ok().and_then(|upload| {
                held.files
                    .get(&upload)
                    .is_some_and(|file| file.path.is_some())
                    .then_some(upload)
                    .and_then(|upload| held.files.remove(&upload).map(|file| (upload, file)))
            });
            drop(held);
            // What was taken goes back as `taken` is dropped.
            let Some(file) = file else {
                return Err(error(
                    api::ErrorCode::NotFound,
                    "The computer no longer has a file of this message. Send it again.",
                ));
            };
            taken.files.push(file);
        }
        Ok(taken)
    }

    /// Ends the connection's hold: removes every file no message took, and
    /// keeps none that come after.
    pub fn close(&self) {
        let files = {
            let mut held = self.held();
            held.closed = true;
            std::mem::take(&mut held.files)
        };
        for file in files.values() {
            self.remove(file.path.as_deref());
        }
    }
}

/// Files on their way out with a message. Dropped before the message went,
/// they are staged as before.
#[derive(Default)]
pub struct Taken {
    ledger: Arc<Ledger>,
    files: Vec<(Uuid, File)>,
}

impl Taken {
    pub fn attachments(&self) -> Vec<chat::Attachment> {
        self.files
            .iter()
            .filter_map(|(_, file)| file.path.as_deref())
            .map(chat::Attachment::file)
            .collect()
    }

    /// The daemon is being given the message. From here they are the
    /// conversation's, whatever comes of it: a message whose fate isn't known
    /// may name them.
    pub fn sent(mut self) -> Sent {
        Sent {
            ledger: self.ledger.clone(),
            files: std::mem::take(&mut self.files),
        }
    }
}

/// Files given to the daemon with a message it hasn't answered.
pub struct Sent {
    ledger: Arc<Ledger>,
    files: Vec<(Uuid, File)>,
}

impl Sent {
    /// The conversation didn't take the message, so they are staged as
    /// before it.
    pub fn refused(self) {
        drop(Taken {
            ledger: self.ledger,
            files: self.files,
        });
    }
}

impl Drop for Taken {
    fn drop(&mut self) {
        if self.files.is_empty() {
            return;
        }
        let mut held = self.ledger.held();
        if held.closed {
            drop(held);
            for (_, file) in self.files.drain(..) {
                self.ledger.remove(file.path.as_deref());
            }
        } else {
            held.files.extend(self.files.drain(..));
        }
    }
}

enum Job {
    Part {
        id: u64,
        part: api::FilePart,
    },
    /// Files were dropped, which may leave none arriving.
    Dropped,
}

/// The bridge's side of its [`Ledger`]: what stores the parts.
#[derive(Default)]
pub struct Files {
    ledger: Arc<Ledger>,
    jobs: Option<SyncSender<Job>>,
}

impl Files {
    pub fn new(ledger: Arc<Ledger>) -> Self {
        Self { ledger, jobs: None }
    }

    /// Stores `part` off the bridge's thread, which answers request `id`.
    pub(super) fn stage(
        &mut self,
        id: u64,
        part: api::FilePart,
        daemon: Welcomed,
        outbox: &Outbox,
    ) -> Result<(), api::Error> {
        if self.jobs.is_none() {
            let (jobs, waiting) = mpsc::sync_channel(WAITING_PARTS);
            let (ledger, outbox) = (self.ledger.clone(), outbox.clone());
            thread::Builder::new()
                .name("mobile-files".into())
                .spawn(move || store_parts(&waiting, &daemon, &ledger, &outbox))
                .map_err(|failure| {
                    error(
                        api::ErrorCode::Unavailable,
                        &format!("Could not take the file: {failure}"),
                    )
                })?;
            self.jobs = Some(jobs);
        }
        let jobs = self.jobs.as_ref().expect("started above");
        jobs.try_send(Job::Part { id, part })
            .map_err(|refused| match refused {
                TrySendError::Full(_) => error(
                    api::ErrorCode::Unavailable,
                    "The computer is still taking the last part of a file.",
                ),
                TrySendError::Disconnected(_) => error(api::ErrorCode::Unavailable, INTERRUPTED),
            })
    }

    /// Drops the files `uploads` name, those still arriving too.
    pub fn discard(&self, uploads: &[String]) -> Result<(), api::Error> {
        if uploads.len() > api::MAX_UPLOAD_FILES {
            return Err(bad_request("Too many files to drop at once."));
        }
        for upload in uploads {
            let upload =
                Uuid::parse_str(upload).map_err(|_| bad_request("That isn't a staged file."))?;
            self.ledger.discard(upload);
        }
        if let Some(jobs) = &self.jobs {
            // When parts wait, storing them looks for the same.
            let _ = jobs.try_send(Job::Dropped);
        }
        Ok(())
    }

    pub fn take(&self, uploads: &[String]) -> Result<Taken, api::Error> {
        self.ledger.take(uploads)
    }
}

/// Stores each part over one daemon connection, which the store knows a file
/// by. It lasts while a file is arriving; the store drops an unfinished file
/// with it.
fn store_parts(waiting: &Receiver<Job>, daemon: &Welcomed, ledger: &Ledger, outbox: &Outbox) {
    let mut client: Option<ControlClient> = None;
    for job in waiting {
        if let Job::Part { id, part } = job {
            let stored = store_part(part, ledger, |operation| {
                if client.is_none() {
                    client = Some(daemon.connect()?);
                }
                let control = client.as_mut().expect("connected above");
                control.device_operation(operation).map_err(|failure| {
                    if !matches!(failure, ControlError::Remote { .. }) {
                        client = None;
                        ledger.interrupted();
                    }
                    refusal(failure)
                })
            });
            outbox.answer(id, stored.map(|()| api::Reply::default()));
        }
        if !ledger.arriving() {
            client = None;
        }
    }
}

fn store_part(
    part: api::FilePart,
    ledger: &Ledger,
    store: impl FnOnce(Operation) -> Result<Reply, api::Error>,
) -> Result<(), api::Error> {
    let upload =
        Uuid::parse_str(&part.upload).map_err(|_| bad_request("The file has no identifier."))?;
    let stored = store_admitted(upload, part, ledger, store);
    if stored.is_err() {
        // The phone starts over; one that came whole before stays.
        ledger.abandon(upload);
    }
    stored
}

fn store_admitted(
    upload: Uuid,
    part: api::FilePart,
    ledger: &Ledger,
    store: impl FnOnce(Operation) -> Result<Reply, api::Error>,
) -> Result<(), api::Error> {
    if part.name.trim().is_empty() || part.name.len() > api::MAX_FILE_NAME_BYTES {
        return Err(bad_request("The file's name is missing or too long."));
    }
    let name = Path::new(&part.name)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    if part.total == 0 {
        return Err(bad_request(&format!("{name} is empty.")));
    }
    if part.total > api::MAX_UPLOAD_FILE_BYTES {
        return Err(bad_request(&format!(
            "{name} is over {}, the most a phone can send.",
            cagents::artifact::size_label(api::MAX_UPLOAD_FILE_BYTES)
        )));
    }
    let malformed = || bad_request("That part of the file couldn't be read.");
    if part.base64.len() > api::MAX_FILE_PART_BYTES.div_ceil(3) * 4 {
        return Err(malformed());
    }
    let bytes = STANDARD.decode(&part.base64).map_err(|_| malformed())?;
    let end = part.offset.checked_add(bytes.len() as u64);
    if bytes.is_empty()
        || bytes.len() > api::MAX_FILE_PART_BYTES
        || end.is_none_or(|end| end > part.total)
    {
        return Err(malformed());
    }
    let received = part.offset + bytes.len() as u64;
    let stored = ledger.admit(upload, &part, bytes.len() as u64)?;
    let reply = store(Operation::StageFilePart(file_upload::FilePart {
        upload: stored,
        // The store has one rule for every provider's files.
        provider: Provider::Claude,
        name: part.name,
        total: part.total,
        sha256: part.sha256,
        offset: part.offset,
        bytes,
    }))?;
    let Reply::FileStaging {
        received: held,
        attachment,
    } = reply
    else {
        return Err(error(api::ErrorCode::Internal, INTERRUPTED));
    };
    let path = attachment.map(|attachment| attachment.path);
    if held != received || path.is_some() != (received == part.total) {
        ledger.remove(path.as_deref());
        return Err(error(api::ErrorCode::Internal, INTERRUPTED));
    }
    ledger.advance(upload, received, path)
}

/// Why the store refused a part. It speaks of itself as the device, which to
/// someone holding a phone is the wrong one.
fn refusal(failure: ControlError) -> api::Error {
    match failure {
        ControlError::Remote {
            code,
            message,
            retryable,
        } => conversation::refused(&cagents::terminal::ipc::ProtocolError {
            code,
            message: message
                .replace("The device", "The computer")
                .replace("on the device", "on the computer"),
            retryable,
        }),
        failure => not_given(failure),
    }
}

#[cfg(test)]
#[path = "files_tests.rs"]
mod tests;

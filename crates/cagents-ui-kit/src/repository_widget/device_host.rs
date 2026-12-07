//! A device window's repository pane: its files and Git, on the device.
//!
//! Every read, listing, comparison and save is a request to the device's
//! daemon, which holds the file to its worktree as a pane on this computer
//! holds its own. Nothing here opens a file, lists a folder or runs Git on
//! this computer: the paths are the device's, and the same path here would
//! name something else or nothing.

use std::{
    fmt,
    io::Write,
    path::{Path, PathBuf},
};

use super::{
    CommittedChoice, FileListRead, RepositoryFile, ResolvedBasis, base_candidates, file_list_read,
};
use crate::{
    device_folders::DeviceSession,
    device_service::FileSaveFailure,
    diff_view::RenderedDiff,
    editor::{
        FileContent, FileIoError, LoadedFile, MAX_DOCUMENT_BYTES, MAX_EDITABLE_FILE_BYTES,
        OversizeKind, PdfTone, PdfZoom, ReadOnlyReason, SaveDurability, SaveOutcome,
    },
    repository::{
        CancellationToken, DiffBasis, FileInventoryDigest, HeadState, HistoryRequest,
        HistoryRevision, RepositoryReply, RepositoryRequest, SnapshotOptions, SnapshotRead,
        ValidatedRefName,
        editor_file::{
            FileReadReply, FileReadRequest, FileWriteOutcome, FileWriteRequest, SaveExpectation,
        },
        predates_request,
    },
};

/// The most a save's request may take: the device's daemon reads a client
/// frame of at most this, and one frame carries the whole save, less room
/// for the frame's envelope.
const MAX_SAVE_REQUEST_BYTES: usize = cagents::terminal::ipc::MAX_CLIENT_FRAME_BYTES - 4096;

/// How many bytes `text` takes as a JSON string, escapes included.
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

/// What a device pane asks of its device. The window's selected device
/// answers in the app; a test answers from a fixture, which is how a test
/// shows that a device pane asks this computer for nothing.
pub trait DeviceFiles: Send + Sync + fmt::Debug {
    /// One connection for a read's requests.
    fn connect(&self) -> Result<Box<dyn DeviceSession>, String>;

    /// Sends one save, whose outcome is unknown when the connection fails
    /// after sending it.
    fn save(&self, request: FileWriteRequest) -> Result<FileWriteOutcome, FileSaveFailure>;
}

/// The device this window was opened for.
#[derive(Debug)]
pub struct SelectedDevice;

impl DeviceFiles for SelectedDevice {
    fn connect(&self) -> Result<Box<dyn DeviceSession>, String> {
        Ok(Box::new(crate::device_folders::DeviceFolders::open()?))
    }

    fn save(&self, request: FileWriteRequest) -> Result<FileWriteOutcome, FileSaveFailure> {
        use crate::device_service::{Operation, Reply};
        let known = |message: String| FileSaveFailure {
            message,
            outcome_unknown: false,
        };
        let request = serde_json::to_string(&RepositoryRequest::WriteFile(request))
            .map_err(|error| known(error.to_string()))?;
        let Reply::Repository(encoded) =
            crate::device_service::request_editor_save(Operation::Repository(request))?
        else {
            return Err(FileSaveFailure {
                message: "The device answered the save with something else.".into(),
                outcome_unknown: true,
            });
        };
        serde_json::from_str::<RepositoryReply>(&encoded)
            .map_err(|error| error.to_string())
            .and_then(RepositoryReply::into_file_written)
            .map_err(|error| FileSaveFailure {
                message: format!("The device's answer to the save could not be read: {error}"),
                outcome_unknown: true,
            })
    }
}

/// The device's name, for a message.
fn device_name() -> String {
    crate::device::selected().map_or_else(|| "The device".to_owned(), |device| device.name.clone())
}

/// `error`, unless it says the device's cagents predates the pane's
/// request: then what to do about that.
pub(super) fn device_error(error: String) -> String {
    if !predates_request(&error) {
        return error;
    }
    let device = device_name();
    format!(
        "{device} has an older cagents that can't open its files in a tab. Update {device} from the device banner, then open the file again."
    )
}

fn ask(
    session: &mut dyn DeviceSession,
    request: RepositoryRequest,
) -> Result<RepositoryReply, String> {
    session.repository(request).map_err(device_error)
}

/// How many times a read starts over because the file changed between two
/// of its parts before it gives up.
const READ_ATTEMPTS: usize = 4;

/// One whole version of the file `path` reads as, starting from its first
/// part, which the caller already holds.
enum Whole {
    Read(LoadedFile),
    /// The file changed between two parts.
    Changed,
}

/// Reads and classifies one file of the device's `worktree`, as
/// [`crate::editor::read_file_at`] does one on this computer: links are
/// followed while they stay in the worktree, a document is rendered from a
/// private copy, and anything else is held to the editor's limits.
pub(super) fn read(
    session: &mut dyn DeviceSession,
    worktree: &Path,
    path: &Path,
    tone: PdfTone,
) -> Result<LoadedFile, FileIoError> {
    crate::editor::validate_repo_path(path)?;
    for _ in 0..READ_ATTEMPTS {
        let first = ask(
            session,
            RepositoryRequest::ReadFile(FileReadRequest {
                worktree: worktree.to_owned(),
                path: path.to_owned(),
                offset: 0,
                expected: None,
            }),
        )
        .and_then(RepositoryReply::into_file_part)
        .map_err(FileIoError::Device)?;
        let (source, fingerprint, total, bytes) = match first {
            FileReadReply::Refused {
                link,
                target,
                refusal,
            } => return Ok(crate::editor::refused_link(link, target, refusal)),
            FileReadReply::NotRegular { source } => {
                return Ok(LoadedFile {
                    source,
                    content: FileContent::ReadOnly(ReadOnlyReason::NotRegularFile),
                });
            }
            FileReadReply::Changed => continue,
            FileReadReply::Part {
                source,
                fingerprint,
                total,
                bytes,
            } => (source, fingerprint, total, bytes),
        };
        let document = bytes.starts_with(b"%PDF-");
        let (limit, kind) = if document {
            (MAX_DOCUMENT_BYTES, OversizeKind::Document)
        } else {
            (MAX_EDITABLE_FILE_BYTES, OversizeKind::Editable)
        };
        if total > limit {
            return Ok(LoadedFile {
                source,
                content: FileContent::ReadOnly(ReadOnlyReason::Oversize {
                    bytes: total,
                    limit,
                    kind,
                }),
            });
        }
        let mut rest = Parts {
            session: &mut *session,
            worktree,
            source: &source,
            fingerprint,
            total,
            offset: bytes.len() as u64,
        };
        let whole = if document {
            rest.document(bytes, tone)?
        } else {
            let mut contents = Vec::with_capacity(total as usize);
            contents.extend_from_slice(&bytes);
            match rest.each(|part| {
                contents.extend_from_slice(&part);
                Ok(())
            })? {
                true => Whole::Read(LoadedFile {
                    content: crate::editor::classify_contents(&source, contents),
                    source: source.clone(),
                }),
                false => Whole::Changed,
            }
        };
        match whole {
            Whole::Read(loaded) => return Ok(loaded),
            Whole::Changed => continue,
        }
    }
    Err(FileIoError::Device(format!(
        "{} keeps changing on {}. Open it again once it settles.",
        file_name(path),
        device_name()
    )))
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// The parts of one version of a file after the first.
struct Parts<'a> {
    session: &'a mut dyn DeviceSession,
    worktree: &'a Path,
    source: &'a Path,
    fingerprint: crate::repository::editor_file::FileFingerprint,
    total: u64,
    offset: u64,
}

impl Parts<'_> {
    /// Hands each remaining part to `take`, and answers whether the file
    /// stayed the version its first part came from.
    fn each(
        &mut self,
        mut take: impl FnMut(Vec<u8>) -> Result<(), FileIoError>,
    ) -> Result<bool, FileIoError> {
        while self.offset < self.total {
            let reply = ask(
                self.session,
                RepositoryRequest::ReadFile(FileReadRequest {
                    worktree: self.worktree.to_owned(),
                    path: self.source.to_owned(),
                    offset: self.offset,
                    expected: Some(self.fingerprint),
                }),
            )
            .and_then(RepositoryReply::into_file_part)
            .map_err(FileIoError::Device)?;
            let FileReadReply::Part {
                fingerprint, bytes, ..
            } = reply
            else {
                return Ok(false);
            };
            if fingerprint != self.fingerprint || bytes.is_empty() {
                return Ok(false);
            }
            self.offset += bytes.len() as u64;
            if self.offset > self.total {
                return Ok(false);
            }
            take(bytes)?;
        }
        Ok(true)
    }

    /// Keeps a private copy of the document whose first part is `first`,
    /// and renders its first page from that copy, as a document on this
    /// computer is rendered from its own file.
    fn document(&mut self, first: Vec<u8>, tone: PdfTone) -> Result<Whole, FileIoError> {
        let mut changed = false;
        let copy = crate::device_service::file_download::keep_copy(self.source, |file| {
            let keep = |file: &mut std::fs::File, bytes: &[u8]| {
                file.write_all(bytes)
                    .map_err(|error| format!("Couldn't keep a copy of the document: {error}"))
            };
            keep(file, &first)?;
            let whole = self
                .each(|part| keep(file, &part).map_err(FileIoError::Device))
                .map_err(|error| error.to_string())?;
            if !whole {
                changed = true;
                return Err("changed".into());
            }
            Ok(())
        });
        if changed {
            return Ok(Whole::Changed);
        }
        let copy = copy.map_err(FileIoError::Device)?;
        let content = match crate::editor::render_document_page(&copy, 0, tone, PdfZoom::default())
        {
            Ok(crate::editor::DocumentPage { pages, page, .. }) => FileContent::Pdf {
                pages,
                page,
                copy: Some(copy),
            },
            Err(reason) => FileContent::ReadOnly(ReadOnlyReason::Document(reason)),
        };
        Ok(Whole::Read(LoadedFile {
            source: self.source.to_owned(),
            content,
        }))
    }
}

/// The pane's file list from the device: a folder tab's top level, or a
/// checkout's files with their Git status, unless nothing changed since
/// `previous`.
pub(super) fn list_files(
    session: &mut dyn DeviceSession,
    worktree: &Path,
    directory_only: bool,
    previous: Option<FileInventoryDigest>,
) -> Result<FileListRead, String> {
    if directory_only {
        return session
            .listing(worktree, Path::new(""), true)
            .map(|files| FileListRead::Listed(None, files));
    }
    ask(
        session,
        RepositoryRequest::FileInventory {
            worktree: worktree.to_owned(),
            previous,
        },
    )
    .and_then(RepositoryReply::into_file_inventory)
    .map(file_list_read)
}

/// One folder of a folder tab on the device.
pub(super) fn list_directory(
    session: &mut dyn DeviceSession,
    worktree: &Path,
    relative: &Path,
) -> Result<Vec<RepositoryFile>, String> {
    session.listing(worktree, relative, true)
}

/// One path's comparison, compared by the device's Git and rendered here.
#[allow(clippy::too_many_arguments)]
pub(super) fn diff(
    session: &mut dyn DeviceSession,
    worktree: &Path,
    pathspec: &Path,
    basis: &DiffBasis,
    old_path: Option<&Path>,
    syntax_theme: crate::settings::EditorSyntaxTheme,
    font: cosmic::iced::Font,
    cancellation: &CancellationToken,
) -> RenderedDiff {
    let content = crate::diff_view::diff_request(worktree, pathspec, basis, old_path)
        .and_then(|request| ask(session, RepositoryRequest::Diff(request)))
        .and_then(RepositoryReply::into_diff);
    match content {
        Ok(content) => {
            RenderedDiff::from_content(content, pathspec, syntax_theme, font, cancellation)
        }
        Err(error) => RenderedDiff::Error(error),
    }
}

/// [`super::resolve_basis`], asked of the device's Git.
pub(super) fn resolve_basis(
    session: &mut dyn DeviceSession,
    worktree: &Path,
    choice: CommittedChoice,
) -> Result<ResolvedBasis, String> {
    match choice {
        CommittedChoice::Branch => {
            let read = ask(
                session,
                RepositoryRequest::Snapshot {
                    worktree: worktree.to_owned(),
                    options: SnapshotOptions {
                        untracked_changes: false,
                        untracked_files: false,
                    },
                    previous: None,
                    files: false,
                    ignored: false,
                },
            )
            .and_then(RepositoryReply::into_snapshot)?;
            let SnapshotRead::Changed { snapshot, .. } = read else {
                return Err("The device answered without the checkout's branches.".into());
            };
            // An unborn branch has no commit to take a merge base against.
            if matches!(snapshot.status.head, HeadState::Unborn { .. }) {
                return Ok(ResolvedBasis::NoCommit);
            }
            match snapshot.default_branch_base() {
                Some(base_ref) => resolved_branch_basis(session, worktree, base_ref.clone()),
                None => Ok(ResolvedBasis::NeedsBase {
                    candidates: base_candidates(&snapshot),
                }),
            }
        }
        CommittedChoice::LastCommit => {
            let page = ask(
                session,
                RepositoryRequest::History(HistoryRequest {
                    worktree: worktree.to_owned(),
                    revision: HistoryRevision::Head,
                    page: 0,
                    path: None,
                }),
            )
            .and_then(RepositoryReply::into_history)?;
            Ok(match page.first() {
                Some(head) => ResolvedBasis::Ready(DiffBasis::CommitToParent {
                    oid: head.oid.clone(),
                    parent: head.parents.first().cloned(),
                }),
                None => ResolvedBasis::NoCommit,
            })
        }
    }
}

/// [`super::resolved_branch_basis`], asked of the device's Git.
pub(super) fn resolved_branch_basis(
    session: &mut dyn DeviceSession,
    worktree: &Path,
    base_ref: ValidatedRefName,
) -> Result<ResolvedBasis, String> {
    let comparison = ask(
        session,
        RepositoryRequest::BranchComparison {
            worktree: worktree.to_owned(),
            base_ref: base_ref.clone(),
        },
    )
    .and_then(RepositoryReply::into_branch_comparison)?;
    Ok(ResolvedBasis::Ready(DiffBasis::MergeBaseToHead {
        base_ref,
        head: comparison.head,
        merge_base: comparison.merge_base,
    }))
}

/// One save of a device pane's buffer.
pub(super) struct DeviceSave {
    pub worktree: PathBuf,
    /// The file the buffer was read from.
    pub destination: PathBuf,
    pub text: String,
    /// What the file held when the buffer last matched it.
    pub disk_hash: blake3::Hash,
    /// Saves whose outcome the device never confirmed, any of which the
    /// file may hold now.
    pub unconfirmed: Vec<blake3::Hash>,
    /// Save whatever the file holds now.
    pub overwrite: bool,
}

/// What became of a device save, and whether the file may now hold the
/// save without the device having said so.
pub(super) struct DeviceSaved {
    pub result: Result<SaveOutcome, FileIoError>,
    pub unconfirmed: bool,
}

/// Saves a device pane's buffer over the file it was read from, if that
/// still holds what the buffer last matched. A save whose answer was lost is
/// checked by reading the file back: it either holds the save, still holds
/// what it did, or holds something else, which is a conflict.
pub(super) fn save(device: &dyn DeviceFiles, save: DeviceSave) -> DeviceSaved {
    let saved_hash = blake3::hash(save.text.as_bytes());
    let expected = if save.overwrite {
        SaveExpectation::Any
    } else {
        SaveExpectation::OneOf(
            std::iter::once(save.disk_hash)
                .chain(save.unconfirmed.iter().copied())
                .map(|hash| *hash.as_bytes())
                .collect(),
        )
    };
    let name = file_name(&save.destination);
    // Each path is a JSON string; each expected hash a JSON array of 32
    // numbers.
    let paths = [&save.worktree, &save.destination]
        .into_iter()
        .map(|path| json_string_len(&path.to_string_lossy()))
        .sum::<usize>();
    if json_string_len(&save.text) + paths + 160 * (save.unconfirmed.len() + 1) + 1024
        > MAX_SAVE_REQUEST_BYTES
    {
        return DeviceSaved {
            result: Err(FileIoError::Device(format!(
                "{name} is too large to save to the device from here. Edit it in a terminal on the device."
            ))),
            unconfirmed: false,
        };
    }
    let outcome = device.save(FileWriteRequest {
        worktree: save.worktree.clone(),
        path: save.destination.clone(),
        expected,
        content: save.text,
    });
    let saved = |durability| SaveOutcome::Saved {
        content_hash: saved_hash,
        durability,
    };
    let known = |result| DeviceSaved {
        result,
        unconfirmed: false,
    };
    let failure = match outcome {
        Ok(FileWriteOutcome::Saved) => return known(Ok(saved(SaveDurability::Durable))),
        Ok(FileWriteOutcome::SavedUnconfirmed { error }) => {
            return known(Ok(saved(SaveDurability::Unconfirmed { error })));
        }
        Ok(FileWriteOutcome::Conflict { disk_hash }) => {
            return known(Ok(SaveOutcome::Conflict {
                disk_hash: blake3::Hash::from_bytes(disk_hash),
            }));
        }
        Err(failure) if !failure.outcome_unknown => {
            return known(Err(FileIoError::Device(device_error(failure.message))));
        }
        Err(failure) => failure,
    };
    let device_name = device_name();
    match current_hash(device, &save.worktree, &save.destination) {
        Ok(hash) if hash == saved_hash => known(Ok(saved(SaveDurability::Unconfirmed {
            error: format!("{device_name} saved it, but its answer was lost"),
        }))),
        // The save may still be waiting on the device, behind another
        // change to the checkout, and land later: the next save accepts it.
        Ok(hash) if hash == save.disk_hash || save.unconfirmed.contains(&hash) => DeviceSaved {
            result: Err(FileIoError::Device(format!(
                "{device_name} hasn't saved {name} yet: {}. Save again.",
                failure.message
            ))),
            unconfirmed: true,
        },
        Ok(disk_hash) => known(Ok(SaveOutcome::Conflict { disk_hash })),
        Err(_) => DeviceSaved {
            result: Err(FileIoError::Device(format!(
                "{} {device_name} may or may not have saved {name}; save again once it's back.",
                failure.message
            ))),
            unconfirmed: true,
        },
    }
}

/// The BLAKE3 hash of what the device file `path` holds now.
fn current_hash(
    device: &dyn DeviceFiles,
    worktree: &Path,
    path: &Path,
) -> Result<blake3::Hash, String> {
    let mut session = device.connect()?;
    let mut hasher = blake3::Hasher::new();
    let first = ask(
        session.as_mut(),
        RepositoryRequest::ReadFile(FileReadRequest {
            worktree: worktree.to_owned(),
            path: path.to_owned(),
            offset: 0,
            expected: None,
        }),
    )
    .and_then(RepositoryReply::into_file_part)?;
    let FileReadReply::Part {
        source,
        fingerprint,
        total,
        bytes,
    } = first
    else {
        return Err("The file is no longer one the tab can save.".into());
    };
    if source != path || total > MAX_EDITABLE_FILE_BYTES {
        return Err("The file is no longer the one the tab opened.".into());
    }
    hasher.update(&bytes);
    let whole = Parts {
        session: session.as_mut(),
        worktree,
        source: path,
        fingerprint,
        total,
        offset: bytes.len() as u64,
    }
    .each(|part| {
        hasher.update(&part);
        Ok(())
    })
    .map_err(|error| error.to_string())?;
    if !whole {
        return Err("The file changed while it was read back.".into());
    }
    Ok(hasher.finalize())
}

#[cfg(test)]
mod tests;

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
    last_commit,
};
use crate::{
    device_folders::DeviceSession,
    device_service::FileSaveFailure,
    editor::{
        FileContent, FileIoError, LoadedFile, MAX_EDITABLE_FILE_BYTES, OversizeKind, PdfTone,
        PdfZoom, ReadOnlyReason, SaveDurability, SaveOutcome,
    },
    file_watch::FileWatch,
    fs_safety::FileRevision,
    repository::{
        CommitSummary, DiffBasis, DiffContent, FileInventoryDigest, HeadState, HistoryRequest,
        HistoryRevision, Oid, RepoPath, RepositoryReply, RepositoryRequest, SnapshotOptions,
        SnapshotRead, ValidatedRefName,
        editor_file::{
            FileReadReply, FileReadRequest, FileWriteOutcome, FileWriteRequest, SaveExpectation,
        },
        predates_request,
    },
};

/// What a device pane asks of its device. The window's selected device
/// answers in the app; a test answers from a fixture, which is how a test
/// shows that a device pane asks this computer for nothing.
pub trait DeviceFiles: Send + Sync + fmt::Debug {
    /// One connection for a read's requests.
    fn connect(&self) -> Result<Box<dyn DeviceSession>, String>;

    /// Sends one save, whose outcome is unknown when the connection fails
    /// after sending it.
    fn save(&self, request: FileWriteRequest) -> Result<FileWriteOutcome, FileSaveFailure>;

    /// Reports changes to its files.
    fn watch(&self) -> Option<FileWatch> {
        None
    }

    /// The device's name, which tells its files from another's at the same
    /// path.
    fn name(&self) -> Option<String> {
        None
    }
}

/// The device this window was opened for.
#[derive(Debug)]
pub struct SelectedDevice;

impl DeviceFiles for SelectedDevice {
    fn connect(&self) -> Result<Box<dyn DeviceSession>, String> {
        Ok(Box::new(crate::device_folders::DeviceFolders::open()?))
    }

    fn save(&self, request: FileWriteRequest) -> Result<FileWriteOutcome, FileSaveFailure> {
        crate::device_service::request_editor_save(request)
    }

    fn watch(&self) -> Option<FileWatch> {
        Some(FileWatch::on_device())
    }

    fn name(&self) -> Option<String> {
        crate::device::selected().map(|device| device.name.clone())
    }
}

/// A device this window can't yet ask for its files: every read, listing
/// and save fails with `message`, so the pane says why it is empty instead
/// of reading this computer's disk at the device's paths.
#[derive(Debug)]
pub struct UnreachableDevice {
    message: String,
}

impl UnreachableDevice {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl DeviceFiles for UnreachableDevice {
    fn connect(&self) -> Result<Box<dyn DeviceSession>, String> {
        Err(self.message.clone())
    }

    fn save(&self, _request: FileWriteRequest) -> Result<FileWriteOutcome, FileSaveFailure> {
        Err(FileSaveFailure {
            message: self.message.clone(),
            outcome_unknown: false,
        })
    }
}

/// The device's name, for a message.
fn device_name() -> String {
    SelectedDevice
        .name()
        .unwrap_or_else(|| "The device".to_owned())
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

fn first_part(
    session: &mut dyn DeviceSession,
    worktree: &Path,
    path: &Path,
) -> Result<FileReadReply, String> {
    ask(
        session,
        RepositoryRequest::ReadFile(FileReadRequest {
            worktree: worktree.to_owned(),
            path: path.to_owned(),
            offset: 0,
            expected: None,
        }),
    )
    .and_then(RepositoryReply::into_file_part)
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
    as_text: impl Fn(&Path) -> bool,
) -> Result<(LoadedFile, Option<FileRevision>), FileIoError> {
    crate::editor::validate_repo_path(path)?;
    for _ in 0..READ_ATTEMPTS {
        let first = first_part(session, worktree, path).map_err(FileIoError::Device)?;
        let (source, fingerprint, revision, total, bytes) = match first {
            FileReadReply::Refused {
                link,
                target,
                refusal,
            } => return Ok((crate::editor::refused_link(link, target, refusal), None)),
            FileReadReply::NotRegular { source } => {
                return Ok((
                    LoadedFile {
                        source,
                        content: FileContent::ReadOnly(ReadOnlyReason::NotRegularFile),
                    },
                    None,
                ));
            }
            FileReadReply::Changed => continue,
            FileReadReply::Part {
                source,
                fingerprint,
                revision,
                total,
                bytes,
                ..
            } => (source, fingerprint, revision, total, bytes),
        };
        if bytes.len() as u64 > total {
            continue;
        }
        let (limit, kind) = crate::editor::file_size_limit(&source, &bytes);
        let document = kind == OversizeKind::Document;
        if total > limit {
            return Ok((
                LoadedFile {
                    source,
                    content: FileContent::ReadOnly(ReadOnlyReason::Oversize {
                        bytes: total,
                        limit,
                        kind,
                    }),
                },
                None,
            ));
        }
        let mut rest = Parts {
            session: &mut *session,
            worktree,
            source: &source,
            fingerprint,
            revision,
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
                    content: crate::editor::classify_contents_or_text(&source, contents, || {
                        as_text(&source)
                    }),
                    source: source.clone(),
                }),
                false => Whole::Changed,
            }
        };
        match whole {
            Whole::Read(loaded) => return Ok((loaded, revision)),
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
    revision: Option<FileRevision>,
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
                source,
                fingerprint,
                revision,
                total,
                bytes,
                ..
            } = reply
            else {
                return Ok(false);
            };
            if source != self.source
                || fingerprint != self.fingerprint
                || revision != self.revision
                || total != self.total
                || bytes.is_empty()
            {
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

/// Both sides of one path's comparison, read by the device's Git.
pub(super) fn diff(
    session: &mut dyn DeviceSession,
    worktree: &Path,
    pathspec: &Path,
    basis: &DiffBasis,
    old_path: Option<&Path>,
) -> Result<DiffContent, String> {
    let request = crate::diff_view::diff_request(worktree, pathspec, basis, old_path)?;
    ask(session, RepositoryRequest::Diff(request)).and_then(RepositoryReply::into_diff)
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
            match snapshot.comparison_base() {
                Some(base_ref) => resolved_branch_basis(session, worktree, base_ref.clone()),
                None => Ok(ResolvedBasis::NeedsBase {
                    candidates: base_candidates(&snapshot),
                }),
            }
        }
        CommittedChoice::LastCommit => history(session, worktree, HistoryRevision::Head, None)
            .map(|page| last_commit(page.first())),
    }
}

/// [`super::read_history`], asked of the device's Git.
pub(super) fn history(
    session: &mut dyn DeviceSession,
    worktree: &Path,
    revision: HistoryRevision,
    path: Option<RepoPath>,
) -> Result<Vec<CommitSummary>, String> {
    ask(
        session,
        RepositoryRequest::History(HistoryRequest {
            worktree: worktree.to_owned(),
            revision,
            page: 0,
            path,
        }),
    )
    .and_then(RepositoryReply::into_history)
}

/// [`super::in_history`], asked of the device's Git. `None` as well when the
/// device's cagents is from before the question.
pub(super) fn in_history(
    session: &mut dyn DeviceSession,
    worktree: &Path,
    oid: &Oid,
) -> Result<Option<bool>, String> {
    let request = RepositoryRequest::InHistory {
        worktree: worktree.to_owned(),
        commit: oid.clone(),
    };
    match session.repository(request) {
        Err(error) if predates_request(&error) => Ok(None),
        reply => reply?.into_in_history(),
    }
}

/// [`super::has_commit`], asked of the device's Git.
pub(super) fn has_commit(
    session: &mut dyn DeviceSession,
    worktree: &Path,
    oid: &Oid,
) -> Result<bool, String> {
    let commit = HistoryRevision::Object { oid: oid.clone() };
    ask(
        session,
        RepositoryRequest::WorkRange {
            worktree: worktree.to_owned(),
            base: commit.clone(),
            head: commit,
        },
    )
    .and_then(RepositoryReply::into_work_range)
    .map(|range| range.is_some())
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
    /// The exact last version the buffer read or saved.
    pub disk_revision: Option<FileRevision>,
    pub disk_hash: blake3::Hash,
    /// This buffer's earlier saves whose answers were lost: the version
    /// each was held to, and its text. The file holding one of those texts
    /// at a newer version is that save landing, not someone else's change.
    pub unconfirmed: Vec<(FileRevision, blake3::Hash)>,
    /// Explicitly replace the version currently on disk.
    pub overwrite: bool,
    /// Refuse a file whose permissions let nobody write it.
    pub ask_if_read_only: bool,
}

/// What a finished save means for the buffer's earlier saves whose answers
/// were lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EarlierSaves {
    /// The file's version is unknown, so any of them may still land.
    Pending,
    /// The file is at `current`, or at a version newer than any of them was
    /// held to when `None`. A revision never recurs, so only those held to
    /// `current` may still land.
    Settled { current: Option<FileRevision> },
    /// This save's answer was lost too, while the file was at `held_to`.
    Joined { held_to: FileRevision },
}

/// A sent save the device didn't make, or may not have.
enum Unanswered {
    /// The file wasn't the version the save was held to; it held this.
    Refused(blake3::Hash),
    /// Its answer was lost.
    Lost(FileSaveFailure),
}

/// What became of a device save.
pub(super) struct DeviceSaved {
    pub result: Result<SaveOutcome, FileIoError>,
    pub revision: Option<FileRevision>,
    pub earlier: EarlierSaves,
}

/// Saves the exact observed version. If the reply is lost, an unchanged
/// revision proves the request can still run, even when its text matches.
///
/// A version holding the text of one of the buffer's unconfirmed saves is
/// the buffer's own, so the save is held to it and sent again rather than
/// reported as a conflict. So is a version holding this save's text while
/// an earlier save held to it may still land: saving again moves the file
/// past it, so that save can't replace this one.
pub(super) fn save(device: &dyn DeviceFiles, save: DeviceSave) -> DeviceSaved {
    let rejected = |message| DeviceSaved {
        result: Err(FileIoError::Device(message)),
        revision: None,
        earlier: EarlierSaves::Pending,
    };
    let name = file_name(&save.destination);

    let own = |hash: &blake3::Hash| save.unconfirmed.iter().any(|(_, text)| text == hash);
    let may_land_at = |revision: FileRevision| {
        save.unconfirmed
            .iter()
            .any(|(held_to, _)| *held_to == revision)
    };
    let conflict = |disk_hash, current| DeviceSaved {
        result: Ok(SaveOutcome::Conflict { disk_hash }),
        revision: None,
        earlier: EarlierSaves::Settled { current },
    };
    let unknown = |message, held_to| DeviceSaved {
        result: Err(FileIoError::Device(message)),
        revision: None,
        earlier: EarlierSaves::Joined { held_to },
    };
    let (mut observed, mut expected_hash) = if save.overwrite {
        match overwrite_revision(device, &save.worktree, &save.destination) {
            Ok(revision) => (revision, None),
            Err(error) => return rejected(error),
        }
    } else if let Some(revision) = save.disk_revision {
        (revision, Some(save.disk_hash))
    } else {
        // The last save's answer named no revision. The file still holding
        // what the buffer last had is that version, whoever wrote it.
        match current_version(device, &save.worktree, &save.destination) {
            Ok((revision, hash)) if hash == save.disk_hash || own(&hash) => (revision, Some(hash)),
            Ok((revision, hash)) => return conflict(hash, Some(revision)),
            Err(error) => return rejected(error),
        }
    };
    let saved_hash = blake3::hash(save.text.as_bytes());
    let saved = |durability| SaveOutcome::Saved {
        content_hash: saved_hash,
        durability,
    };
    let device_name = device_name();
    // Each retry is held to a newer version than the last, which holds the
    // text of one of the buffer's saves, so they are bounded by those saves.
    for _ in 0..save.unconfirmed.len() + 2 {
        let unanswered = match device.save(FileWriteRequest {
            worktree: save.worktree.clone(),
            path: save.destination.clone(),
            expected: SaveExpectation::Observed {
                revision: observed,
                content_hash: expected_hash.map(|hash| *hash.as_bytes()),
            },
            unless_read_only: save.ask_if_read_only,
            content: save.text.clone(),
        }) {
            Ok(FileWriteOutcome::SavedObserved {
                revision,
                durability_error,
            }) => {
                let durability = durability_error.map_or(SaveDurability::Durable, |error| {
                    SaveDurability::Unconfirmed { error }
                });
                // The save made a version none of the earlier ones was held to.
                return DeviceSaved {
                    result: Ok(saved(durability)),
                    revision,
                    earlier: EarlierSaves::Settled { current: None },
                };
            }
            Ok(FileWriteOutcome::ReadOnly) => {
                return DeviceSaved {
                    result: Err(FileIoError::WriteProtected),
                    revision: None,
                    earlier: EarlierSaves::Pending,
                };
            }
            Ok(FileWriteOutcome::Conflict { disk_hash }) => {
                Unanswered::Refused(blake3::Hash::from_bytes(disk_hash))
            }
            Ok(FileWriteOutcome::Saved | FileWriteOutcome::SavedUnconfirmed { .. }) => {
                return unknown(
                    "The device did not confirm the revision of its save. Reload the file before saving again.".into(),
                    observed,
                );
            }
            Err(failure) if !failure.outcome_unknown => {
                return rejected(device_error(failure.message));
            }
            Err(failure) => Unanswered::Lost(failure),
        };
        let current = current_version(device, &save.worktree, &save.destination);
        // Past the first arm the file has left `observed`, so this request
        // can no longer land.
        match (current, &unanswered) {
            (Ok((revision, _)), Unanswered::Lost(failure)) if revision == observed => {
                return unknown(
                    format!(
                        "{device_name} hasn't saved {name} yet: {}. Save again.",
                        failure.message
                    ),
                    observed,
                );
            }
            (Ok((revision, hash)), _) if hash == saved_hash && !may_land_at(revision) => {
                let durability = match &unanswered {
                    Unanswered::Lost(_) => SaveDurability::Unconfirmed {
                        error: format!("{device_name} saved it, but its answer was lost"),
                    },
                    Unanswered::Refused(_) => SaveDurability::Durable,
                };
                return DeviceSaved {
                    result: Ok(saved(durability)),
                    revision: Some(revision),
                    earlier: EarlierSaves::Settled {
                        current: Some(revision),
                    },
                };
            }
            (Ok((revision, hash)), _) if hash == saved_hash || own(&hash) => {
                (observed, expected_hash) = (revision, Some(hash));
            }
            (Ok((revision, hash)), _) => return conflict(hash, Some(revision)),
            (Err(_), Unanswered::Lost(failure)) => {
                return unknown(
                    format!(
                        "{} {device_name} may or may not have saved {name}; save again once it's back.",
                        failure.message
                    ),
                    observed,
                );
            }
            // A refused save whose file can't be read back: the file may
            // still be at a version an earlier save was held to.
            (Err(_), Unanswered::Refused(disk_hash)) => {
                return DeviceSaved {
                    earlier: EarlierSaves::Pending,
                    ..conflict(*disk_hash, None)
                };
            }
        }
    }
    // Every request so far was held to a version the file has since left.
    DeviceSaved {
        result: Err(FileIoError::Device(format!(
            "{name} kept changing on {device_name} while it was saved. Save again."
        ))),
        revision: None,
        earlier: EarlierSaves::Settled {
            current: Some(observed),
        },
    }
}

/// What to do about a device whose reads name no revision to save over.
fn outdated_for_saves() -> String {
    let device = device_name();
    format!(
        "{device} has an older cagents that can't save files from this window. Update {device} from the device banner, then save again."
    )
}

/// Explicit overwrite needs only the current regular file's revision.
fn overwrite_revision(
    device: &dyn DeviceFiles,
    worktree: &Path,
    path: &Path,
) -> Result<FileRevision, String> {
    let mut session = device.connect()?;
    match first_part(session.as_mut(), worktree, path)? {
        FileReadReply::Part {
            source,
            revision: Some(revision),
            ..
        } if source == path => Ok(revision),
        FileReadReply::Part { revision: None, .. } => Err(outdated_for_saves()),
        _ => Err("The file is no longer the one the tab opened.".into()),
    }
}

/// The hash and revision of one complete, verified read from the device.
fn current_version(
    device: &dyn DeviceFiles,
    worktree: &Path,
    path: &Path,
) -> Result<(FileRevision, blake3::Hash), String> {
    let mut session = device.connect()?;
    let mut hasher = blake3::Hasher::new();
    let first = first_part(session.as_mut(), worktree, path)?;
    let FileReadReply::Part {
        source,
        fingerprint,
        revision,
        total,
        bytes,
        ..
    } = first
    else {
        return Err("The file is no longer one the tab can save.".into());
    };
    if source != path || total > MAX_EDITABLE_FILE_BYTES || bytes.len() as u64 > total {
        return Err("The file is no longer the one the tab opened.".into());
    }
    let revision = revision.ok_or_else(outdated_for_saves)?;
    hasher.update(&bytes);
    let whole = Parts {
        session: session.as_mut(),
        worktree,
        source: path,
        fingerprint,
        revision: Some(revision),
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
    Ok((revision, hasher.finalize()))
}

#[cfg(test)]
mod tests;

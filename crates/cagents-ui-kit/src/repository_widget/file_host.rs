//! Where a repository pane's files and Git live.
//!
//! Every read, listing and comparison a [`super::RepositoryRuntime`] makes
//! goes through its [`FileHost`], so the pane never decides by itself which
//! computer's disk or Git answers it. Each method blocks and runs on a
//! worker thread, as the free functions it wraps always have.
//!
//! A save on this computer stays with the pane, which writes through the
//! checkout it holds open and keeps recovery copies. A device's save goes to
//! the device through [`DeviceFiles::save`].

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use super::device_host;
pub use super::device_host::DeviceFiles;
use super::{
    CommittedChoice, FileListRead, FileMatches, RepositoryFile, ResolvedBasis, has_commit,
    in_history, load_directory_files, load_directory_listing, read_history, read_repository_files,
    resolve_basis, resolved_branch_basis, search_directory_files,
};
use crate::{
    device_folders::DeviceSession,
    diff_view::read_repository_diff,
    editor::{
        FileIoError, FileRead, PdfTone,
        unsaved::{self, Place},
    },
    file_watch::FileWatch,
    repository::{
        CancellationToken, CommitSummary, DiffBasis, DiffContent, FileInventoryDigest,
        HistoryRevision, Oid, PullRequestGit, RepoPath, RepositoryService, ValidatedRefName,
    },
};

/// The computer whose files and Git a repository pane reads and changes.
#[derive(Debug, Clone, Default)]
pub enum FileHost {
    /// This computer: its filesystem, held to the worktree by
    /// [`crate::fs_safety`], and its own Git.
    #[default]
    Local,
    /// A device window's device, asked through its daemon.
    Device(Arc<dyn DeviceFiles>),
}

impl FileHost {
    /// Where this window's panes find their files: the device a device
    /// window was opened for, or this computer.
    pub fn for_this_window() -> Self {
        if crate::device::is_remote() {
            Self::Device(Arc::new(device_host::SelectedDevice))
        } else {
            Self::Local
        }
    }

    /// One connection to the device, for a read's requests.
    fn connect(device: &Arc<dyn DeviceFiles>) -> Result<Box<dyn DeviceSession>, String> {
        device.connect().map_err(device_host::device_error)
    }

    /// Whether the pane's files are on this computer, so that what only this
    /// computer has (a directory lease, crash-recovery custody, language
    /// servers) applies to them.
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local)
    }

    /// Which file `path` is, for the copy of its unsaved text. None for a
    /// device that isn't known, whose files can't be told from another's.
    pub(super) fn place(&self, path: PathBuf) -> Option<Place> {
        match self {
            Self::Local => Some(Place::new(None, path)),
            Self::Device(device) => Some(Place::new(Some(device.name()?), path)),
        }
    }

    /// Reports changes to the pane's files, unless this host can't.
    pub(super) fn watch(&self) -> Option<FileWatch> {
        match self {
            Self::Local => Some(FileWatch::here()),
            Self::Device(device) => device.watch(),
        }
    }

    /// Reads and classifies one file of `worktree`. `original` is the
    /// physical root an earlier read of this pane captured, which a local
    /// read is held to, and `edited` the file the pane holds in an editor.
    pub(super) fn read(
        &self,
        worktree: &Path,
        path: &Path,
        tone: PdfTone,
        original: Option<Arc<crate::fs_safety::Root>>,
        edited: Option<&Path>,
    ) -> Result<FileRead, FileIoError> {
        match self {
            Self::Local => crate::editor::read_file_at(worktree, path, tone, original),
            Self::Device(device) => {
                let place = device.name().map(|name| {
                    move |path: &Path| Place::new(Some(name.clone()), worktree.join(path))
                });
                // Edits to a picture's text, such as an SVG's, come back to
                // an editor, and stay there as the file is read again.
                let as_text = |source: &Path| {
                    edited == Some(source)
                        || place
                            .as_ref()
                            .is_some_and(|place| unsaved::find(&place(source)).is_some())
                };
                let result = Self::connect(device)
                    .map_err(FileIoError::DeviceLost)
                    .and_then(|mut session| {
                        let read =
                            device_host::read(session.as_mut(), worktree, path, tone, as_text);
                        match read {
                            Err(FileIoError::Device(message)) if session.lost() => {
                                Err(FileIoError::DeviceLost(message))
                            }
                            read => read,
                        }
                    });
                // A lost read says nothing of the file, so it isn't one of it.
                if let Err(lost @ FileIoError::DeviceLost(_)) = result {
                    return Err(lost);
                }
                let unsaved = place.and_then(|place| {
                    crate::editor::left_unsaved(
                        path,
                        result.as_ref().map(|(file, _)| file),
                        place,
                        // The device's clock may differ from this one's.
                        |_| None,
                    )
                });
                Ok(FileRead::from_device(worktree, result, unsaved))
            }
        }
    }

    /// The pane's file list: a folder's top level, or a checkout's files
    /// with their Git status, unless nothing changed since `previous`.
    pub(super) fn list_files(
        &self,
        worktree: &Path,
        directory_only: bool,
        previous: Option<FileInventoryDigest>,
        cancellation: &CancellationToken,
    ) -> Result<FileListRead, String> {
        match self {
            Self::Local => {
                if directory_only {
                    load_directory_files(worktree).map(|files| FileListRead::Listed(None, files))
                } else {
                    if let Ok(root) = crate::fs_safety::Root::open(worktree) {
                        crate::editor::retained_save::interrupted::finish(&root, Path::new(""));
                    }
                    read_repository_files(worktree, previous, cancellation)
                }
            }
            Self::Device(device) => Self::connect(device).and_then(|mut session| {
                device_host::list_files(session.as_mut(), worktree, directory_only, previous)
            }),
        }
    }

    /// One folder of a folder tab, beneath its root.
    pub(super) fn list_directory(
        &self,
        worktree: &Path,
        relative: &Path,
    ) -> Result<Vec<RepositoryFile>, String> {
        match self {
            Self::Local => load_directory_listing(worktree, relative),
            Self::Device(device) => Self::connect(device).and_then(|mut session| {
                device_host::list_directory(session.as_mut(), worktree, relative)
            }),
        }
    }

    /// Files under a folder tab whose names contain `query`; see
    /// [`FileMatches`].
    pub(super) fn search_files(
        &self,
        worktree: &Path,
        query: &str,
        token: &CancellationToken,
    ) -> Result<FileMatches, String> {
        match self {
            Self::Local => search_directory_files(worktree, query, token),
            Self::Device(device) => {
                Self::connect(device).and_then(|mut session| session.search(worktree, query, token))
            }
        }
    }

    /// Both sides of one path's comparison, read with `git`: the pane's own,
    /// which a pull request pane in a device window points at the device.
    pub(super) fn diff(
        &self,
        git: &dyn PullRequestGit,
        worktree: &Path,
        pathspec: &Path,
        basis: &DiffBasis,
        old_path: Option<&Path>,
        cancellation: &CancellationToken,
    ) -> Result<DiffContent, String> {
        match self {
            Self::Local => {
                read_repository_diff(git, worktree, pathspec, basis, old_path, cancellation)
            }
            Self::Device(device) => Self::connect(device).and_then(|mut session| {
                device_host::diff(session.as_mut(), worktree, pathspec, basis, old_path)
            }),
        }
    }

    /// Names the comparison a committed choice stands for.
    pub(super) fn resolve_basis(
        &self,
        worktree: &Path,
        choice: CommittedChoice,
    ) -> Result<ResolvedBasis, String> {
        match self {
            Self::Local => resolve_basis(worktree, choice),
            Self::Device(device) => Self::connect(device).and_then(|mut session| {
                device_host::resolve_basis(session.as_mut(), worktree, choice)
            }),
        }
    }

    /// The latest commits `revision` reaches that changed `path`, newest
    /// first.
    pub(super) fn commits_of(
        &self,
        worktree: &Path,
        revision: HistoryRevision,
        path: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Vec<CommitSummary>, String> {
        let path = Some(RepoPath::parse(path).map_err(|error| error.to_string())?);
        match self {
            Self::Local => read_history(worktree, revision, path, cancellation),
            Self::Device(device) => Self::connect(device).and_then(|mut session| {
                device_host::history(session.as_mut(), worktree, revision, path)
            }),
        }
    }

    /// The last of the commits `HEAD` reaches that changed `path`.
    pub(super) fn last_commit_of(
        &self,
        worktree: &Path,
        path: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<CommitSummary>, String> {
        let path = RepoPath::parse(path).map_err(|error| error.to_string())?;
        match self {
            Self::Local => RepositoryService::system("git")
                .last_commit(worktree, Some(&path), cancellation)
                .map_err(|error| error.to_string()),
            Self::Device(device) => Self::connect(device)
                .and_then(|mut session| {
                    device_host::history(
                        session.as_mut(),
                        worktree,
                        HistoryRevision::Head,
                        Some(path),
                    )
                })
                .map(|page| page.into_iter().next()),
        }
    }

    /// Whether `HEAD` reaches the commit `oid`, `None` for one the repository
    /// doesn't have, and from a device that doesn't know the question. Asked
    /// before any history is paged, which walks all of it for a file few
    /// commits changed.
    pub(super) fn in_history(
        &self,
        worktree: &Path,
        oid: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<Option<bool>, String> {
        match self {
            Self::Local => in_history(worktree, oid, cancellation),
            Self::Device(device) => Self::connect(device)
                .and_then(|mut session| device_host::in_history(session.as_mut(), worktree, oid)),
        }
    }

    /// Whether the repository still has the commit `oid`.
    pub(super) fn has_commit(
        &self,
        worktree: &Path,
        oid: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<bool, String> {
        match self {
            Self::Local => has_commit(worktree, oid, cancellation),
            Self::Device(device) => Self::connect(device)
                .and_then(|mut session| device_host::has_commit(session.as_mut(), worktree, oid)),
        }
    }

    /// The branch comparison against `base_ref`, named with today's commits.
    pub(super) fn resolved_branch_basis(
        &self,
        worktree: &Path,
        base_ref: ValidatedRefName,
    ) -> Result<ResolvedBasis, String> {
        match self {
            Self::Local => resolved_branch_basis(worktree, base_ref),
            Self::Device(device) => Self::connect(device).and_then(|mut session| {
                device_host::resolved_branch_basis(session.as_mut(), worktree, base_ref)
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// This computer's host answers exactly as the functions it wraps.
    #[test]
    fn local_host_reads_and_lists_this_computers_worktree() {
        let worktree = tempfile::tempdir().unwrap();
        std::fs::create_dir(worktree.path().join("notes")).unwrap();
        std::fs::write(worktree.path().join("notes/plan.md"), "# Plan\n").unwrap();
        let host = FileHost::default();
        assert!(host.is_local());

        let read = host
            .read(
                worktree.path(),
                Path::new("notes/plan.md"),
                PdfTone::Original,
                None,
                None,
            )
            .unwrap();
        assert_eq!(read.worktree(), worktree.path());
        let (origin, loaded) = read.into_parts();
        let crate::editor::ReadOrigin::Local(root) = origin else {
            panic!("this computer's read names its root");
        };
        assert_eq!(root.path(), worktree.path().canonicalize().unwrap());
        assert!(matches!(
            loaded.unwrap().content,
            crate::editor::FileContent::Editable { ref text, .. } if text == "# Plan\n"
        ));

        assert_eq!(
            host.list_directory(worktree.path(), Path::new("notes"))
                .unwrap(),
            load_directory_listing(worktree.path(), Path::new("notes")).unwrap(),
        );
        let Ok(FileListRead::Listed(None, top)) =
            host.list_files(worktree.path(), true, None, &CancellationToken::new())
        else {
            panic!("a folder tab lists its top level");
        };
        assert_eq!(top, load_directory_files(worktree.path()).unwrap());
        let found = host
            .search_files(worktree.path(), "plan", &CancellationToken::new())
            .unwrap();
        assert_eq!(
            found
                .files
                .iter()
                .map(|file| file.path.clone())
                .collect::<Vec<_>>(),
            vec![std::path::PathBuf::from("notes/plan.md")]
        );
        assert_eq!((found.hidden, found.coverage), (0, Default::default()));
    }
}

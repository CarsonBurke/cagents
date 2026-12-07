//! Where a repository pane's files and Git live.
//!
//! Every read, listing and comparison a [`super::RepositoryRuntime`] makes
//! goes through its [`FileHost`], so the pane never decides by itself which
//! computer's disk or Git answers it. Saves stay with the pane, which writes
//! through the checkout it holds open and keeps recovery copies. Each method blocks and runs on a
//! worker thread, as the free functions it wraps always have.

use std::{path::Path, sync::Arc};

use super::{
    CommittedChoice, FileListRead, RepositoryFile, ResolvedBasis, load_directory_files,
    load_directory_listing, read_repository_files, resolve_basis, resolved_branch_basis,
    search_directory_files,
};
use crate::{
    diff_view::{RenderedDiff, load_repository_diff},
    editor::{FileIoError, FileRead, PdfTone},
    repository::{CancellationToken, DiffBasis, FileInventoryDigest, ValidatedRefName},
};

/// The computer whose files and Git a repository pane reads and changes.
#[derive(Debug, Clone, Default)]
pub enum FileHost {
    /// This computer: its filesystem, held to the worktree by
    /// [`crate::fs_safety`], and its own Git.
    #[default]
    Local,
}

impl FileHost {
    /// Whether the pane's files are on this computer, so that what only this
    /// computer has (a directory lease, a filesystem watch, crash-recovery
    /// custody, language servers, an external editor) applies to them.
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local)
    }

    /// Reads and classifies one file of `worktree`. `original` is the
    /// physical root an earlier read of this pane captured, which a local
    /// read is held to.
    pub(super) fn read(
        &self,
        worktree: &Path,
        path: &Path,
        tone: PdfTone,
        original: Option<Arc<crate::fs_safety::Root>>,
    ) -> Result<FileRead, FileIoError> {
        match self {
            Self::Local => crate::editor::read_file_at(worktree, path, tone, original),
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
                    read_repository_files(worktree, previous, cancellation)
                }
            }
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
        }
    }

    /// Files under a folder tab whose names contain `query`, and how many
    /// more matched than are returned.
    pub(super) fn search_files(
        &self,
        worktree: &Path,
        query: &str,
        token: &CancellationToken,
    ) -> Result<(Vec<RepositoryFile>, usize), String> {
        match self {
            Self::Local => search_directory_files(worktree, query, token),
        }
    }

    /// One path's comparison, rendered.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn diff(
        &self,
        worktree: &Path,
        pathspec: &Path,
        basis: &DiffBasis,
        old_path: Option<&Path>,
        syntax_theme: crate::settings::EditorSyntaxTheme,
        font: cosmic::iced::Font,
        cancellation: &CancellationToken,
    ) -> RenderedDiff {
        match self {
            Self::Local => load_repository_diff(
                worktree,
                pathspec,
                basis,
                old_path,
                syntax_theme,
                font,
                cancellation,
            ),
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
            )
            .unwrap();
        assert_eq!(read.worktree(), worktree.path());
        let (origin, loaded) = read.into_parts();
        let crate::editor::ReadOrigin::Local(root) = origin;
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
        let (found, more) = host
            .search_files(worktree.path(), "plan", &CancellationToken::new())
            .unwrap();
        assert_eq!(
            found
                .iter()
                .map(|file| file.path.clone())
                .collect::<Vec<_>>(),
            vec![std::path::PathBuf::from("notes/plan.md")]
        );
        assert_eq!(more, 0);
    }
}

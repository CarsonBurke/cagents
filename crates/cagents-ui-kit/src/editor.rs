//! Safe single-file loading and atomic saving for native repository editors.

use std::{
    fs::{self, File, Permissions},
    io::{self, Read, Seek, Write},
    path::{Component, Path, PathBuf},
};

use thiserror::Error;

use crate::fs_safety::{self, ResolveError, Root};

mod image_load;
pub mod language;
pub mod retained_save;
pub mod unsaved;

/// Rasterizing a page happens in a child process, so the reader's document
/// lives behind the same module boundary either way: `load_file` opens one on
/// its first page, and the view asks for the pages after that.
pub use crate::document_render::{DocumentPage, PageSize, render_document_page};

pub use crate::repository::editor_file::MAX_EDITABLE_FILE_BYTES;

/// Raster images above this encoded file size are refused rather than decoded.
///
/// Separate from [`MAX_EDITABLE_FILE_BYTES`] because high-resolution PNGs,
/// camera photos, and full-page screenshots routinely exceed 8 MiB and never
/// become an editable text buffer.
pub const MAX_IMAGE_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum per-axis dimension for a single rasterized PDF page.
pub(crate) const MAX_PDF_PAGE_DIMENSION: u32 = 4096;

/// Maximum pixel extent on either axis for a previewed image.
///
/// Generous enough for tall full-page screenshots, wide panoramas, and
/// high-resolution camera captures while rejecting absurd dimensions up front.
pub const MAX_IMAGE_SIDE: u32 = 32_768;

/// Maximum total pixel count (`width * height`) for a previewed image (64 MP).
pub const MAX_IMAGE_PIXELS: u64 = 64 * 1024 * 1024;

/// Transient decoder memory bound for raster images and SVG layers.
pub(crate) const MAX_IMAGE_DECODE_BYTES: u64 = 512 * 1024 * 1024;

/// Maximum SVG source size accepted by the safe native previewer.
const MAX_SVG_BYTES: usize = 2 * 1024 * 1024;

/// Tile edge length used to partition large images into GPU-safe textures.
///
/// Every tile is at most `IMAGE_TILE_SIZE × IMAGE_TILE_SIZE`, which fits in a
/// single `iced_wgpu` atlas layer and respects conservative GPU texture limits.
pub const IMAGE_TILE_SIZE: u32 = 2048;

/// A PDF page is rasterized at this many device pixels per PostScript point.
///
/// A point is 1/72 inch, so this puts a US Letter page at roughly 1224 by
/// 1584 pixels: sharp enough to read body text on a high-density display,
/// and well inside the same pixel budget the image preview already enforces.
pub const PDF_PAGE_SCALE: f32 = 1.7;

/// The most pages a document may declare before the preview refuses it.
///
/// What bounds the cost of a page tree is not this number but where the tree
/// is materialised: the helper process parses it, so a tree that cannot be
/// bounded at all costs one helper process rather than the window. This limit
/// is about the reader instead, because a page counter that cannot be
/// navigated is of no use to them. It is applied in the helper the moment the
/// count is known, and again to the frame the helper sends back.
pub(crate) const MAX_PDF_PAGES: usize = 4096;

/// The most bytes a paged document may occupy.
///
/// Separate from `MAX_EDITABLE_FILE_BYTES` because that limit is about the
/// cost of an editable text buffer and its undo history, which a document
/// never becomes. The rendering helper holds the document bytes, and the
/// browser uses the same limit when fetching a PDF for preview.
pub const MAX_DOCUMENT_BYTES: u64 = 192 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadOnlyReason {
    /// A symbolic link the editor would not follow. `target` is the target as
    /// the refused link spells it, which for a chain is the last link's rather
    /// than the first's: that is the one the reader has to repair.
    Symlink {
        target: PathBuf,
        refusal: LinkRefusal,
    },
    Binary,
    InvalidUtf8,
    Image(String),
    Document(String),
    /// Past the limit that applies to `kind`, which the refusal has to name:
    /// the two limits differ by a factor of twenty-four, so a sentence about
    /// editable files is plainly false about a refused document.
    Oversize {
        bytes: u64,
        limit: u64,
        kind: OversizeKind,
    },
    NotRegularFile,
}

pub use crate::repository::editor_file::LinkRefusal;

/// Which of the file size limits a file was held to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OversizeKind {
    /// The file would have been loaded into an editable text buffer.
    Editable,
    /// The file is a raster image, which never becomes editable and is held
    /// to [`MAX_IMAGE_FILE_BYTES`] instead.
    Image,
    /// The file is a paged document, which never becomes editable and is held
    /// to [`MAX_DOCUMENT_BYTES`] instead.
    Document,
}

/// One GPU-safe RGBA tile of a decoded image, at most [`IMAGE_TILE_SIZE`]
/// pixels on either side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageTile {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub rgba: std::sync::Arc<[u8]>,
}

/// How an image is sized in the native file viewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageZoom {
    /// Fit the entire image inside the viewport, preserving aspect ratio.
    Fit,
    /// Fill the viewport's width and scroll vertically.
    FitWidth,
    /// Explicit pixel scale, indexed into [`ImageZoom::STEPS`].
    Scaled(u8),
}

impl ImageZoom {
    /// Discrete zoom percentages, smallest first.
    const STEPS: [f32; 11] = [0.1, 0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 2.0, 3.0, 4.0, 8.0];
    /// Index of 100% (actual pixel size) in [`Self::STEPS`].
    const ACTUAL: u8 = 4;

    /// Chooses the default view mode for an image of `width × height` pixels.
    ///
    /// Tall images (aspect ratio > 2:1, such as full-page web screenshots)
    /// open in [`Self::FitWidth`] so the top of the page is immediately crisp
    /// and scrollable; standard images open in [`Self::Fit`].
    pub fn default_for(width: u32, height: u32) -> Self {
        if width > 0 && u64::from(height) > u64::from(width) * 2 {
            Self::FitWidth
        } else {
            Self::Fit
        }
    }

    /// Actual pixel size (100%).
    pub const fn actual() -> Self {
        Self::Scaled(Self::ACTUAL)
    }

    /// Scale factor relative to the image's natural pixel dimensions.
    pub fn factor(self) -> f32 {
        match self {
            Self::Fit | Self::FitWidth => 1.0,
            Self::Scaled(step) => Self::STEPS.get(usize::from(step)).copied().unwrap_or(1.0),
        }
    }

    /// Explicit zoom percentage, or `None` for automatic fit modes.
    pub fn percent(self) -> Option<u32> {
        match self {
            Self::Fit | Self::FitWidth => None,
            Self::Scaled(_) => Some((self.factor() * 100.0).round() as u32),
        }
    }

    /// Short readout label for the viewer toolbar.
    pub fn label(self) -> String {
        match self {
            Self::Fit => "Fit".to_owned(),
            Self::FitWidth => "Width".to_owned(),
            Self::Scaled(_) => format!("{}%", (self.factor() * 100.0).round() as u32),
        }
    }

    pub fn larger(self) -> Option<Self> {
        let step = match self {
            Self::Fit | Self::FitWidth => Self::ACTUAL + 1,
            Self::Scaled(step) => step.checked_add(1)?,
        };
        (usize::from(step) < Self::STEPS.len()).then_some(Self::Scaled(step))
    }

    pub fn smaller(self) -> Option<Self> {
        match self {
            Self::Fit | Self::FitWidth => Some(Self::Scaled(Self::ACTUAL - 1)),
            Self::Scaled(step) => step.checked_sub(1).map(Self::Scaled),
        }
    }
}

/// One file as the view will present it, with the path its bytes came from.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedFile {
    /// The worktree-relative file the bytes were read from.
    ///
    /// The requested path, unless that path is a symbolic link: then the file
    /// the link resolves to, which is where an edit has to be saved. Saving to
    /// the link's own name would not update the target but replace the link
    /// with an ordinary file, which is a change the reader never asked for.
    /// A link that could not be followed reports the link itself, so the
    /// source always names something the worktree contains.
    pub source: PathBuf,
    pub content: FileContent,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FileContent {
    Editable {
        text: String,
        content_hash: blake3::Hash,
        markdown: bool,
    },
    /// Already decoded off the UI thread; never enters the text/save pipeline.
    Image {
        width: u32,
        height: u32,
        /// Encoded file size in bytes (0 when synthesized).
        file_bytes: u64,
        /// Whether any pixel has alpha `< 255`.
        has_transparency: bool,
        /// GPU-safe RGBA tiles, each at most [`IMAGE_TILE_SIZE`] per axis.
        tiles: Vec<ImageTile>,
    },
    /// A paged document, rasterized one page at a time in a helper process.
    ///
    /// No document bytes are retained: the helper re-reads the file per page,
    /// which keeps up to `MAX_DOCUMENT_BYTES`, and the page-tree parsing a
    /// crafted document can turn into a stack overflow, out of this process.
    /// The cost is that a page turned to after the file changed on disk comes
    /// from the new bytes, which is a far better trade than an abort that
    /// takes every unsaved buffer in the window with it.
    Pdf {
        pages: usize,
        page: PdfPage,
        /// This computer's private copy of a device's document, which its
        /// pages are read from, or `None` for a worktree on this computer,
        /// whose own file they are read from.
        copy: Option<PathBuf>,
    },
    ReadOnly(ReadOnlyReason),
}

/// One rasterized PDF page.
#[derive(Debug, Clone, PartialEq)]
pub struct PdfPage {
    pub index: usize,
    pub width: u32,
    pub height: u32,
    /// How wide the page is in PostScript points, which is what it would
    /// print at.
    ///
    /// Carried alongside the raster because the raster's own width is not a
    /// reliable stand-in: a page large enough to reach the preview's pixel
    /// limit is rasterized at a smaller scale than was asked for, and a
    /// viewer sizing the sheet from the pixels would then draw every step
    /// past that limit at the same size while telling the reader otherwise.
    pub points_wide: f32,
    pub rgba: cosmic::iced::advanced::graphics::core::Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FileIoError {
    #[error("repository path must be a non-empty relative path without traversal")]
    InvalidRepositoryPath,
    #[error("repository root is unavailable: {0}")]
    InvalidRepositoryRoot(String),
    #[error("path escapes the repository worktree")]
    OutsideWorktree,
    #[error("file operation failed: {0}")]
    Io(String),
    /// Nothing is at the path.
    #[error("file operation failed: {0}")]
    Missing(String),
    /// A device window's read or save that the device refused or could not
    /// be asked, in words for the person who asked.
    #[error("{0}")]
    Device(String),
    /// A device window's read that ended with the connection, so nothing is
    /// known of the file.
    #[error("{0}")]
    DeviceLost(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveOutcome {
    Saved {
        content_hash: blake3::Hash,
        durability: SaveDurability,
    },
    Conflict {
        disk_hash: blake3::Hash,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveDurability {
    /// The replacement and its parent-directory entry were synced.
    Durable,
    /// The destination was replaced, but syncing its parent directory failed.
    /// The new bytes are the live disk baseline even though crash durability is
    /// not guaranteed.
    Unconfirmed { error: String },
}

pub fn validate_repo_path(path: &Path) -> Result<(), FileIoError> {
    if path.as_os_str().is_empty() || path.is_absolute() {
        return Err(FileIoError::InvalidRepositoryPath);
    }
    if path
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(FileIoError::InvalidRepositoryPath);
    }
    Ok(())
}

/// Loads one file, already classified and decoded for the view.
///
/// A symbolic link is followed as long as it stays inside the worktree, and
/// the result names the file it led to; see [`LoadedFile::source`] for why the
/// caller has to know. A link that leaves the worktree, dangles or loops is
/// presented read-only with the reason, because the alternative — an editor
/// that silently reads and writes outside the tree — is the one thing the
/// resolution in [`fs_safety`] exists to rule out.
///
/// `tone` only reaches the document path. A page is rasterized before the
/// view sees it, so the caller has to say which surface it is destined for;
/// the alternative is rendering every page twice whenever the shell is dark.
pub fn load_file(
    worktree: &Path,
    relative_path: &Path,
    tone: PdfTone,
) -> Result<LoadedFile, FileIoError> {
    let root = open_read_root(worktree)?;
    load_file_at(&root, relative_path, tone)
}

/// Capture the original physical root in the read worker, before reading any
/// mutable document. Later reads and saves retain this same descriptor.
pub(crate) fn open_read_root(worktree: &Path) -> Result<Root, FileIoError> {
    worktree_root(worktree)
}

pub(crate) fn validate_read_root_named(root: &Root) -> Result<(), FileIoError> {
    validate_read_root_for_worktree(root, root.path())
}
fn validate_read_root_for_worktree(root: &Root, worktree: &Path) -> Result<(), FileIoError> {
    let named = worktree_root(worktree)?;
    #[cfg(target_os = "linux")]
    let same = fs_safety::recovery_directory_stamp(root).map_err(io_error)?
        == fs_safety::recovery_directory_stamp(&named).map_err(io_error)?;
    #[cfg(not(target_os = "linux"))]
    let same = {
        use std::os::unix::fs::MetadataExt;
        let held = root.metadata().map_err(io_error)?;
        let current = named.metadata().map_err(io_error)?;
        held.dev() == current.dev() && held.ino() == current.ino()
    };
    if !same {
        return Err(FileIoError::Io(
            "The original worktree was replaced; reopen the pane before reading or saving".into(),
        ));
    }
    Ok(())
}

/// Where a [`FileRead`]'s bytes came from, which is what a later save of
/// them is held to.
#[derive(Debug, Clone)]
pub enum ReadOrigin {
    /// This computer's worktree, as the physical root the read opened.
    Local(std::sync::Arc<Root>),
    /// A device window's worktree, which its device read and holds a save
    /// to; nothing on this computer stands for it.
    Device {
        revision: Option<crate::fs_safety::FileRevision>,
    },
}

/// A completed read from one original physical scope. Only the worker can
/// construct this association; a pure root setter alone cannot admit Save.
#[derive(Debug, Clone)]
pub struct FileRead {
    pub(crate) watch_revision: Option<u64>,
    pub(crate) local_revision: Option<fs_safety::FileRevision>,
    /// Whether anyone may run the editable file read here, as the bits of
    /// its mode that say so.
    pub(crate) executable: u32,
    /// Text for this file that a window which is gone never saved.
    pub(crate) unsaved: Option<unsaved::Recovered>,
    /// The file a link refused for leaving the worktree leads to, for a pane
    /// that shows this one file, whose directory says nothing.
    pub(crate) outside: Option<PathBuf>,
    /// The indentation `.editorconfig` gives an editable file. A device's
    /// worktree is not read for one.
    pub(crate) editorconfig: crate::editor_indent::EditorConfig,
    worktree: PathBuf,
    origin: ReadOrigin,
    result: Result<LoadedFile, FileIoError>,
}
impl FileRead {
    pub(crate) fn source(&self) -> Option<&Path> {
        self.result
            .as_ref()
            .ok()
            .map(|loaded| loaded.source.as_path())
    }
    pub fn worktree(&self) -> &Path {
        &self.worktree
    }
    /// Whether the read opened a buffer for editing that is Markdown, or
    /// that may become Markdown because its content decides.
    pub(crate) fn may_be_markdown(&self) -> bool {
        match &self.result {
            Ok(LoadedFile {
                source,
                content: FileContent::Editable { markdown, .. },
            }) => *markdown || language::markdown_by_name(source).is_none(),
            _ => false,
        }
    }
    pub fn into_parts(self) -> (ReadOrigin, Result<LoadedFile, FileIoError>) {
        (self.origin, self.result)
    }

    /// A read a device answered for `worktree`, on that device.
    pub(crate) fn from_device(
        worktree: &Path,
        result: Result<(LoadedFile, Option<crate::fs_safety::FileRevision>), FileIoError>,
    ) -> Self {
        let (result, revision) = match result {
            Ok((file, revision)) => (Ok(file), revision),
            Err(error) => (Err(error), None),
        };
        Self {
            watch_revision: None,
            local_revision: None,
            executable: 0,
            unsaved: None,
            outside: None,
            editorconfig: crate::editor_indent::EditorConfig::default(),
            worktree: worktree.to_owned(),
            origin: ReadOrigin::Device { revision },
            result,
        }
    }
}

pub(crate) fn read_file_at(
    worktree: &Path,
    relative: &Path,
    view: PdfView,
    original: Option<std::sync::Arc<Root>>,
) -> Result<FileRead, FileIoError> {
    let root = match original {
        Some(root) => root,
        None => std::sync::Arc::new(open_read_root(worktree)?),
    };
    let read = validate_read_root_for_worktree(&root, worktree)
        .and_then(|()| load_file_at_original(&root, relative, view))
        .and_then(|read| {
            validate_read_root_for_worktree(&root, worktree)?;
            Ok(read)
        });
    let (result, local_revision) = match read {
        Ok((loaded, revision)) => (Ok(loaded), revision),
        Err(error) => (Err(error), None),
    };
    let (editorconfig, executable) = match &result {
        Ok(LoadedFile {
            source,
            content: FileContent::Editable { .. },
        }) => (
            crate::editor_indent::read_editorconfig(&root, source),
            fs_safety::metadata_beneath(&root, source).map_or(0, |metadata| {
                std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & 0o111
            }),
        ),
        _ => (crate::editor_indent::EditorConfig::default(), 0),
    };
    let outside = match &result {
        Ok(LoadedFile {
            content:
                FileContent::ReadOnly(ReadOnlyReason::Symlink {
                    refusal: LinkRefusal::LeavesWorktree,
                    ..
                }),
            ..
        }) => fs::canonicalize(worktree.join(relative))
            .ok()
            .filter(|target| target.is_file()),
        _ => None,
    };
    // A file that is gone takes nothing back unless it is asked for by the
    // name its text was kept under.
    let unsaved = match &result {
        Ok(LoadedFile {
            source,
            content: FileContent::Editable { text, .. },
        }) => unsaved::find(&worktree.join(source)).and_then(|unsaved| {
            if without_byte_order_mark(&unsaved.text) == without_byte_order_mark(text) {
                unsaved.discard();
                return None;
            }
            Some(unsaved)
        }),
        Err(FileIoError::Missing(_)) => unsaved::find(&worktree.join(relative)),
        _ => None,
    };
    Ok(FileRead {
        watch_revision: None,
        local_revision,
        executable,
        unsaved,
        outside,
        editorconfig,
        worktree: worktree.to_owned(),
        origin: ReadOrigin::Local(root),
        result,
    })
}

/// What some editors begin a file with to say that it is UTF-8.
pub(crate) const BYTE_ORDER_MARK: &str = "\u{feff}";

/// `text`, read from a file, as an editor shows it.
pub(crate) fn without_byte_order_mark(text: &str) -> &str {
    text.strip_prefix(BYTE_ORDER_MARK).unwrap_or(text)
}

pub(crate) fn load_file_at(
    root: &Root,
    relative_path: &Path,
    tone: PdfTone,
) -> Result<LoadedFile, FileIoError> {
    validate_read_root_named(root)?;
    load_file_at_original(root, relative_path, PdfView::opening(tone)).map(|(loaded, _)| loaded)
}

fn load_file_at_original(
    root: &Root,
    relative_path: &Path,
    view: PdfView,
) -> Result<(LoadedFile, Option<fs_safety::FileRevision>), FileIoError> {
    use crate::repository::editor_file::{EditorSource, resolve_editor_source};
    validate_repo_path(relative_path)?;
    match resolve_editor_source(root, relative_path).map_err(resolve_error)? {
        EditorSource::Refused {
            link,
            target,
            refusal,
        } => Ok((refused_link(link, target, refusal), None)),
        EditorSource::WorktreeItself { source } => Ok((
            LoadedFile {
                source,
                content: FileContent::ReadOnly(ReadOnlyReason::NotRegularFile),
            },
            None,
        )),
        EditorSource::Found { source, metadata } => {
            let (content, revision) =
                load_regular_file(root, root.path(), &source, metadata, view)?;
            Ok((LoadedFile { source, content }, revision))
        }
    }
}

/// The link at `link`, holding `target`, presented rather than followed.
pub(crate) fn refused_link(link: PathBuf, target: PathBuf, refusal: LinkRefusal) -> LoadedFile {
    LoadedFile {
        source: link,
        content: FileContent::ReadOnly(ReadOnlyReason::Symlink { target, refusal }),
    }
}

/// Reads and classifies the regular file at `relative_path`, whose name was
/// just found to describe something other than a link.
fn load_regular_file(
    root: &Root,
    worktree: &Path,
    relative_path: &Path,
    metadata: fs::Metadata,
    view: PdfView,
) -> Result<(FileContent, Option<fs_safety::FileRevision>), FileIoError> {
    if !metadata.is_file() {
        return Ok((FileContent::ReadOnly(ReadOnlyReason::NotRegularFile), None));
    }

    // Everything from here on describes the open descriptor, not the name:
    // `metadata_beneath` answered about a name, and a build, a `git checkout`
    // or a hostile local process can put a different object behind it before
    // the read. The kind and the size are therefore taken again from the file
    // whose bytes are actually about to be read.
    let mut file =
        crate::file_read::Reader::open_beneath(root, relative_path).map_err(resolve_error)?;
    let info = file.info;
    if !info.regular {
        return Ok((FileContent::ReadOnly(ReadOnlyReason::NotRegularFile), None));
    }
    // Documents and images each have their own larger file size limits. Probe
    // the file header on the same open descriptor without reading the whole
    // file into memory first.
    let prefix = file.prefix(32).map_err(io_error)?;
    let (limit, kind) = file_size_limit(relative_path, &prefix);
    let document = kind == OversizeKind::Document;
    if info.bytes > limit {
        return Ok((
            FileContent::ReadOnly(ReadOnlyReason::Oversize {
                bytes: info.bytes,
                limit,
                kind,
            }),
            None,
        ));
    }
    if document {
        // The document's bytes deliberately never enter this process. The
        // helper re-reads the file by name, which is what keeps both the
        // document and hayro's page-tree parsing - the part a crafted
        // document turns into an abort - outside the process holding the
        // reader's unsaved work. The name was just resolved beneath the
        // worktree root, and pointing the helper at a different file means
        // already having write access to the worktree, which is enough to
        // change the document itself.
        drop(file);
        let path = worktree.join(relative_path);
        return Ok((
            match render_document_page(&path, view.page, view.tone, view.zoom) {
                Ok(DocumentPage { pages, page, .. }) => FileContent::Pdf {
                    pages,
                    page,
                    copy: None,
                },
                Err(reason) => FileContent::ReadOnly(ReadOnlyReason::Document(reason)),
            },
            None,
        ));
    }

    // A file can grow after metadata was read. Bound the read itself, not only
    // its result, so a concurrently growing file cannot exhaust memory.
    let (bytes, revision) = file.read_at_versioned(0, limit + 1).map_err(io_error)?;
    if bytes.len() as u64 > limit {
        return Ok((
            FileContent::ReadOnly(ReadOnlyReason::Oversize {
                bytes: bytes.len() as u64,
                limit,
                kind,
            }),
            None,
        ));
    }
    Ok((classify_contents(relative_path, bytes), Some(revision)))
}

/// Decides which file size limit applies to `relative_path` given its leading
/// bytes `prefix` (at least 32 bytes when the file is that long).
pub(crate) fn file_size_limit(relative_path: &Path, prefix: &[u8]) -> (u64, OversizeKind) {
    if prefix.starts_with(b"%PDF-") {
        return (MAX_DOCUMENT_BYTES, OversizeKind::Document);
    }
    if is_image_prefix(relative_path, prefix) {
        return (MAX_IMAGE_FILE_BYTES, OversizeKind::Image);
    }
    (MAX_EDITABLE_FILE_BYTES, OversizeKind::Editable)
}

fn is_image_prefix(relative_path: &Path, prefix: &[u8]) -> bool {
    image::guess_format(prefix).is_ok_and(|format| {
        !weak_signature(format) || image::ImageFormat::from_path(relative_path).is_ok()
    })
}

/// What the whole contents `bytes` of the file at `relative_path` are, as
/// the view will present them: an SVG or another image, editable text, or
/// read-only bytes with the reason. The caller has held them to the limit
/// chosen by [`file_size_limit`].
pub(crate) fn classify_contents(relative_path: &Path, bytes: Vec<u8>) -> FileContent {
    if relative_path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("svg"))
    {
        return decode_svg(&bytes)
            .unwrap_or_else(|reason| FileContent::ReadOnly(ReadOnlyReason::Image(reason)));
    }
    // A file named as an image that decodes is an image. The content picks
    // the decoder, because a misnamed image is still an image.
    let mut failure = None;
    if let Ok(named) = image::ImageFormat::from_path(relative_path) {
        let format = image::guess_format(&bytes).unwrap_or(named);
        match image_load::decode_raster(&bytes, format) {
            Ok(image) => return image,
            Err(reason) => failure = Some(reason),
        }
    }
    // Otherwise a file that reads as text is text, whatever its name or its
    // first bytes claim: a Git LFS pointer named `logo.png`, an error page
    // saved as `.jpg`, or prose that begins with one of the printable
    // signatures ("BM", "P1" to "P7", "DDS ", "qoif", "GIF89a").
    // Never admit a >MAX_EDITABLE_FILE_BYTES file into an editable buffer even
    // if it carried an image-like prefix (e.g. a huge text file starting with
    // "GIF89a" or "BM").
    let (bytes, reason) = if bytes.contains(&0) {
        (bytes, ReadOnlyReason::Binary)
    } else if bytes.len() as u64 > MAX_EDITABLE_FILE_BYTES {
        (
            bytes,
            ReadOnlyReason::Oversize {
                bytes: 0,
                limit: MAX_EDITABLE_FILE_BYTES,
                kind: OversizeKind::Editable,
            },
        )
    } else {
        match String::from_utf8(bytes) {
            Ok(text) => return editable_text(relative_path, text),
            Err(error) => (error.into_bytes(), ReadOnlyReason::InvalidUtf8),
        }
    };
    let reason = match reason {
        ReadOnlyReason::Oversize { limit, kind, .. } => ReadOnlyReason::Oversize {
            bytes: bytes.len() as u64,
            limit,
            kind,
        },
        other => other,
    };
    // Bytes that are not text but that a name or a signature says are an
    // image get the decoder's reason, which says more than "binary data"
    // about a truncated or oversized picture. A named file was decoded
    // above and is not decoded again.
    if let Some(reason) = failure {
        return FileContent::ReadOnly(ReadOnlyReason::Image(reason));
    }
    if let Ok(format) = image::guess_format(&bytes) {
        match image_load::decode_raster(&bytes, format) {
            Ok(image) => return image,
            // A weak signature is no evidence on its own, so a file it fails
            // to decode is classified by its bytes.
            Err(_) if weak_signature(format) => {}
            Err(reason) => return FileContent::ReadOnly(ReadOnlyReason::Image(reason)),
        }
    }
    FileContent::ReadOnly(reason)
}

/// Whether `format`'s signature, as `image::guess_format` matches it, is too
/// weak to call a file an image without a name that says so: two bytes
/// ("BM", "P1" to "P7") or printable ASCII ("DDS ", "qoif", "farbfeld",
/// "#?RADIANCE") that text in another encoding, or another binary format,
/// can begin with. The rest pin binary bytes (PNG, JPEG, TIFF, ICO, OpenEXR,
/// the AVIF and WebP containers) or are distinctive enough (GIF).
fn weak_signature(format: image::ImageFormat) -> bool {
    use image::ImageFormat::{Bmp, Dds, Farbfeld, Hdr, Pnm, Qoi};
    matches!(format, Bmp | Pnm | Dds | Qoi | Farbfeld | Hdr)
}

/// The editable buffer for `text`, read from `relative_path`.
///
/// A name that does not say whether the file is Markdown leaves it to the
/// text, read here on the loading worker so the buffer opens already knowing.
fn editable_text(relative_path: &Path, text: String) -> FileContent {
    let markdown = language::markdown_by_name(relative_path).unwrap_or_else(|| {
        language::infer_markdown(language::inference_prefix(text.lines()).as_str(), false)
    });
    FileContent::Editable {
        content_hash: blake3::hash(text.as_bytes()),
        text,
        markdown,
    }
}

pub(crate) fn check_image_dimensions(width: u32, height: u32) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err(format!(
            "Image has empty dimensions ({width} × {height} pixels)."
        ));
    }
    if width > MAX_IMAGE_SIDE || height > MAX_IMAGE_SIDE {
        return Err(format!(
            "Image dimensions ({width} × {height} pixels) exceed the maximum {MAX_IMAGE_SIDE} px per side."
        ));
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > MAX_IMAGE_PIXELS {
        let mp = pixels as f64 / (1024.0 * 1024.0);
        let max_mp = MAX_IMAGE_PIXELS / (1024 * 1024);
        return Err(format!(
            "Image ({width} × {height} pixels, {mp:.1} MP) exceeds the {max_mp} MP preview limit."
        ));
    }
    Ok(())
}

pub(crate) fn check_pdf_page_dimensions(width: u32, height: u32) -> Result<(), String> {
    if width == 0
        || height == 0
        || width > MAX_PDF_PAGE_DIMENSION
        || height > MAX_PDF_PAGE_DIMENSION
    {
        return Err(format!(
            "Page exceeds the preview limit of {MAX_PDF_PAGE_DIMENSION} × {MAX_PDF_PAGE_DIMENSION} pixels."
        ));
    }
    Ok(())
}

fn cached_svg_fontdb<V: Copy + PartialOrd>(
    cache: &std::sync::Mutex<Option<(V, std::sync::Arc<resvg::usvg::fontdb::Database>)>>,
    version: V,
    load: impl FnOnce() -> resvg::usvg::fontdb::Database,
) -> std::sync::Arc<resvg::usvg::fontdb::Database> {
    use std::sync::Arc;
    {
        let guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((cached_version, db)) = guard.as_ref()
            && *cached_version >= version
        {
            return Arc::clone(db);
        }
    }
    let cloned = Arc::new(load());
    let mut guard = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((cached_version, db)) = guard.as_ref()
        && *cached_version >= version
    {
        return Arc::clone(db);
    }
    *guard = Some((version, Arc::clone(&cloned)));
    cloned
}

fn svg_fontdb() -> std::sync::Arc<resvg::usvg::fontdb::Database> {
    use cosmic::iced::advanced::graphics::text::{Version, font_system};
    use std::sync::{Arc, Mutex};

    static CACHE: Mutex<Option<(Version, Arc<resvg::usvg::fontdb::Database>)>> = Mutex::new(None);

    let system = font_system()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let version = system.version();
    cached_svg_fontdb(&CACHE, version, || system.db().clone())
}

pub(crate) fn decode_svg_rgba(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    if bytes.len() > MAX_SVG_BYTES {
        return Err("SVG exceeds the 2 MiB safe preview limit.".into());
    }
    let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
    // Parse with DTDs disabled before usvg. Bound reference expansion before
    // conversion, then bound intermediate surfaces in the resolved render tree.
    let xml = roxmltree::Document::parse(text).map_err(|error| error.to_string())?;
    for (index, node) in xml.descendants().enumerate() {
        if index >= 4096 || node.ancestors().take(33).count() > 32 {
            return Err("SVG exceeds the safe preview complexity limit.".into());
        }
        if !node.is_element() {
            continue;
        }
        if matches!(
            node.tag_name().name(),
            "image" | "filter" | "mask" | "pattern" | "foreignObject"
        ) {
            return Err("This SVG uses embedded resources or effects that exceed the safe native preview contract. Open it externally to view the full image.".into());
        }
    }
    let mut ids = std::collections::HashMap::new();
    for node in xml.descendants() {
        if let Some(id) = svg_attribute(node, None, "id") {
            ids.entry(id).or_insert(node);
        }
    }
    check_svg_expansion(
        xml.root_element(),
        &ids,
        0,
        &mut 4096,
        &mut (MAX_EDITABLE_FILE_BYTES as usize),
    )?;
    check_svg_clip_paths(&xml, &ids)?;
    let options = resvg::usvg::Options {
        image_href_resolver: resvg::usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _| None),
            resolve_string: Box::new(|_, _| None),
        },
        // Reuse the application's already-discovered fonts via a versioned
        // cache, without rescanning the filesystem, cloning the full font
        // database on every SVG render, or resolving any SVG-provided font.
        fontdb: svg_fontdb(),
        ..Default::default()
    };
    let tree = resvg::usvg::Tree::from_str(text, &options).map_err(|error| error.to_string())?;
    let size = tree.size().to_int_size();
    check_image_dimensions(size.width(), size.height())?;
    let mut layer_bytes = u64::from(size.width()) * u64::from(size.height()) * 4;
    check_svg_layers(tree.root(), 0, &mut layer_bytes, &mut 4096)?;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(size.width(), size.height())
        .ok_or_else(|| "Could not allocate the bounded SVG preview.".to_string())?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::identity(),
        &mut pixmap.as_mut(),
    );
    // tiny-skia stores premultiplied alpha; Iced's RGBA handle expects straight
    // alpha. Unpremultiply in place, preserving transparent pixels.
    for pixel in pixmap.data_mut().chunks_exact_mut(4) {
        let alpha = u32::from(pixel[3]);
        if alpha != 0 {
            for channel in &mut pixel[..3] {
                *channel = ((u32::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }
    Ok((size.width(), size.height(), pixmap.take()))
}

pub(crate) fn decode_svg(bytes: &[u8]) -> Result<FileContent, String> {
    let (width, height, rgba) = decode_svg_rgba(bytes)?;
    let has_transparency = image_load::rgba_has_transparency(&rgba);
    let tiles = image_load::tile_rgba(width, height, rgba);
    Ok(FileContent::Image {
        width,
        height,
        file_bytes: bytes.len() as u64,
        has_transparency,
        tiles,
    })
}

/// How a PDF page's colors are adapted to the surface it is read on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PdfTone {
    /// The page exactly as the document specifies it.
    Original,
    /// The page adapted for reading on a dark surface, with `paper` as the
    /// color the document's own white becomes.
    ///
    /// The color is carried rather than assumed because it is the shell's,
    /// not the viewer's: a page recolored to absolute black is not the same
    /// shade as anything else on screen, and a reader who changed their theme
    /// changed this too.
    Inverted { paper: [u8; 3] },
}

/// Everything about an open document that decides which raster belongs on
/// screen.
///
/// One value rather than three fields compared pairwise, because every place
/// that asks "is this the page the reader is looking at" has to ask about all
/// three, and a comparison that forgets one silently accepts a stale raster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PdfView {
    pub page: usize,
    pub tone: PdfTone,
    pub zoom: PdfZoom,
}

impl PdfView {
    /// A document nobody has read yet: its first page, at the pane's width.
    pub fn opening(tone: PdfTone) -> Self {
        Self {
            page: 0,
            tone,
            zoom: PdfZoom::default(),
        }
    }
}

/// Logical pixels per PostScript point at 100% zoom.
///
/// A point is 1/72 inch and the conventional screen inch is 96 pixels, so
/// 100% puts a page on screen at the size it would print. `PDF_PAGE_SCALE` is
/// deliberately larger than this: the raster is supersampled so the page stays
/// sharp, and the viewer then draws it at the size the reader asked for.
pub const PDF_LOGICAL_SCALE: f32 = 96.0 / 72.0;

/// How large a page is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PdfZoom {
    /// As wide as the pane reading it, which is what the viewer did before the
    /// size could be changed at all, and the only setting whose result depends
    /// on the window rather than on the document.
    #[default]
    Fit,
    /// A fraction of the page's printed size, indexed into [`PdfZoom::STEPS`].
    Scaled(u8),
}

impl PdfZoom {
    /// The steps a reader moves through, smallest first.
    ///
    /// Discrete steps rather than a continuous scale, because each change
    /// costs a rasterization in another process, and a reader dragging a
    /// slider would ask for renders they never look at.
    const STEPS: [f32; 7] = [0.5, 0.75, 1.0, 1.25, 1.5, 2.0, 3.0];
    /// Where `STEPS` holds the printed size, which is where stepping away
    /// from [`PdfZoom::Fit`] enters the list.
    const PRINTED: u8 = 2;

    /// How much of the page's printed size this draws, which is also the
    /// resolution the raster is rendered at. `Fit` renders at the printed
    /// size and is then drawn to the pane's width.
    ///
    /// The table is reached through `get`, because the step is a public field
    /// of a public variant and so any caller can name one that is not a step.
    pub fn factor(self) -> f32 {
        let printed = Self::STEPS[usize::from(Self::PRINTED)];
        match self {
            Self::Fit => printed,
            Self::Scaled(step) => Self::STEPS
                .get(usize::from(step))
                .copied()
                .unwrap_or(printed),
        }
    }

    /// The step as a reader reads it, or `None` for `Fit`, whose size is the
    /// pane's and so cannot be stated as a fraction of the page.
    pub fn percent(self) -> Option<u32> {
        match self {
            Self::Fit => None,
            Self::Scaled(_) => Some((self.factor() * 100.0).round() as u32),
        }
    }

    /// The next step in, or `None` at the largest, so a control can be
    /// withheld rather than press to no effect.
    ///
    /// Stepping away from `Fit` skips the printed size, because a pane is
    /// usually about one page wide and landing on the step nearest to what is
    /// already on screen would spend a press without changing anything the
    /// reader can see. The printed size is still reachable from either
    /// neighbour.
    ///
    /// Neither control can promise a direction while leaving `Fit`, because
    /// how large a fitted page is drawn depends on the pane, which nothing
    /// here measures. A page fitted into a pane much wider than itself is
    /// already past 125%, and stepping in then draws it smaller. The steps
    /// either side of the printed size are the closest thing to the fitted
    /// size that can be named without measuring.
    pub fn larger(self) -> Option<Self> {
        let step = match self {
            Self::Fit => Self::PRINTED + 1,
            Self::Scaled(step) => step.checked_add(1)?,
        };
        (usize::from(step) < Self::STEPS.len()).then_some(Self::Scaled(step))
    }

    pub fn smaller(self) -> Option<Self> {
        match self {
            Self::Fit => Some(Self::Scaled(Self::PRINTED - 1)),
            Self::Scaled(step) => step.checked_sub(1).map(Self::Scaled),
        }
    }

    pub fn is_fit(self) -> bool {
        matches!(self, Self::Fit)
    }

    /// How wide the page is drawn, in logical pixels, for a page `points_wide`
    /// points wide. `None` is `Fit`, which takes the pane's width instead.
    ///
    /// Taken from the page's printed width rather than from the raster, so a
    /// page whose scale the helper had to clamp is still drawn at the size the
    /// label reports, by stretching the raster it could produce. Sizing from
    /// the pixels instead would draw every step past that limit identically
    /// while the label went on counting up.
    pub fn logical_width(self, points_wide: f32) -> Option<f32> {
        match self {
            Self::Fit => None,
            Self::Scaled(_) => Some((points_wide * PDF_LOGICAL_SCALE * self.factor()).max(1.0)),
        }
    }
}

/// The attribute called `name` in exactly that `namespace`. `Node::attribute`
/// takes a bare name in any namespace, which isn't the one usvg reads.
fn svg_attribute<'a>(
    node: roxmltree::Node<'a, '_>,
    namespace: Option<&str>,
    name: &str,
) -> Option<&'a str> {
    node.attributes()
        .find(|attribute| attribute.name() == name && attribute.namespace() == namespace)
        .map(|attribute| attribute.value())
}

/// What `node` links to, as usvg resolves it: an `xlink:href` goes first.
fn svg_link<'a>(node: roxmltree::Node<'a, '_>) -> Option<&'a str> {
    svg_attribute(node, Some("http://www.w3.org/1999/xlink"), "href")
        .or_else(|| svg_attribute(node, None, "href"))
}

/// The id a link within the file names, which ends at its first space.
fn svg_target(link: &str) -> Option<&str> {
    link.strip_prefix('#')?.split(' ').next()
}

fn check_svg_expansion<'a, 'input>(
    node: roxmltree::Node<'a, 'input>,
    ids: &std::collections::HashMap<&'a str, roxmltree::Node<'a, 'input>>,
    depth: usize,
    remaining: &mut usize,
    remaining_bytes: &mut usize,
) -> Result<(), String> {
    if depth > 32 || *remaining == 0 {
        return Err("SVG exceeds the safe preview reference/complexity limit.".into());
    }
    *remaining -= 1;
    // A small number of references can still repeat one enormous path. Charge
    // its source bytes on every expansion as well as charging element count.
    *remaining_bytes = remaining_bytes
        .checked_sub(node.range().len())
        .ok_or_else(|| "SVG references exceed the safe preview expansion limit.".to_string())?;
    if node.has_tag_name("use") {
        let href = svg_link(node).unwrap_or("");
        if let Some(id) = svg_target(href) {
            if let Some(target) = ids.get(id) {
                check_svg_expansion(*target, ids, depth + 1, remaining, remaining_bytes)?;
            }
        } else if !href.is_empty() {
            return Err("External SVG references are not supported by the safe preview.".into());
        }
    }
    for child in node.children() {
        check_svg_expansion(child, ids, depth + 1, remaining, remaining_bytes)?;
    }
    Ok(())
}

/// How many clip paths of an SVG may be clipped by another.
const MAX_LINKED_CLIP_PATHS: usize = 128;

/// usvg recurses from a clip path into the one that clips it or a shape in
/// it, so a long enough chain would overflow the stack.
fn check_svg_clip_paths<'a, 'input>(
    xml: &'a roxmltree::Document<'input>,
    ids: &std::collections::HashMap<&'a str, roxmltree::Node<'a, 'input>>,
) -> Result<(), String> {
    let by_rule = xml
        .descendants()
        .any(|node| node.is_text() && node.text().is_some_and(|text| text.contains("clip-path")));
    let clipped = |node: roxmltree::Node<'_, '_>| {
        node.attributes().any(|attribute| {
            attribute.name() == "clip-path"
                || (attribute.name() == "style" && attribute.value().contains("clip-path"))
        })
    };
    // A `use` can bring in a clipped shape from outside the clip path.
    let brings_clipped = |node: roxmltree::Node<'_, '_>| {
        svg_link(node)
            .and_then(|link| ids.get(svg_target(link)?))
            .is_some_and(|target| {
                target
                    .descendants()
                    .any(|node| clipped(node) || node.has_tag_name("use"))
            })
    };
    let linked = xml
        .descendants()
        .filter(|node| node.has_tag_name("clipPath"))
        .filter(|clip| {
            by_rule
                || clip
                    .descendants()
                    .any(|node| clipped(node) || brings_clipped(node))
        })
        .count();
    if linked > MAX_LINKED_CLIP_PATHS {
        return Err("SVG exceeds the safe preview reference/complexity limit.".into());
    }
    Ok(())
}

fn check_svg_layers(
    group: &resvg::usvg::Group,
    depth: usize,
    bytes: &mut u64,
    remaining: &mut usize,
) -> Result<(), String> {
    if depth > 32 || *remaining == 0 {
        return Err("SVG exceeds the safe preview render complexity limit.".into());
    }
    *remaining -= 1;
    if !group.filters().is_empty() || group.mask().is_some() {
        return Err("SVG filters and masks are not supported by the bounded preview.".into());
    }
    if group.should_isolate() {
        let bounds = group.abs_layer_bounding_box();
        let width = bounds.width().ceil() as u32;
        let height = bounds.height().ceil() as u32;
        check_image_dimensions(width, height)?;
        // Include rounding around the layer and a second clipping surface.
        *bytes = bytes.saturating_add((u64::from(width) + 2) * (u64::from(height) + 2) * 8);
        if *bytes > MAX_IMAGE_DECODE_BYTES {
            return Err("SVG intermediate layers exceed the safe preview memory limit.".into());
        }
    }
    for node in group.children() {
        match node {
            resvg::usvg::Node::Group(child) => {
                check_svg_layers(child, depth + 1, bytes, remaining)?
            }
            resvg::usvg::Node::Text(text) => {
                check_svg_layers(text.flattened(), depth + 1, bytes, remaining)?
            }
            _ => {
                if *remaining == 0 {
                    return Err("SVG exceeds the safe preview render complexity limit.".into());
                }
                *remaining -= 1;
            }
        }
    }
    Ok(())
}

/// Replaces a regular file's contents atomically, preserving its permissions,
/// its POSIX access ACL and its content extended attributes.
///
/// The destination is compared against the baseline the buffer was loaded from
/// unless `overwrite` is set, and a mismatch is reported rather than
/// overwritten.
pub fn save_file(
    worktree: &Path,
    relative_path: &Path,
    text: &str,
    expected_disk_hash: blake3::Hash,
    overwrite: bool,
) -> Result<SaveOutcome, FileIoError> {
    let _protection = crate::worktree_cleanup::protect(worktree).map_err(io_error)?;
    save_file_with_hooks(
        worktree,
        relative_path,
        text,
        expected_disk_hash,
        overwrite,
        || Ok(()),
        fs_safety::sync_directory,
    )
}

fn save_file_with_hooks(
    worktree: &Path,
    relative_path: &Path,
    text: &str,
    expected_disk_hash: blake3::Hash,
    overwrite: bool,
    before_publish: impl FnOnce() -> io::Result<()>,
    sync_parent: impl FnOnce(&Root) -> io::Result<()>,
) -> Result<SaveOutcome, FileIoError> {
    validate_repo_path(relative_path)?;
    let root = worktree_root(worktree)?;
    let (parent, name) =
        fs_safety::open_parent_beneath(&root, relative_path).map_err(resolve_error)?;
    let name = Path::new(&name);
    // The destination is classified by name once, only to refuse a symlink
    // without opening it, and then opened; every decision that follows — its
    // mode, its ACL, its attributes and the bytes the conflict check hashes —
    // is taken from that one descriptor, so nothing can be swapped in behind
    // the name between the check and the save.
    let listed = fs_safety::metadata_beneath(&parent, name).map_err(resolve_error)?;
    if listed.file_type().is_symlink() {
        return Err(FileIoError::Io(
            "the destination is no longer a regular file".into(),
        ));
    }
    let mut destination = fs_safety::open_beneath(&parent, name).map_err(resolve_error)?;
    let metadata = fs_safety::metadata_of(&destination).map_err(io_error)?;
    if !metadata.is_file() {
        return Err(FileIoError::Io(
            "the destination is no longer a regular file".into(),
        ));
    }

    // A forced save compares nothing, so it reads nothing. An ordinary save
    // bounds the read the way `load_file` does rather than reading whatever is
    // there now: this worktree is shared with coding agents, so the
    // destination can have been replaced by a file far larger than the editor
    // would ever open. Reading one byte past the limit is enough to answer the
    // only question being asked, because a buffer can never have been loaded
    // from a file that long and the hashes therefore cannot match.
    if !overwrite {
        let disk =
            fs_safety::read_bounded(&mut destination, MAX_EDITABLE_FILE_BYTES).map_err(io_error)?;
        let disk_hash = blake3::hash(&disk);
        if disk_hash != expected_disk_hash {
            return Ok(SaveOutcome::Conflict { disk_hash });
        }
    }

    let durability = publish_replacement(
        &parent,
        name,
        &destination,
        text.as_bytes(),
        metadata.permissions(),
        before_publish,
        sync_parent,
    )?;
    Ok(SaveOutcome::Saved {
        content_hash: blake3::hash(text.as_bytes()),
        durability,
    })
}

/// Replaces the regular file at `path`, or the one a link there leads to, with
/// `text` as [`save_file`] does, if it is still at `version`. Answers whether
/// it was; another file, or none, is left as it is.
pub fn replace_version(
    path: &Path,
    version: fs_safety::FileRevision,
    text: &str,
) -> Result<bool, FileIoError> {
    let path = match fs::canonicalize(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        path => path.map_err(io_error)?,
    };
    let (Some(parent), Some(name)) = (path.parent(), path.file_name().map(Path::new)) else {
        return Err(FileIoError::Io("the path names no file".into()));
    };
    let _protection = crate::worktree_cleanup::protect(parent).map_err(io_error)?;
    let parent = worktree_root(parent)?;
    let current = || {
        fs_safety::metadata_beneath(&parent, name)
            .is_ok_and(|entry| fs_safety::FileRevision::from_metadata(&entry) == version)
    };
    if !current() {
        return Ok(false);
    }
    let Some(destination) =
        fs_safety::open_beneath_writable(&parent, name).map_err(resolve_error)?
    else {
        return Err(FileIoError::Io("the file is read-only".into()));
    };
    let metadata = fs_safety::metadata_of(&destination).map_err(io_error)?;
    if !metadata.is_file() {
        return Err(FileIoError::Io("the path names no regular file".into()));
    }
    let published = publish_replacement(
        &parent,
        name,
        &destination,
        text.as_bytes(),
        metadata.permissions(),
        || {
            current()
                .then_some(())
                .ok_or_else(|| io::Error::other("the file changed"))
        },
        fs_safety::sync_directory,
    );
    match published {
        Ok(durability) => {
            if let SaveDurability::Unconfirmed { error } = durability {
                tracing::warn!(path = %path.display(), %error, "the disk did not confirm a save");
            }
            Ok(true)
        }
        Err(_) if !current() => Ok(false),
        Err(error) => Err(error),
    }
}

/// Writes `bytes` into a temporary sibling that carries the destination's
/// ownership, permissions, access ACL and content attributes, then renames it over the
/// destination.
///
/// The replacement is a new inode, so every piece of metadata the old one
/// carried has to be reproduced deliberately — `st_mode` alone leaves an
/// ACL-bearing file readable by the wrong people and silently drops the user's
/// extended attributes.
fn publish_replacement(
    parent: &Root,
    name: &Path,
    destination: &File,
    bytes: &[u8],
    permissions: Permissions,
    before_publish: impl FnOnce() -> io::Result<()>,
    sync_parent: impl FnOnce(&Root) -> io::Result<()>,
) -> Result<SaveDurability, FileIoError> {
    let (mut temporary, temporary_name) =
        fs_safety::create_temporary_in(parent, 0o600).map_err(resolve_error)?;
    let result = (|| {
        // Establish access rules before any sensitive bytes exist: otherwise
        // the final chmod could briefly expose a mode-only view of an ACL.
        fs_safety::copy_ownership(destination, &temporary).map_err(io_error)?;
        fs_safety::copy_access_acl(destination, &temporary).map_err(io_error)?;
        temporary.write_all(bytes).map_err(io_error)?;
        // Set the mode after writing: writing can clear set-ID permission bits.
        temporary.set_permissions(permissions).map_err(io_error)?;
        // ...and reinstate the ACL after it, because the kernel rewrites the
        // ACL's mask from the mode.
        fs_safety::copy_access_acl(destination, &temporary).map_err(io_error)?;
        let lost = fs_safety::copy_extended_attributes(destination, &temporary);
        temporary.sync_all().map_err(io_error)?;
        before_publish().map_err(io_error)?;
        fs_safety::rename_within(parent, &temporary_name, name.as_os_str())
            .map_err(resolve_error)?;
        Ok(lost)
    })();
    let lost = match result {
        Ok(lost) => lost,
        Err(error) => {
            if let Err(cleanup_error) = fs_safety::unlink_within(parent, &temporary_name) {
                return Err(FileIoError::Io(format!(
                    "{error}; could not remove partial save: {cleanup_error}"
                )));
            }
            return Err(error);
        }
    };
    // The bytes are published. Losing an optional attribute is not worth
    // failing a save that already succeeded, but it must not be silent either.
    for attribute in lost {
        tracing::warn!(
            path = %parent.path().join(name).display(),
            %attribute,
            "saved file did not receive one of its extended attributes"
        );
    }
    // The rename has replaced the destination. From this point onward, an I/O
    // failure must be reported as a successful replacement with unconfirmed
    // durability; returning `Err` would falsely tell callers the old baseline
    // is still on disk.
    Ok(match sync_parent(parent) {
        Ok(()) => SaveDurability::Durable,
        Err(error) => SaveDurability::Unconfirmed {
            error: error.to_string(),
        },
    })
}

/// Moves a regular file to a new repository-relative name without replacing
/// any existing entry. Symlinks in either path are refused.
///
/// An error means publication did not succeed. Once the move succeeds, a
/// directory-sync failure is logged rather than reported as a failed move.
pub fn rename_file(worktree: &Path, source: &Path, destination: &Path) -> Result<(), FileIoError> {
    let _protection = crate::worktree_cleanup::protect(worktree).map_err(io_error)?;
    let root = file_operation_root(worktree, source, destination)?;
    let (source_parent, source_name) =
        fs_safety::open_parent_beneath(&root, source).map_err(resolve_error)?;
    let (destination_parent, destination_name) =
        fs_safety::open_parent_beneath(&root, destination).map_err(resolve_error)?;
    let source_file = regular_source(&source_parent, Path::new(&source_name))?;
    require_new_destination(&destination_parent, Path::new(&destination_name))?;
    source_file.sync_all().map_err(io_error)?;
    fs_safety::rename_new_between(
        &source_parent,
        &source_name,
        &destination_parent,
        &destination_name,
    )
    .map_err(resolve_error)?;
    sync_published_directory(&destination_parent);
    if source.parent() != destination.parent() {
        sync_published_directory(&source_parent);
    }
    Ok(())
}

/// Streams a regular file into a temporary sibling, preserves its permissions
/// and access ACL, syncs the bytes, then atomically publishes the copy without
/// replacing any entry. The source is never modified. Symlinks are refused.
///
/// As with `rename_file`, errors precede publication; directory-sync failures
/// after publication are logged because the new file already exists.
pub fn copy_file(worktree: &Path, source: &Path, destination: &Path) -> Result<(), FileIoError> {
    let _protection = crate::worktree_cleanup::protect(worktree).map_err(io_error)?;
    copy_file_before_publish(worktree, source, destination, || Ok(()))
}

/// Moves a folder and everything in it to a new repository-relative name
/// without replacing any existing entry. A symlink in either path, or as the
/// source itself, is refused, and a folder can't be moved inside itself.
///
/// Errors and durability are reported as by [`rename_file`].
pub fn rename_directory(
    worktree: &Path,
    source: &Path,
    destination: &Path,
) -> Result<(), FileIoError> {
    let _protection = crate::worktree_cleanup::protect(worktree).map_err(io_error)?;
    let root = file_operation_root(worktree, source, destination)?;
    if destination.starts_with(source) {
        return Err(FileIoError::Io(
            "a folder can't be moved inside itself".into(),
        ));
    }
    let (source_parent, source_name) =
        fs_safety::open_parent_beneath(&root, source).map_err(resolve_error)?;
    let (destination_parent, destination_name) =
        fs_safety::open_parent_beneath(&root, destination).map_err(resolve_error)?;
    let kind = fs_safety::metadata_beneath(&source_parent, Path::new(&source_name))
        .map_err(resolve_error)?
        .file_type();
    if !kind.is_dir() {
        return Err(FileIoError::Io("the source is not a folder".into()));
    }
    require_new_destination(&destination_parent, Path::new(&destination_name))?;
    fs_safety::rename_new_between(
        &source_parent,
        &source_name,
        &destination_parent,
        &destination_name,
    )
    .map_err(resolve_error)?;
    sync_published_directory(&destination_parent);
    if source.parent() != destination.parent() {
        sync_published_directory(&source_parent);
    }
    Ok(())
}

/// Creates an empty regular file at a new repository-relative path, and any
/// folders above it that don't exist yet, never replacing an existing entry
/// or following a symlink.
pub fn create_file(worktree: &Path, path: &Path) -> Result<(), FileIoError> {
    let _protection = crate::worktree_cleanup::protect(worktree).map_err(io_error)?;
    validate_repo_path(path)?;
    let root = worktree_root(worktree)?;
    let parent = create_parents(&root, path)?;
    let name = path.file_name().expect("a validated path has a final name");
    let raw = std::ffi::CString::new(name.as_encoded_bytes())
        .map_err(|_| FileIoError::InvalidRepositoryPath)?;
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let file = crate::descriptor::openat(parent.descriptor(), &raw, flags, 0o666)
        .map(File::from)
        .map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                FileIoError::Io("the destination already exists".into())
            } else {
                io_error(error)
            }
        })?;
    file.sync_all().map_err(io_error)?;
    sync_published_directory(&parent);
    Ok(())
}

/// Creates a folder at a new repository-relative path, and any folders above
/// it that don't exist yet, never following a symlink. An entry already at
/// `path` is refused.
pub fn create_directory(worktree: &Path, path: &Path) -> Result<(), FileIoError> {
    let _protection = crate::worktree_cleanup::protect(worktree).map_err(io_error)?;
    validate_repo_path(path)?;
    let root = worktree_root(worktree)?;
    let parent = create_parents(&root, path)?;
    let name = path.file_name().expect("a validated path has a final name");
    let raw = std::ffi::CString::new(name.as_encoded_bytes())
        .map_err(|_| FileIoError::InvalidRepositoryPath)?;
    // SAFETY: the name and the retained parent descriptor outlive mkdirat,
    // which never follows a symbolic link in its final component.
    if unsafe { libc::mkdirat(parent.descriptor(), raw.as_ptr(), 0o777) } < 0 {
        let error = io::Error::last_os_error();
        return Err(if error.kind() == io::ErrorKind::AlreadyExists {
            FileIoError::Io("the destination already exists".into())
        } else {
            io_error(error)
        });
    }
    sync_published_directory(&parent);
    Ok(())
}

/// The folder a new entry at `path` goes in, created with the folders above
/// it where they are missing.
fn create_parents(root: &Root, path: &Path) -> Result<Root, FileIoError> {
    let parent = path.parent().unwrap_or(Path::new(""));
    fs_safety::create_directories_beneath(root, parent, 0o777).map_err(resolve_error)
}

/// Moves a file or a folder beneath the worktree to the desktop's trash,
/// where it can be restored from: through the trash portal on Linux, and through
/// Foundation's `NSFileManager` on macOS. A symlink is refused rather than
/// handed over, since the portal trashes whatever a descriptor leads to,
/// which for a link is its target.
///
/// An error means nothing was trashed, including where the desktop offers no
/// trash, which a caller can follow with [`delete_entry`] once asked.
pub async fn trash_entry(worktree: &Path, path: &Path) -> Result<(), FileIoError> {
    let protection = crate::worktree_cleanup::protect(worktree).map_err(io_error)?;
    let entry = TrashEntry::find(worktree, path)?;
    entry.trash(protection).await
}

/// A regular file or a folder to trash, as its name in the folder held open
/// showed it without being followed.
struct TrashEntry {
    parent: Root,
    name: std::ffi::OsString,
    listed: fs::Metadata,
}

impl TrashEntry {
    fn find(worktree: &Path, path: &Path) -> Result<Self, FileIoError> {
        validate_repo_path(path)?;
        let root = worktree_root(worktree)?;
        let (parent, name) = fs_safety::open_parent_beneath(&root, path).map_err(resolve_error)?;
        let listed =
            fs_safety::metadata_beneath(&parent, Path::new(&name)).map_err(resolve_error)?;
        if !(listed.is_file() || listed.is_dir()) {
            return Err(FileIoError::Io(
                "only regular files and folders can be moved to the trash".into(),
            ));
        }
        Ok(Self {
            parent,
            name,
            listed,
        })
    }

    /// Refuses `found` unless it is the entry that was listed.
    fn check(&self, found: &fs::Metadata) -> Result<(), FileIoError> {
        use std::os::unix::fs::MetadataExt;
        if (found.dev(), found.ino()) == (self.listed.dev(), self.listed.ino()) {
            Ok(())
        } else {
            Err(FileIoError::Io(
                "the entry changed while it was being trashed".into(),
            ))
        }
    }

    #[cfg(target_os = "linux")]
    async fn trash(
        self,
        _protection: Option<crate::worktree_cleanup::Protection>,
    ) -> Result<(), FileIoError> {
        let entry = self.descriptor()?;
        let trash = ashpd::desktop::trash::TrashProxy::new()
            .await
            .map_err(|error| FileIoError::Io(format!("the desktop offers no trash ({error})")))?;
        trash
            .trash_file(&entry)
            .await
            .map_err(|error| FileIoError::Io(format!("the desktop couldn't trash it ({error})")))
    }

    /// The portal refuses a descriptor opened without following links, so the
    /// entry is opened plainly and then checked to be the one listed: a link
    /// put in its place since would describe another inode.
    #[cfg(target_os = "linux")]
    fn descriptor(&self) -> Result<std::os::fd::OwnedFd, FileIoError> {
        let raw = std::ffi::CString::new(self.name.as_encoded_bytes())
            .map_err(|_| FileIoError::InvalidRepositoryPath)?;
        let flags = libc::O_PATH | libc::O_CLOEXEC;
        let opened = crate::descriptor::openat(self.parent.descriptor(), &raw, flags, 0)
            .map(File::from)
            .map_err(io_error)?;
        self.check(&fs_safety::metadata_of(&opened).map_err(io_error)?)?;
        Ok(opened.into())
    }

    /// The file manager moves the entry in this call, across volumes too, so
    /// it runs off the caller's thread and keeps the worktree protected until
    /// it is done, even when the caller stops waiting.
    #[cfg(target_os = "macos")]
    async fn trash(
        self,
        protection: Option<crate::worktree_cleanup::Protection>,
    ) -> Result<(), FileIoError> {
        tokio::task::spawn_blocking(move || {
            let _protection = protection;
            self.trash_by_name()
        })
        .await
        .map_err(|error| FileIoError::Io(error.to_string()))?
    }

    /// The file manager takes only a path. It is the held folder's current
    /// one with the entry's name: asking the system for the entry's own path
    /// could answer with another hard link of the file.
    #[cfg(target_os = "macos")]
    fn trash_by_name(&self) -> Result<(), FileIoError> {
        use objc2_foundation::{NSFileManager, NSURL};

        let path = fs_safety::descriptor_path(self.parent.descriptor())
            .map_err(io_error)?
            .join(&self.name);
        self.check(&fs::symlink_metadata(&path).map_err(io_error)?)?;
        objc2::rc::autoreleasepool(|_| {
            let url = NSURL::from_path(&path, self.listed.is_dir(), None)
                .ok_or(FileIoError::InvalidRepositoryPath)?;
            NSFileManager::defaultManager()
                .trashItemAtURL_resultingItemURL_error(&url, None)
                .map_err(|error| FileIoError::Io(error.to_string()))
        })
    }
}

/// How deep [`delete_entry`] follows folders before giving up, well short of
/// exhausting the stack.
const MAX_DELETE_DEPTH: usize = 256;

/// Removes a file, a symlink (as itself) or a folder and everything in it,
/// for good, beneath the worktree. Nothing is followed through a symlink,
/// and a folder holding another mounted filesystem is refused rather than
/// emptied. Removal stops at the first entry that can't be removed, leaving
/// what is left in place.
pub fn delete_entry(worktree: &Path, path: &Path) -> Result<(), FileIoError> {
    let _protection = crate::worktree_cleanup::protect(worktree).map_err(io_error)?;
    validate_repo_path(path)?;
    let root = worktree_root(worktree)?;
    let (parent, name) = fs_safety::open_parent_beneath(&root, path).map_err(resolve_error)?;
    // The mount the entry's folder is on, not the entry's own: a folder
    // that is itself a mount point is another filesystem, not one to empty.
    let mount = fs_safety::recovery_directory_stamp(&parent)
        .map_err(io_error)?
        .mount_id;
    remove_tree(&parent, &name, mount, 0)?;
    sync_published_directory(&parent);
    Ok(())
}

fn remove_tree(
    parent: &Root,
    name: &std::ffi::OsStr,
    mount: u64,
    depth: usize,
) -> Result<(), FileIoError> {
    let metadata = fs_safety::metadata_beneath(parent, Path::new(name)).map_err(resolve_error)?;
    if !metadata.is_dir() {
        return fs_safety::unlink_within(parent, name).map_err(resolve_error);
    }
    if depth == MAX_DELETE_DEPTH {
        return Err(FileIoError::Io(
            "the folder is nested too deeply to delete".into(),
        ));
    }
    let directory =
        fs_safety::open_directory_beneath(parent, Path::new(name)).map_err(resolve_error)?;
    // Checked on the folder opened, by mount rather than device, so a bind
    // mount of the same filesystem, or a mount made after the lookup, is
    // refused as well.
    if fs_safety::recovery_directory_stamp(&directory)
        .map_err(io_error)?
        .mount_id
        != mount
    {
        return Err(FileIoError::Io(
            "the folder holds another mounted filesystem".into(),
        ));
    }
    loop {
        let (names, _) =
            fs_safety::first_entries_within(&directory, 1024).map_err(resolve_error)?;
        if names.is_empty() {
            break;
        }
        for child in &names {
            remove_tree(&directory, child, mount, depth + 1)?;
        }
    }
    fs_safety::remove_directory_within(parent, name).map_err(resolve_error)
}

fn copy_file_before_publish(
    worktree: &Path,
    source: &Path,
    destination: &Path,
    before_publish: impl FnOnce() -> io::Result<()>,
) -> Result<(), FileIoError> {
    let root = file_operation_root(worktree, source, destination)?;
    let mut source_file = regular_source(&root, source)?;
    let permissions = source_file.metadata().map_err(io_error)?.permissions();
    let (parent, name) =
        fs_safety::open_parent_beneath(&root, destination).map_err(resolve_error)?;
    require_new_destination(&parent, Path::new(&name))?;
    let (mut temporary, temporary_name) =
        fs_safety::create_temporary_in(&parent, 0o600).map_err(resolve_error)?;
    let result = (|| {
        // Establish access rules before any sensitive bytes exist: otherwise
        // the final chmod could briefly expose a mode-only view of an ACL.
        fs_safety::copy_access_acl(&source_file, &temporary).map_err(io_error)?;
        io::copy(&mut source_file, &mut temporary).map_err(io_error)?;
        // Set the mode after writing: writing can clear set-ID permission bits.
        temporary.set_permissions(permissions).map_err(io_error)?;
        fs_safety::copy_access_acl(&source_file, &temporary).map_err(io_error)?;
        temporary.sync_all().map_err(io_error)?;
        before_publish().map_err(io_error)?;
        fs_safety::rename_new_within(&parent, &temporary_name, &name).map_err(resolve_error)
    })();
    if let Err(error) = result {
        if let Err(cleanup_error) = fs_safety::unlink_within(&parent, &temporary_name) {
            return Err(FileIoError::Io(format!(
                "{error}; could not remove partial copy: {cleanup_error}"
            )));
        }
        return Err(error);
    }
    sync_published_directory(&parent);
    Ok(())
}

fn file_operation_root(
    worktree: &Path,
    source: &Path,
    destination: &Path,
) -> Result<Root, FileIoError> {
    validate_repo_path(source)?;
    validate_repo_path(destination)?;
    if source == destination {
        return Err(FileIoError::Io(
            "source and destination must be different paths".into(),
        ));
    }
    worktree_root(worktree)
}

/// Opens the worktree as the root every repository-relative path is resolved
/// beneath.
///
/// The worktree path is the application's own — the one piece of input here
/// that repository contents cannot influence — so resolving it by name once is
/// exactly what makes everything below it fd-relative. It is canonicalized
/// first because a worktree may legitimately live behind a symbolic link,
/// which `Root::open` refuses for its final component.
fn worktree_root(worktree: &Path) -> Result<Root, FileIoError> {
    let root = fs::canonicalize(worktree)
        .map_err(|error| FileIoError::InvalidRepositoryRoot(error.to_string()))?;
    Root::open(&root).map_err(|error| FileIoError::InvalidRepositoryRoot(error.to_string()))
}

fn regular_source(root: &Root, source: &Path) -> Result<File, FileIoError> {
    let file = fs_safety::open_beneath(root, source).map_err(resolve_error)?;
    if !file.metadata().map_err(io_error)?.is_file() {
        return Err(FileIoError::Io("the source is not a regular file".into()));
    }
    Ok(file)
}

fn require_new_destination(parent: &Root, name: &Path) -> Result<(), FileIoError> {
    match fs_safety::metadata_beneath(parent, name) {
        Ok(_) => Err(FileIoError::Io("the destination already exists".into())),
        Err(error) if error.is_not_found() => Ok(()),
        Err(error) => Err(resolve_error(error)),
    }
}

fn sync_published_directory(parent: &Root) {
    if let Err(error) = fs_safety::sync_directory(parent) {
        tracing::warn!(
            path = %parent.path().display(),
            %error,
            "file operation succeeded but directory durability is unconfirmed"
        );
    }
}

fn resolve_error(error: ResolveError) -> FileIoError {
    match error {
        ResolveError::Escaped { .. } => FileIoError::OutsideWorktree,
        error if error.is_not_found() => FileIoError::Missing(error.to_string()),
        error => FileIoError::Io(error.to_string()),
    }
}

fn io_error(error: io::Error) -> FileIoError {
    FileIoError::Io(error.to_string())
}

#[cfg(test)]
mod tests;

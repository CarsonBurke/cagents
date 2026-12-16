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
    /// Fit the entire image inside the viewport (at most 100% for small images).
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
    /// A device window's read or save that the device refused or could not
    /// be asked, in words for the person who asked.
    #[error("{0}")]
    Device(String),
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
    tone: PdfTone,
    original: Option<std::sync::Arc<Root>>,
) -> Result<FileRead, FileIoError> {
    let root = match original {
        Some(root) => root,
        None => std::sync::Arc::new(open_read_root(worktree)?),
    };
    let read = validate_read_root_for_worktree(&root, worktree)
        .and_then(|()| load_file_at_original(&root, relative, tone))
        .and_then(|read| {
            validate_read_root_for_worktree(&root, worktree)?;
            Ok(read)
        });
    let (result, local_revision) = match read {
        Ok((loaded, revision)) => (Ok(loaded), revision),
        Err(error) => (Err(error), None),
    };
    let editorconfig = match &result {
        Ok(LoadedFile {
            source,
            content: FileContent::Editable { .. },
        }) => crate::editor_indent::read_editorconfig(&root, source),
        _ => crate::editor_indent::EditorConfig::default(),
    };
    Ok(FileRead {
        watch_revision: None,
        local_revision,
        editorconfig,
        worktree: worktree.to_owned(),
        origin: ReadOrigin::Local(root),
        result,
    })
}

pub(crate) fn load_file_at(
    root: &Root,
    relative_path: &Path,
    tone: PdfTone,
) -> Result<LoadedFile, FileIoError> {
    validate_read_root_named(root)?;
    load_file_at_original(root, relative_path, tone).map(|(loaded, _)| loaded)
}

fn load_file_at_original(
    root: &Root,
    relative_path: &Path,
    tone: PdfTone,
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
                load_regular_file(root, root.path(), &source, metadata, tone)?;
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
    tone: PdfTone,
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
        // Opening is always at the default zoom, because the reader has not
        // had a chance to ask for anything else yet.
        return Ok((
            match render_document_page(&path, 0, tone, PdfZoom::default()) {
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
    let ids: std::collections::HashMap<_, _> = xml
        .descendants()
        .filter_map(|node| node.attribute("id").map(|id| (id, node)))
        .collect();
    check_svg_expansion(
        xml.root_element(),
        &ids,
        0,
        &mut 4096,
        &mut (MAX_EDITABLE_FILE_BYTES as usize),
    )?;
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
        let href = node
            .attributes()
            .find(|attribute| attribute.name() == "href")
            .map(|attribute| attribute.value())
            .unwrap_or("");
        if let Some(id) = href.strip_prefix('#') {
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
        error => FileIoError::Io(error.to_string()),
    }
}

fn io_error(error: io::Error) -> FileIoError {
    FileIoError::Io(error.to_string())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "asserts POSIX ACL semantics, where the ACL mask is the group mode; Darwin ACLs leave the mode alone"
    )]
    fn editor_copy_preserves_access_acl_and_removes_unwanted_inheritance() {
        use crate::fs_safety::acl_fixture::{
            access_acl, restrictive_access_acl, set_default_acl, set_test_access_acl,
        };
        use std::{
            fs::{self, File},
            path::Path,
        };

        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("restricted"), b"private contents").unwrap();
        fs::write(directory.path().join("plain"), b"plain contents").unwrap();
        let restricted = File::open(directory.path().join("restricted")).unwrap();
        let acl = restrictive_access_acl();
        if !set_test_access_acl(&restricted, &acl) {
            return;
        }
        assert_eq!(
            restricted.metadata().unwrap().permissions().mode() & 0o777,
            0o640
        );
        fs::create_dir(directory.path().join("copies")).unwrap();
        let parent = File::open(directory.path().join("copies")).unwrap();
        set_default_acl(&parent, &acl);
        let plain = File::open(directory.path().join("plain")).unwrap();
        plain
            .set_permissions(fs::Permissions::from_mode(0o640))
            .unwrap();

        for name in ["restricted", "plain"] {
            super::copy_file(
                directory.path(),
                Path::new(name),
                &Path::new("copies").join(name),
            )
            .unwrap();
        }
        let restricted_copy = File::open(directory.path().join("copies/restricted")).unwrap();
        let plain_copy = File::open(directory.path().join("copies/plain")).unwrap();
        assert_eq!(access_acl(&restricted_copy), Some(acl));
        assert_eq!(access_acl(&plain_copy), None);
        assert_eq!(
            plain_copy.metadata().unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(
            fs::read(directory.path().join("restricted")).unwrap(),
            b"private contents"
        );
        assert_eq!(
            fs::read(directory.path().join("copies/restricted")).unwrap(),
            b"private contents"
        );
    }

    use tempfile::tempdir;

    use super::*;
    use std::io::Cursor;

    #[test]
    fn raster_file_load_preserves_pixels_without_creating_editable_text() {
        let root = tempdir().unwrap();
        let path = root.path().join("opaque.dat");
        let image = image::RgbaImage::from_pixel(2, 1, image::Rgba([31, 127, 220, 128]));
        image
            .save_with_format(&path, image::ImageFormat::Png)
            .unwrap();
        let original = fs::read(&path).unwrap();
        let FileContent::Image {
            width,
            height,
            has_transparency,
            tiles,
            ..
        } = content(root.path(), "opaque.dat")
        else {
            panic!("image magic must win over the filename extension");
        };
        assert_eq!((width, height), (2, 1));
        assert!(has_transparency);
        assert_eq!(tiles.len(), 1);
        assert_eq!(&*tiles[0].rgba, &[31, 127, 220, 128, 31, 127, 220, 128]);
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    #[test]
    fn image_headers_cannot_bypass_pixel_or_file_limits() {
        let root = tempdir().unwrap();
        let path = root.path().join("wide.png");
        image::RgbaImage::new(MAX_IMAGE_SIDE + 1, 1)
            .save_with_format(&path, image::ImageFormat::Png)
            .unwrap();
        let wide = content(root.path(), "wide.png");
        let FileContent::ReadOnly(ReadOnlyReason::Image(message)) = wide else {
            panic!("over-side PNG must be refused as an image, got {wide:?}");
        };
        assert!(
            message.contains(&MAX_IMAGE_SIDE.to_string()),
            "refusal should explain the dimension limit clearly: {message}"
        );
        let file = File::create(root.path().join("huge.png")).unwrap();
        file.set_len(MAX_EDITABLE_FILE_BYTES + 1).unwrap();
        assert!(matches!(
            content(root.path(), "huge.png"),
            FileContent::ReadOnly(ReadOnlyReason::Oversize { .. })
        ));
        // A name alone does not make text an image; see
        // `a_file_that_claims_to_be_an_image_but_does_not_decode`.
        fs::write(root.path().join("broken.png"), b"not a valid image").unwrap();
        assert_eq!(
            content(root.path(), "broken.png"),
            editable("not a valid image", false)
        );
    }

    /// Several signatures `image::guess_format` knows are printable ASCII,
    /// two of them only two bytes long, so they also begin ordinary prose.
    /// Content alone is not evidence of an image when it reads as text and
    /// the name does not say image.
    #[test]
    fn text_that_begins_like_an_image_signature_opens_as_text() {
        let root = tempdir().unwrap();
        for (name, text, markdown) in [
            ("ranking.md", "BM25 ranking beats TF-IDF here.\n", true),
            ("notes.txt", "P1: ship the fix\nP2: write tests\n", false),
            ("plan", "P3 is blocked on review\n", false),
            ("todo.txt", "P7 first, then P4\n", false),
            ("textures.txt", "DDS files hold GPU textures.\n", false),
            ("formats.txt", "qoif is the QOI magic.\n", false),
            ("farbfeld.txt", "farbfeld is a lossless format.\n", false),
            ("radiance.txt", "#?RADIANCE starts an HDR file.\n", false),
            ("history.txt", "GIF89a added animation.\n", false),
            // A plain-text bitmap is still text to a reader who did not name
            // it as an image, whether or not this build can decode it.
            ("sample.txt", "P1\n2 2\n0 1\n1 0\n", false),
        ] {
            fs::write(root.path().join(name), text).unwrap();
            assert_eq!(
                content(root.path(), name),
                editable(text, markdown),
                "{name} must open as editable text"
            );
        }
    }

    /// Text-first classification must not cost a real image that carries one
    /// of those printable signatures: its bytes are not text, so the content
    /// decides whatever the name says.
    #[test]
    fn a_real_image_with_a_printable_signature_still_renders() {
        let root = tempdir().unwrap();
        let image = image::RgbImage::from_fn(2, 1, |x, _| {
            if x == 0 {
                image::Rgb([200, 10, 30])
            } else {
                image::Rgb([5, 90, 250])
            }
        });
        let mut bmp = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut bmp), image::ImageFormat::Bmp)
            .unwrap();
        assert!(bmp.starts_with(b"BM"));
        for name in ["pixels.bmp", "pixels.dat", "pixels"] {
            fs::write(root.path().join(name), &bmp).unwrap();
            let FileContent::Image {
                width,
                height,
                tiles,
                ..
            } = content(root.path(), name)
            else {
                panic!("{name} must render as an image");
            };
            assert_eq!((width, height), (2, 1));
            assert_eq!(tiles.len(), 1);
            assert_eq!(&*tiles[0].rgba, &[200, 10, 30, 255, 5, 90, 250, 255]);
        }
    }

    /// A file whose name or signature says image but that does not decode
    /// opens as text when it is text, and otherwise says why it is not a
    /// usable image rather than calling it binary data.
    #[test]
    fn a_file_that_claims_to_be_an_image_but_does_not_decode() {
        let root = tempdir().unwrap();
        // Text named as an image: a Git LFS pointer, a saved error page, and
        // a printable signature under its own extension.
        for (name, text) in [
            (
                "logo.png",
                "version https://git-lfs.github.com/spec/v1\n\
                 oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\n\
                 size 12345\n",
            ),
            ("photo.jpg", "<!DOCTYPE html><title>404 Not Found</title>\n"),
            ("weak.bmp", "BM25 ranking\n"),
        ] {
            fs::write(root.path().join(name), text).unwrap();
            assert_eq!(
                content(root.path(), name),
                editable(text, false),
                "{name} must open as editable text"
            );
        }

        let mut png = Vec::new();
        image::RgbaImage::from_pixel(8, 8, image::Rgba([1, 2, 3, 4]))
            .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let truncated = &png[..png.len() / 2];
        let mut invalid = b"\x89PNG\r\n\x1a\n".to_vec();
        invalid.extend_from_slice(b"\xff\xfe no NUL here");
        let mut wide = Vec::new();
        image::RgbaImage::new(MAX_IMAGE_SIDE + 1, 1)
            .write_to(&mut Cursor::new(&mut wide), image::ImageFormat::Png)
            .unwrap();
        // Bytes that are not text, under any name, with a strong signature:
        // the signature is the evidence, so the decoder's reason is the
        // answer.
        for (name, bytes) in [
            ("screenshot", truncated),
            ("screenshot.png", truncated),
            ("screenshot.bin", truncated),
            ("payload", invalid.as_slice()),
            ("wide", wide.as_slice()),
        ] {
            fs::write(root.path().join(name), bytes).unwrap();
            let content = content(root.path(), name);
            assert!(
                matches!(content, FileContent::ReadOnly(ReadOnlyReason::Image(_))),
                "{name} must be refused as an image, not as {content:?}"
            );
        }
    }

    /// A weak signature counts only beside a name that says image, so a file
    /// in another encoding that happens to begin like one is refused for
    /// what its bytes are.
    #[test]
    fn a_weak_signature_without_an_image_name_is_not_evidence() {
        let root = tempdir().unwrap();
        for (name, bytes, reason) in [
            (
                "notes.txt",
                &b"BM25 r\xe9sum\xe9\n"[..],
                ReadOnlyReason::InvalidUtf8,
            ),
            (
                "plan",
                b"P3 caf\xe9 opens at nine\n",
                ReadOnlyReason::InvalidUtf8,
            ),
            (
                "blob",
                b"BM\0\0\x01\x02 not a bitmap",
                ReadOnlyReason::Binary,
            ),
            ("frames", b"P6\0\x01 not a pixmap", ReadOnlyReason::Binary),
        ] {
            fs::write(root.path().join(name), bytes).unwrap();
            assert_eq!(
                content(root.path(), name),
                FileContent::ReadOnly(reason),
                "{name}"
            );
        }
        // Named as an image, the same bytes get the decoder's reason.
        fs::write(root.path().join("notes.bmp"), b"BM25 r\xe9sum\xe9\n").unwrap();
        assert!(matches!(
            content(root.path(), "notes.bmp"),
            FileContent::ReadOnly(ReadOnlyReason::Image(_))
        ));
    }

    #[test]
    fn svg_styles_and_internal_references_render_with_straight_alpha() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="2">
            <style>.color { fill: #ff0000; fill-opacity: 0.5; }</style>
            <defs><rect id="square" class="color" width="2" height="2"/></defs>
            <use href="#square"/>
        </svg>"##;
        let FileContent::Image {
            width,
            height,
            has_transparency,
            tiles,
            ..
        } = decode_svg(svg).unwrap()
        else {
            panic!("safe vector SVG should render");
        };
        assert_eq!((width, height), (2, 2));
        assert!(has_transparency);
        assert_eq!(tiles.len(), 1);
        assert_eq!(&tiles[0].rgba[..4], &[255, 0, 0, 128]);
    }

    /// A PDF header and nothing else.
    ///
    /// What `load_file` does with a document is pick its size limit and hand
    /// its name to a helper process, so the bytes after the header never
    /// matter on this side. What a rendered page looks like is tested in
    /// `document_render` against the code the helper runs, because the lib
    /// test harness is not one of the binaries that answers the render flag:
    /// here, every document render fails, which is the other half of the
    /// contract and worth pinning too.
    fn document_header(padding: usize) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(padding + 11);
        // A comment is ignored by a PDF parser, so the padding changes the
        // file's size without making it a different document.
        bytes.extend_from_slice(b"%PDF-1.7\n%");
        bytes.extend(std::iter::repeat_n(b'p', padding));
        bytes.push(b'\n');
        bytes
    }

    #[test]
    fn a_pdf_header_decides_the_document_path_and_a_failed_render_is_never_text() {
        let root = tempdir().unwrap();
        // Deliberately not named `.pdf`: the header decides.
        fs::write(root.path().join("report"), document_header(0)).unwrap();
        assert!(
            matches!(
                content(root.path(), "report"),
                FileContent::ReadOnly(ReadOnlyReason::Document(_))
            ),
            "a document whose page cannot be produced is read-only for a document reason"
        );
        // The header decides in both directions: a text file that happens to
        // be named like a document stays editable.
        fs::write(root.path().join("notes.pdf"), "not a document at all\n").unwrap();
        assert!(matches!(
            content(root.path(), "notes.pdf"),
            FileContent::Editable { .. }
        ));
    }

    /// A real document is far larger than any text file worth editing, so the
    /// editable-text limit must not be what decides whether it opens, and a
    /// refusal has to carry which limit it applied: the two differ by a
    /// factor of twenty-four, and the reader is shown the sentence built from
    /// this.
    #[test]
    fn the_size_limit_and_the_refusal_both_follow_the_kind_of_file() {
        let root = tempdir().unwrap();
        fs::write(
            root.path().join("big.pdf"),
            document_header(MAX_EDITABLE_FILE_BYTES as usize + 1),
        )
        .unwrap();
        assert!(
            matches!(
                content(root.path(), "big.pdf"),
                FileContent::ReadOnly(ReadOnlyReason::Document(_))
            ),
            "a document must be held to the document limit, not the text limit"
        );
        let huge = File::create(root.path().join("huge.pdf")).unwrap();
        (&huge).write_all(b"%PDF-1.7\n").unwrap();
        huge.set_len(MAX_DOCUMENT_BYTES + 1).unwrap();
        assert!(matches!(
            content(root.path(), "huge.pdf"),
            FileContent::ReadOnly(ReadOnlyReason::Oversize {
                limit: MAX_DOCUMENT_BYTES,
                kind: OversizeKind::Document,
                ..
            })
        ));
        // A text file that size is still refused, because the larger bound
        // belongs to documents and images alone.
        fs::write(
            root.path().join("big.txt"),
            "x".repeat(MAX_EDITABLE_FILE_BYTES as usize + 1),
        )
        .unwrap();
        assert!(matches!(
            content(root.path(), "big.txt"),
            FileContent::ReadOnly(ReadOnlyReason::Oversize {
                limit: MAX_EDITABLE_FILE_BYTES,
                kind: OversizeKind::Editable,
                ..
            })
        ));
    }

    #[test]
    fn tall_full_page_screenshot_and_panoramas_decode_into_gpu_safe_tiles() {
        let root = tempdir().unwrap();

        // 1440 × 6000 full-page screenshot (vertical strip tiling: 1 × 3 tiles)
        let mut tall = image::RgbaImage::from_pixel(1440, 6000, image::Rgba([24, 32, 48, 255]));
        tall.put_pixel(10, 0, image::Rgba([255, 0, 0, 255]));
        tall.put_pixel(10, IMAGE_TILE_SIZE, image::Rgba([0, 255, 0, 255]));
        tall.put_pixel(10, IMAGE_TILE_SIZE * 2, image::Rgba([0, 0, 255, 255]));
        tall.save_with_format(root.path().join("index1440.png"), image::ImageFormat::Png)
            .unwrap();

        let FileContent::Image {
            width,
            height,
            file_bytes,
            has_transparency,
            tiles,
        } = content(root.path(), "index1440.png")
        else {
            panic!("tall 1440x6000 PNG must decode cleanly");
        };
        assert_eq!((width, height), (1440, 6000));
        assert!(file_bytes > 0);
        assert!(!has_transparency);
        assert_eq!(tiles.len(), 3);
        assert!(
            tiles
                .iter()
                .all(|t| t.width <= IMAGE_TILE_SIZE && t.height <= IMAGE_TILE_SIZE)
        );
        assert_eq!((tiles[0].x, tiles[0].y, tiles[0].height), (0, 0, 2048));
        assert_eq!((tiles[1].x, tiles[1].y, tiles[1].height), (0, 2048, 2048));
        assert_eq!((tiles[2].x, tiles[2].y, tiles[2].height), (0, 4096, 1904));
        // Verify exact pixels at the top of each tile boundary.
        assert_eq!(&tiles[0].rgba[10 * 4..10 * 4 + 4], &[255, 0, 0, 255]);
        assert_eq!(&tiles[1].rgba[10 * 4..10 * 4 + 4], &[0, 255, 0, 255]);
        assert_eq!(&tiles[2].rgba[10 * 4..10 * 4 + 4], &[0, 0, 255, 255]);
        assert_eq!(ImageZoom::default_for(width, height), ImageZoom::FitWidth);

        // Multi-column panorama/photo (4500 × 2500 -> 3 × 2 = 6 tiles)
        let mut wide = image::RgbaImage::from_pixel(4500, 2500, image::Rgba([10, 20, 30, 255]));
        wide.put_pixel(4499, 2499, image::Rgba([12, 34, 56, 255]));
        wide.save_with_format(root.path().join("panorama.png"), image::ImageFormat::Png)
            .unwrap();
        let FileContent::Image {
            width,
            height,
            tiles,
            ..
        } = content(root.path(), "panorama.png")
        else {
            panic!("4500x2500 PNG must decode cleanly");
        };
        assert_eq!((width, height), (4500, 2500));
        assert_eq!(tiles.len(), 6);
        assert!(
            tiles
                .iter()
                .all(|t| t.width <= IMAGE_TILE_SIZE && t.height <= IMAGE_TILE_SIZE)
        );
        let last = tiles.last().unwrap();
        assert_eq!(
            (last.x, last.y, last.width, last.height),
            (4096, 2048, 404, 452)
        );
        let last_px =
            ((last.height - 1) as usize * last.width as usize + (last.width - 1) as usize) * 4;
        assert_eq!(&last.rgba[last_px..last_px + 4], &[12, 34, 56, 255]);
        assert_eq!(ImageZoom::default_for(width, height), ImageZoom::Fit);
    }

    #[test]
    fn images_use_dedicated_file_size_limit_and_never_enter_text_buffers_over_8mib() {
        let root = tempdir().unwrap();

        // A valid PNG larger than MAX_EDITABLE_FILE_BYTES (padded with a
        // benign ancillary PNG chunk) loads cleanly under MAX_IMAGE_FILE_BYTES.
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(4, 4, image::Rgba([90, 120, 150, 255]))
            .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        // Insert a harmless PNG tEXt-like custom chunk (lowercase private
        // ancillary chunk `tESt`) right before IEND so the PNG exceeds 8 MiB.
        let iend_offset = png.len() - 12;
        let pad_len = (MAX_EDITABLE_FILE_BYTES as usize) + 1024;
        let mut big_png = Vec::with_capacity(png.len() + pad_len + 12);
        big_png.extend_from_slice(&png[..iend_offset]);
        big_png.extend_from_slice(&(pad_len as u32).to_be_bytes());
        big_png.extend_from_slice(b"tESt");
        big_png.extend(std::iter::repeat_n(b'a', pad_len));
        big_png.extend_from_slice(&0u32.to_be_bytes()); // ancillary chunk CRC ignored by decoder
        big_png.extend_from_slice(&png[iend_offset..]);
        assert!(big_png.len() as u64 > MAX_EDITABLE_FILE_BYTES);
        fs::write(root.path().join("photo.png"), &big_png).unwrap();
        let loaded = content(root.path(), "photo.png");
        assert!(
            matches!(
                loaded,
                FileContent::Image {
                    width: 4,
                    height: 4,
                    ..
                }
            ),
            "valid >8 MiB PNG must load under MAX_IMAGE_FILE_BYTES, got {loaded:?}"
        );

        // A PNG file exceeding MAX_IMAGE_FILE_BYTES is refused as OversizeKind::Image.
        let huge = File::create(root.path().join("massive.png")).unwrap();
        (&huge).write_all(b"\x89PNG\r\n\x1a\n").unwrap();
        huge.set_len(MAX_IMAGE_FILE_BYTES + 1).unwrap();
        assert!(matches!(
            content(root.path(), "massive.png"),
            FileContent::ReadOnly(ReadOnlyReason::Oversize {
                limit: MAX_IMAGE_FILE_BYTES,
                kind: OversizeKind::Image,
                ..
            })
        ));

        // A >8 MiB UTF-8 text file starting with a printable image signature
        // ("GIF89a") must never become an editable text buffer.
        let mut fake_gif = b"GIF89a".to_vec();
        fake_gif.extend(std::iter::repeat_n(
            b'x',
            MAX_EDITABLE_FILE_BYTES as usize + 64,
        ));
        fs::write(root.path().join("giant.txt"), &fake_gif).unwrap();
        assert!(
            !matches!(
                content(root.path(), "giant.txt"),
                FileContent::Editable { .. }
            ),
            ">8 MiB text starting with GIF89a must never open as Editable"
        );
    }

    #[test]
    fn raster_decode_applies_exif_orientation() {
        let root = tempdir().unwrap();
        let mut jpeg = Vec::new();
        image::write_buffer_with_format(
            &mut Cursor::new(&mut jpeg),
            &[
                255, 0, 0, 0, 0, 255, 0, 255, 0, 255, 255, 0, 0, 255, 255, 255, 0, 255,
            ],
            2,
            3,
            image::ExtendedColorType::Rgb8,
            image::ImageFormat::Jpeg,
        )
        .unwrap();
        // Orientation 6 = Rotate90 CW -> 2x3 image becomes 3x2 upright.
        let exif = *b"Exif\0\0II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
        let mut oriented = jpeg[..2].to_vec();
        oriented.extend_from_slice(&[0xff, 0xe1]);
        oriented.extend_from_slice(&((exif.len() + 2) as u16).to_be_bytes());
        oriented.extend_from_slice(&exif);
        oriented.extend_from_slice(&jpeg[2..]);
        fs::write(root.path().join("rotated.jpg"), &oriented).unwrap();

        let FileContent::Image { width, height, .. } = content(root.path(), "rotated.jpg") else {
            panic!("oriented JPEG must decode cleanly");
        };
        assert_eq!((width, height), (3, 2));
    }

    #[test]
    fn decompression_bombs_are_rejected_from_header_with_clear_message() {
        let root = tempdir().unwrap();
        // Craft a tiny PNG file whose IHDR claims 8192 × 8193 (67.1 MP > 64 MP).
        let mut bomb = Vec::new();
        image::RgbaImage::from_pixel(1, 1, image::Rgba([0, 0, 0, 255]))
            .write_to(&mut Cursor::new(&mut bomb), image::ImageFormat::Png)
            .unwrap();
        bomb[16..33].copy_from_slice(&[
            0, 0, 32, 0, 0, 0, 32, 1, 8, 6, 0, 0, 0, 0xb9, 0xf6, 0x19, 0xfc,
        ]);
        fs::write(root.path().join("bomb.png"), &bomb).unwrap();
        let loaded = content(root.path(), "bomb.png");
        let FileContent::ReadOnly(ReadOnlyReason::Image(message)) = loaded else {
            panic!("67 MP bomb must be rejected, got {loaded:?}");
        };
        assert!(
            message.contains("8192 × 8193") && message.contains("64 MP"),
            "unexpected bomb message: {message}"
        );
    }

    #[test]
    fn svg_rejects_resource_expansion_and_oversized_render_surfaces() {
        for svg in [
            r##"<svg xmlns="http://www.w3.org/2000/svg"><defs><g id="loop"><use href="#loop"/></g></defs><use href="#loop"/></svg>"##,
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="999999" height="999999"/>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><image href="file:///etc/passwd"/></svg>"#,
            r#"<!DOCTYPE svg [<!ENTITY x "expanded">]><svg xmlns="http://www.w3.org/2000/svg"><text>&x;</text></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><rect width="10" height="10" style="filter:blur(2px)"/></svg>"#,
        ] {
            assert!(
                decode_svg(svg.as_bytes()).is_err(),
                "unsafe SVG was accepted: {svg}"
            );
        }
    }

    #[test]
    fn classifies_unsafe_file_inputs_without_partial_text() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("binary.bin"), b"hello\0world").unwrap();
        fs::write(root.path().join("invalid.txt"), [0xff, 0xfe]).unwrap();
        symlink("binary.bin", root.path().join("link.txt")).unwrap();

        assert_eq!(
            load_file(root.path(), Path::new("binary.bin"), PdfTone::Original).unwrap(),
            loaded("binary.bin", FileContent::ReadOnly(ReadOnlyReason::Binary))
        );
        assert_eq!(
            load_file(root.path(), Path::new("invalid.txt"), PdfTone::Original).unwrap(),
            loaded(
                "invalid.txt",
                FileContent::ReadOnly(ReadOnlyReason::InvalidUtf8)
            )
        );
        // A link is classified by what it leads to, and the source names that.
        assert_eq!(
            load_file(root.path(), Path::new("link.txt"), PdfTone::Original).unwrap(),
            loaded("binary.bin", FileContent::ReadOnly(ReadOnlyReason::Binary))
        );
    }

    /// What the file at `path` presents as, for the tests that are about the
    /// bytes rather than where they came from.
    fn content(root: &Path, path: &str) -> FileContent {
        load_file(root, Path::new(path), PdfTone::Original)
            .unwrap()
            .content
    }

    fn loaded(source: &str, content: FileContent) -> LoadedFile {
        LoadedFile {
            source: PathBuf::from(source),
            content,
        }
    }

    #[test]
    fn extensionless_text_is_readable_and_readme_uses_markdown() {
        let root = tempfile::tempdir().unwrap();
        for (name, text, markdown) in [
            ("README", "# Heading\n", true),
            ("LICENSE", "# Literal\n", false),
            // A name that says nothing leaves it to the content.
            ("NOTES", "## Plan\n\n- **ship** it\n", true),
            ("notes.txt", "Text\n", false),
            ("flow.mmd", "flowchart LR; A-->B", false),
        ] {
            std::fs::write(root.path().join(name), text).unwrap();
            assert_eq!(
                load_file(root.path(), Path::new(name), PdfTone::Original)
                    .unwrap()
                    .content,
                editable(text, markdown)
            );
        }
        std::fs::write(root.path().join("binary"), b"a\0b").unwrap();
        assert_eq!(
            load_file(root.path(), Path::new("binary"), PdfTone::Original)
                .unwrap()
                .content,
            FileContent::ReadOnly(ReadOnlyReason::Binary)
        );
    }

    fn editable(text: &str, markdown: bool) -> FileContent {
        FileContent::Editable {
            text: text.to_owned(),
            content_hash: blake3::hash(text.as_bytes()),
            markdown,
        }
    }

    fn refused(link: &str, target: &str, refusal: LinkRefusal) -> LoadedFile {
        loaded(
            link,
            FileContent::ReadOnly(ReadOnlyReason::Symlink {
                target: PathBuf::from(target),
                refusal,
            }),
        )
    }

    #[test]
    fn a_link_inside_the_worktree_opens_its_target() {
        let root = tempdir().unwrap();
        fs::create_dir_all(root.path().join("docs/guide")).unwrap();
        fs::write(root.path().join("CLAUDE.md"), "# Guidance\n").unwrap();
        fs::write(root.path().join("docs/notes.txt"), "plain\n").unwrap();
        symlink("CLAUDE.md", root.path().join("AGENTS.md")).unwrap();
        symlink("../../CLAUDE.md", root.path().join("docs/guide/AGENTS.md")).unwrap();
        symlink("./notes.txt", root.path().join("docs/README")).unwrap();
        // A link names its target as the kernel resolves it: Darwin's
        // temporary directory sits under the `/var` symlink.
        symlink(
            root.path().canonicalize().unwrap().join("docs/notes.txt"),
            root.path().join("absolute"),
        )
        .unwrap();
        symlink("AGENTS.md", root.path().join("chain")).unwrap();
        symlink("docs/guide/../notes.txt", root.path().join("round-trip")).unwrap();
        image::RgbaImage::from_pixel(1, 1, image::Rgba([1, 2, 3, 4]))
            .save_with_format(root.path().join("docs/pixel.png"), image::ImageFormat::Png)
            .unwrap();
        symlink("docs/pixel.png", root.path().join("picture")).unwrap();

        let load = |path: &str| load_file(root.path(), Path::new(path), PdfTone::Original).unwrap();
        let guidance = loaded("CLAUDE.md", editable("# Guidance\n", true));
        assert_eq!(load("AGENTS.md"), guidance);
        // `..` inside the tree is unwound rather than refused.
        assert_eq!(
            load("round-trip"),
            loaded("docs/notes.txt", editable("plain\n", false))
        );
        assert!(
            matches!(
                load("picture"),
                LoadedFile { source, content: FileContent::Image { width: 1, height: 1, .. } }
                    if source == Path::new("docs/pixel.png")
            ),
            "a link to an image is the image, from the image's own path"
        );
        // `..` climbs out of the link's own directory, not out of the root.
        assert_eq!(load("docs/guide/AGENTS.md"), guidance);
        // Whether the buffer is Markdown is a fact about the bytes, so it is
        // decided by the target's name rather than the link's.
        assert_eq!(
            load("docs/README"),
            loaded("docs/notes.txt", editable("plain\n", false))
        );
        // An absolute target is fine as long as it starts at the root.
        assert_eq!(
            load("absolute"),
            loaded("docs/notes.txt", editable("plain\n", false))
        );
        assert_eq!(load("chain"), guidance);

        // Saving to the source the load named edits the target and leaves
        // the link a link; saving to the link's own name is refused, which
        // is why the runtime never does it.
        let loaded = load("AGENTS.md");
        let FileContent::Editable { content_hash, .. } = loaded.content else {
            unreachable!("asserted editable above");
        };
        assert!(matches!(
            save_file(
                root.path(),
                &loaded.source,
                "# Edited\n",
                content_hash,
                false
            )
            .unwrap(),
            SaveOutcome::Saved { .. }
        ));
        assert_eq!(
            fs::read_to_string(root.path().join("CLAUDE.md")).unwrap(),
            "# Edited\n"
        );
        assert_eq!(
            fs::read_link(root.path().join("AGENTS.md")).unwrap(),
            Path::new("CLAUDE.md")
        );
        assert!(save_file(root.path(), Path::new("AGENTS.md"), "x", content_hash, true).is_err());
        assert_eq!(
            fs::read_link(root.path().join("AGENTS.md")).unwrap(),
            Path::new("CLAUDE.md")
        );
    }

    #[test]
    fn a_link_that_cannot_be_followed_is_presented_with_the_reason() {
        let root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        fs::write(outside.path().join("secret"), "outside\n").unwrap();
        fs::create_dir(root.path().join("real")).unwrap();
        fs::write(root.path().join("real/file"), "inside\n").unwrap();
        symlink("../secret", root.path().join("climbs")).unwrap();
        symlink("real/../../secret", root.path().join("climbs-late")).unwrap();
        symlink(outside.path().join("secret"), root.path().join("absolute")).unwrap();
        symlink("real", root.path().join("linked-dir")).unwrap();
        symlink("linked-dir/file", root.path().join("through")).unwrap();
        symlink("missing", root.path().join("dangling")).unwrap();
        symlink("dangling", root.path().join("to-dangling")).unwrap();
        symlink("loop-b", root.path().join("loop-a")).unwrap();
        symlink("loop-a", root.path().join("loop-b")).unwrap();
        symlink(".", root.path().join("self-dir")).unwrap();
        symlink("real", root.path().join("directory")).unwrap();

        let load = |path: &str| load_file(root.path(), Path::new(path), PdfTone::Original).unwrap();
        for link in ["climbs", "climbs-late", "absolute"] {
            let target = fs::read_link(root.path().join(link)).unwrap();
            assert_eq!(
                load(link),
                refused(link, &target.to_string_lossy(), LinkRefusal::LeavesWorktree),
                "{link}"
            );
        }
        // A link through a linked directory is refused, not followed, because
        // resolution beneath the root never traverses one: the directory's
        // target was never checked.
        assert_eq!(
            load("through"),
            refused("through", "linked-dir/file", LinkRefusal::LeavesWorktree)
        );
        assert_eq!(
            load("dangling"),
            refused("dangling", "missing", LinkRefusal::Dangling)
        );
        // A chain is reported against the link that actually fails.
        assert_eq!(
            load("to-dangling"),
            refused("dangling", "missing", LinkRefusal::Dangling)
        );
        // The bound is even, so the loop is reported from where it started.
        assert_eq!(
            load("loop-a"),
            refused("loop-a", "loop-b", LinkRefusal::TooManyLinks)
        );
        assert_eq!(
            load("self-dir"),
            loaded(
                "self-dir",
                FileContent::ReadOnly(ReadOnlyReason::NotRegularFile)
            )
        );
        assert_eq!(
            load("directory"),
            loaded(
                "real",
                FileContent::ReadOnly(ReadOnlyReason::NotRegularFile)
            )
        );
        // Nothing outside the root was read on the way.
        assert_eq!(
            fs::read(outside.path().join("secret")).unwrap(),
            b"outside\n"
        );
    }

    #[test]
    fn ownership_transfer_refusal_preserves_destination_and_cleans_temporary() {
        use std::os::unix::fs::MetadataExt;
        // Only metadata is consulted; the installed executable is not read or changed.
        let foreign = File::open("/usr/bin/true")
            .or_else(|_| File::open("/bin/true"))
            .unwrap();
        let source = foreign.metadata().unwrap();
        let directory = tempdir().unwrap();
        let path = directory.path().join("destination");
        fs::write(&path, "before").unwrap();
        let before = fs::metadata(&path).unwrap();
        let parent = Root::open(directory.path()).unwrap();
        let result = publish_replacement(
            &parent,
            Path::new("destination"),
            &foreign,
            b"after",
            source.permissions(),
            || Ok(()),
            fs_safety::sync_directory,
        );
        match result {
            Err(error) => {
                assert!(error.to_string().contains("file ownership"), "{error}");
                assert_eq!(fs::read(&path).unwrap(), b"before");
                let after = fs::metadata(&path).unwrap();
                assert_eq!((after.uid(), after.gid()), (before.uid(), before.gid()));
            }
            Ok(_) => {
                // Privileged test runners may preserve a foreign owner; that is valid.
                let after = fs::metadata(&path).unwrap();
                assert_eq!((after.uid(), after.gid()), (source.uid(), source.gid()));
                assert_eq!(fs::read(&path).unwrap(), b"after");
            }
        }
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
        assert_eq!(
            (
                foreign.metadata().unwrap().uid(),
                foreign.metadata().unwrap().gid()
            ),
            (source.uid(), source.gid())
        );
    }

    #[test]
    fn atomic_save_preserves_shared_file_ownership_and_access_mode() {
        use std::os::unix::fs::MetadataExt;
        let root = tempdir().unwrap();
        let path = root.path().join("shared.txt");
        fs::write(&path, "before\n").unwrap();
        let file = File::open(&path).unwrap();
        let Some(group) = fs_safety::acl_fixture::shared_group(&file) else {
            return;
        };
        fs::set_permissions(&path, Permissions::from_mode(0o660)).unwrap();
        let before = file.metadata().unwrap();
        let outcome = save_file(
            root.path(),
            Path::new("shared.txt"),
            "after\n",
            blake3::hash(b"before\n"),
            false,
        )
        .unwrap();
        assert!(matches!(outcome, SaveOutcome::Saved { .. }));
        let after = fs::metadata(&path).unwrap();
        assert_eq!((after.uid(), after.gid()), (before.uid(), group));
        assert_eq!(after.mode() & 0o777, before.mode() & 0o777);
        assert_eq!(fs::read(&path).unwrap(), b"after\n");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn atomic_save_preserves_mode_and_detects_external_changes() {
        let root = tempdir().unwrap();
        let path = root.path().join("notes.md");
        fs::write(&path, "before\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let expected = blake3::hash(b"before\n");

        fs::write(&path, "external\n").unwrap();
        assert!(matches!(
            save_file(
                root.path(),
                Path::new("notes.md"),
                "mine\n",
                expected,
                false
            )
            .unwrap(),
            SaveOutcome::Conflict { .. }
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), "external\n");

        let outcome =
            save_file(root.path(), Path::new("notes.md"), "mine\n", expected, true).unwrap();
        assert!(matches!(
            outcome,
            SaveOutcome::Saved {
                durability: SaveDurability::Durable,
                ..
            }
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), "mine\n");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    #[test]
    fn failure_before_publication_leaves_destination_unchanged_and_removes_temporary() {
        let root = tempdir().unwrap();
        let path = root.path().join("notes.txt");
        fs::write(&path, "before\n").unwrap();
        let expected = blake3::hash(b"before\n");

        let result = save_file_with_hooks(
            root.path(),
            Path::new("notes.txt"),
            "after\n",
            expected,
            false,
            || Err(io::Error::other("injected failure before publication")),
            |_| panic!("parent sync must not run when publication was not attempted"),
        );

        assert!(matches!(
            result,
            Err(FileIoError::Io(error)) if error.contains("injected failure before publication")
        ));
        assert_eq!(fs::read_to_string(path).unwrap(), "before\n");
        assert_eq!(
            fs::read_dir(root.path()).unwrap().count(),
            1,
            "a failed save must not leave its temporary file behind"
        );
    }

    #[test]
    fn parent_sync_failure_reports_replaced_but_unconfirmed_destination() {
        let root = tempdir().unwrap();
        let path = root.path().join("notes.txt");
        fs::write(&path, "before\n").unwrap();
        let expected = blake3::hash(b"before\n");

        let result = save_file_with_hooks(
            root.path(),
            Path::new("notes.txt"),
            "after\n",
            expected,
            false,
            || Ok(()),
            |_| Err(io::Error::other("injected parent sync failure")),
        )
        .unwrap();

        assert!(matches!(
            result,
            SaveOutcome::Saved {
                content_hash,
                durability: SaveDurability::Unconfirmed { error },
            } if content_hash == blake3::hash(b"after\n")
                && error.contains("injected parent sync failure")
        ));
        assert_eq!(fs::read_to_string(path).unwrap(), "after\n");
    }

    #[test]
    fn save_preserves_set_id_bits_extended_attributes_and_reports_oversize_conflict() {
        let root = tempdir().unwrap();
        let path = root.path().join("notes.txt");
        fs::write(&path, "before\n").unwrap();
        // Group-executable plus set-group-ID: installing the mode before the
        // content would have the write clear `S_ISGID` again. The mode is read
        // back rather than assumed, because a kernel is allowed to refuse
        // `S_ISGID` to a process that is not in the file's group.
        fs::set_permissions(&path, Permissions::from_mode(0o2750)).unwrap();
        let installed = fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        // Darwin's xattr calls also take a resource-fork position and options.
        fn set_attribute(file: &File, name: &std::ffi::CStr, value: &[u8]) -> bool {
            let descriptor = std::os::fd::AsRawFd::as_raw_fd(file);
            // SAFETY: the descriptor is live and both the name and the value
            // outlive the call.
            #[cfg(target_os = "linux")]
            let result = unsafe {
                libc::fsetxattr(
                    descriptor,
                    name.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                )
            };
            // SAFETY: as above.
            #[cfg(target_os = "macos")]
            let result = unsafe {
                libc::fsetxattr(
                    descriptor,
                    name.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                    0,
                )
            };
            result == 0
        }
        fn get_attribute(file: &File, name: &std::ffi::CStr, value: &mut [u8]) -> isize {
            let descriptor = std::os::fd::AsRawFd::as_raw_fd(file);
            // SAFETY: the descriptor is live, and the buffer length is passed
            // exactly.
            #[cfg(target_os = "linux")]
            let read = unsafe {
                libc::fgetxattr(
                    descriptor,
                    name.as_ptr(),
                    value.as_mut_ptr().cast(),
                    value.len(),
                )
            };
            // SAFETY: as above.
            #[cfg(target_os = "macos")]
            let read = unsafe {
                libc::fgetxattr(
                    descriptor,
                    name.as_ptr(),
                    value.as_mut_ptr().cast(),
                    value.len(),
                    0,
                    0,
                )
            };
            read
        }
        let attribute = c"user.cagents.test";
        let file = File::open(&path).unwrap();
        let supported = set_attribute(&file, attribute, b"kept");
        drop(file);

        let outcome = save_file(
            root.path(),
            Path::new("notes.txt"),
            "after\n",
            blake3::hash(b"before\n"),
            false,
        )
        .unwrap();
        assert!(matches!(outcome, SaveOutcome::Saved { .. }));
        assert_eq!(fs::read_to_string(&path).unwrap(), "after\n");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
            installed,
            "a save must not drop the destination's set-ID bits"
        );
        if supported {
            let file = File::open(&path).unwrap();
            let mut value = [0_u8; 8];
            let read = get_attribute(&file, attribute, &mut value);
            assert_eq!(read, 4, "a save must carry the user's attributes across");
            assert_eq!(&value[..4], b"kept");
        }

        // A destination replaced by a file past the editable limit can never be
        // the baseline a buffer was loaded from, so it conflicts rather than
        // being read whole.
        let huge = File::options().write(true).open(&path).unwrap();
        huge.set_len(MAX_EDITABLE_FILE_BYTES + 1).unwrap();
        drop(huge);
        assert!(matches!(
            save_file(
                root.path(),
                Path::new("notes.txt"),
                "mine\n",
                blake3::hash(b"after\n"),
                false,
            )
            .unwrap(),
            SaveOutcome::Conflict { .. }
        ));
    }

    #[test]
    fn file_operations_preserve_binary_contents_and_permissions_across_directories() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("copies")).unwrap();
        fs::create_dir(root.path().join("renamed")).unwrap();
        let contents = [0, 255, 1, 128].repeat(65_536);
        fs::write(root.path().join("source.bin"), &contents).unwrap();
        fs::set_permissions(
            root.path().join("source.bin"),
            Permissions::from_mode(0o751),
        )
        .unwrap();

        copy_file(
            root.path(),
            Path::new("source.bin"),
            Path::new("copies/file.bin"),
        )
        .unwrap();
        assert_eq!(fs::read(root.path().join("source.bin")).unwrap(), contents);
        assert_eq!(
            fs::read(root.path().join("copies/file.bin")).unwrap(),
            contents
        );
        rename_file(
            root.path(),
            Path::new("source.bin"),
            Path::new("renamed/file.bin"),
        )
        .unwrap();
        assert!(!root.path().join("source.bin").exists());
        for path in ["copies/file.bin", "renamed/file.bin"] {
            assert_eq!(fs::read(root.path().join(path)).unwrap(), contents);
            assert_eq!(
                fs::metadata(root.path().join(path))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o7777,
                0o751
            );
        }
        fs::write(root.path().join("copies/file.bin"), b"independent").unwrap();
        assert_eq!(
            fs::read(root.path().join("renamed/file.bin")).unwrap(),
            contents
        );
    }

    type FileOperation = fn(&Path, &Path, &Path) -> Result<(), FileIoError>;
    const FILE_OPERATIONS: [FileOperation; 2] = [rename_file, copy_file];

    #[test]
    fn file_operations_never_replace_existing_entries() {
        for operation in FILE_OPERATIONS {
            let root = tempdir().unwrap();
            fs::write(root.path().join("source"), b"source").unwrap();
            fs::write(root.path().join("existing"), b"original destination").unwrap();
            symlink("absent", root.path().join("dangling")).unwrap();
            symlink("existing", root.path().join("link")).unwrap();
            fs::create_dir(root.path().join("directory")).unwrap();
            for destination in ["existing", "dangling", "link", "directory", "source"] {
                assert!(
                    operation(root.path(), Path::new("source"), Path::new(destination)).is_err()
                );
                assert_eq!(fs::read(root.path().join("source")).unwrap(), b"source");
                assert_eq!(
                    fs::read(root.path().join("existing")).unwrap(),
                    b"original destination"
                );
            }
            assert_eq!(
                fs::read_link(root.path().join("dangling")).unwrap(),
                Path::new("absent")
            );
            assert_eq!(
                fs::read_link(root.path().join("link")).unwrap(),
                Path::new("existing")
            );
            assert!(root.path().join("directory").is_dir());
            assert_eq!(fs::read_dir(root.path()).unwrap().count(), 5);
        }
    }

    #[test]
    fn file_operations_reject_traversal_and_symlink_boundaries() {
        for operation in FILE_OPERATIONS {
            let root = tempdir().unwrap();
            let outside = tempdir().unwrap();
            fs::write(root.path().join("source"), b"inside").unwrap();
            fs::write(outside.path().join("source"), b"outside").unwrap();
            fs::create_dir(root.path().join("real")).unwrap();
            symlink(outside.path(), root.path().join("escape")).unwrap();
            symlink("real", root.path().join("internal")).unwrap();
            symlink("source", root.path().join("source-link")).unwrap();
            for path in ["../source", "/source"] {
                assert_eq!(
                    operation(root.path(), Path::new(path), Path::new("destination")),
                    Err(FileIoError::InvalidRepositoryPath)
                );
                assert_eq!(
                    operation(root.path(), Path::new("source"), Path::new(path)),
                    Err(FileIoError::InvalidRepositoryPath)
                );
            }
            for source in ["source-link", "escape/source"] {
                assert_eq!(
                    operation(root.path(), Path::new(source), Path::new("destination")),
                    Err(FileIoError::OutsideWorktree)
                );
            }
            for destination in ["escape/destination", "internal/destination"] {
                assert_eq!(
                    operation(root.path(), Path::new("source"), Path::new(destination)),
                    Err(FileIoError::OutsideWorktree)
                );
            }
            assert_eq!(fs::read(root.path().join("source")).unwrap(), b"inside");
            assert_eq!(fs::read(outside.path().join("source")).unwrap(), b"outside");
            assert!(!outside.path().join("destination").exists());
            assert!(!root.path().join("destination").exists());
            assert!(!root.path().join("real/destination").exists());
        }
    }

    #[test]
    fn file_operations_fail_without_creating_parents_or_moving_non_files() {
        for operation in FILE_OPERATIONS {
            let root = tempdir().unwrap();
            fs::write(root.path().join("source"), b"untouched").unwrap();
            fs::create_dir(root.path().join("directory")).unwrap();
            for (source, destination) in [
                ("missing", "destination"),
                ("directory", "destination"),
                ("source", "missing/destination"),
            ] {
                assert!(operation(root.path(), Path::new(source), Path::new(destination)).is_err());
            }
            assert_eq!(fs::read(root.path().join("source")).unwrap(), b"untouched");
            assert!(root.path().join("directory").is_dir());
            assert!(!root.path().join("missing").exists());
            assert!(!root.path().join("destination").exists());
            assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
        }
    }

    #[test]
    fn copy_collision_at_publication_preserves_both_files_and_removes_temporary() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("source"), b"source").unwrap();
        let result = copy_file_before_publish(
            root.path(),
            Path::new("source"),
            Path::new("destination"),
            || fs::write(root.path().join("destination"), b"concurrent creation"),
        );
        assert!(result.is_err());
        assert_eq!(fs::read(root.path().join("source")).unwrap(), b"source");
        assert_eq!(
            fs::read(root.path().join("destination")).unwrap(),
            b"concurrent creation"
        );
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
    }

    #[test]
    fn copy_failure_after_streaming_removes_partial_output() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("source"), b"source").unwrap();
        let result = copy_file_before_publish(
            root.path(),
            Path::new("source"),
            Path::new("destination"),
            || Err(io::Error::other("injected publication failure")),
        );
        assert!(matches!(result, Err(FileIoError::Io(error)) if error.contains("injected")));
        assert_eq!(fs::read(root.path().join("source")).unwrap(), b"source");
        assert!(!root.path().join("destination").exists());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn rename_publication_is_no_replace_between_pinned_parents() {
        let root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        fs::create_dir(root.path().join("destination")).unwrap();
        fs::write(root.path().join("source"), b"source").unwrap();
        fs::write(root.path().join("destination/file"), b"existing").unwrap();
        let source_parent = Root::open(root.path()).unwrap();
        let destination_parent = Root::open(&root.path().join("destination")).unwrap();
        fs::rename(root.path().join("destination"), root.path().join("pinned")).unwrap();
        symlink(outside.path(), root.path().join("destination")).unwrap();

        assert!(
            fs_safety::rename_new_between(
                &source_parent,
                std::ffi::OsStr::new("source"),
                &destination_parent,
                std::ffi::OsStr::new("file"),
            )
            .is_err()
        );
        assert_eq!(fs::read(root.path().join("source")).unwrap(), b"source");
        assert_eq!(
            fs::read(root.path().join("pinned/file")).unwrap(),
            b"existing"
        );
        assert!(!outside.path().join("file").exists());
    }

    #[test]
    fn copy_publication_cannot_follow_a_replaced_parent_symlink() {
        let root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        fs::write(root.path().join("source"), b"source").unwrap();
        fs::create_dir(root.path().join("destination")).unwrap();
        copy_file_before_publish(
            root.path(),
            Path::new("source"),
            Path::new("destination/file"),
            || {
                fs::rename(root.path().join("destination"), root.path().join("pinned"))?;
                symlink(outside.path(), root.path().join("destination"))
            },
        )
        .unwrap();
        assert_eq!(fs::read(root.path().join("source")).unwrap(), b"source");
        assert_eq!(
            fs::read(root.path().join("pinned/file")).unwrap(),
            b"source"
        );
        assert!(!outside.path().join("file").exists());
        assert_eq!(fs::read_dir(root.path().join("pinned")).unwrap().count(), 1);
    }

    #[test]
    fn rejects_traversal() {
        let root = tempdir().unwrap();
        assert_eq!(
            load_file(root.path(), Path::new("../outside"), PdfTone::Original),
            Err(FileIoError::InvalidRepositoryPath)
        );
    }

    #[test]
    fn svg_preview_reuses_cached_fontdb_until_font_version_changes() {
        let first = svg_fontdb();
        let second = svg_fontdb();
        assert!(std::sync::Arc::ptr_eq(&first, &second));

        // Verify decode_svg works cleanly on repeated renders using the cache.
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="8" height="8" fill="red"/></svg>"#;
        let rendered_a = decode_svg(svg).expect("first svg render");
        let rendered_b = decode_svg(svg).expect("second svg render");
        assert_eq!(rendered_a, rendered_b);

        // Verify the cache invalidates when the font version advances and
        // never regresses to an older version.
        let cache = std::sync::Mutex::new(None);
        let mut loads = 0usize;
        let a = cached_svg_fontdb(&cache, 1u32, || {
            loads += 1;
            resvg::usvg::fontdb::Database::new()
        });
        let b = cached_svg_fontdb(&cache, 1u32, || {
            loads += 1;
            resvg::usvg::fontdb::Database::new()
        });
        assert!(std::sync::Arc::ptr_eq(&a, &b));
        assert_eq!(loads, 1);

        let c = cached_svg_fontdb(&cache, 2u32, || {
            loads += 1;
            resvg::usvg::fontdb::Database::new()
        });
        assert!(!std::sync::Arc::ptr_eq(&a, &c));
        assert_eq!(loads, 2);

        let d = cached_svg_fontdb(&cache, 1u32, || {
            loads += 1;
            resvg::usvg::fontdb::Database::new()
        });
        assert!(std::sync::Arc::ptr_eq(&c, &d));
        assert_eq!(loads, 2);
    }
}

//! A file an agent is given by its path rather than its contents.
//!
//! Whatever a provider's transport doesn't take inline, whether for its type
//! or its size, goes in the prompt as its absolute path, the way a person in
//! a terminal points an agent at a file, and the agent opens it with its own
//! tools. Every driver words that sentence the same way, so reading the
//! conversation back turns it into the attachment it was rather than prose
//! the reader never typed.
use crate::chat::quotation::ATTACHED_FILE as PREFIX;
use crate::chat::{ImageReference, Item, ItemContent, Role};
use std::io::{BufRead, Read, Seek};
use std::path::{Path, PathBuf};

/// `path`, made absolute against `cwd`, the agent's working directory.
pub(super) fn absolute(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_owned()
    } else {
        cwd.join(path)
    }
}

/// The MIME type of the image `bytes` hold, when their header reads as a
/// PNG, JPEG, GIF or WebP image of at most `max_side` pixels each way. A
/// provider is sent inline only an image it can take: a damaged one, or one
/// misnamed as an image, would fail the request, and every one after it
/// that carries the conversation, so it goes by its path instead.
pub(super) fn image_type(bytes: &[u8], max_side: u32) -> Option<&'static str> {
    header_type(std::io::Cursor::new(bytes), max_side)
}

/// The MIME type implied by a file extension that providers accept inline as
/// an image (`png`, `jpg`, `jpeg`, `gif`, `webp`, case-insensitive).
pub(super) fn image_extension_mime(extension: &str) -> Option<&'static str> {
    match extension.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// What the inline images of one message to an agent may come to, encoded, so
/// that the frame it goes in, bounded by the runtime at 32 MiB, has room for
/// the rest. Those past it go by path.
pub(super) const MAX_INLINE_IMAGES: usize = 28 * 1024 * 1024;

/// The largest file whose base64 fits in `room` bytes.
pub(super) fn encodes_within(room: usize) -> u64 {
    (room / 4 * 3) as u64
}

/// Reads an image file at `path` for inline transmission when its size is at
/// most `max_bytes` and its decoded header is a valid PNG, JPEG, GIF, or WebP
/// within `max_side` pixels per side.
///
/// Returns `Ok(None)` when the file exceeds `max_bytes` (including if it grows
/// while reading) or its header cannot be validated, so callers can fall back
/// to sending the file by path rather than failing the prompt.
pub(super) fn read_inline_image(
    path: &Path,
    max_bytes: u64,
    max_side: u32,
) -> Result<Option<(&'static str, Vec<u8>)>, std::io::Error> {
    let file = std::fs::File::open(path)?;
    if file.metadata()?.len() > max_bytes {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= max_bytes)
        .then(|| image_type(&bytes, max_side).map(|mime| (mime, bytes)))
        .flatten())
}

/// [`image_type`] for the file at `path`, reading only its header.
pub(super) fn image_file_type(path: &Path, max_side: u32) -> Option<&'static str> {
    header_type(
        std::io::BufReader::new(std::fs::File::open(path).ok()?),
        max_side,
    )
}

fn header_type(reader: impl BufRead + Seek, max_side: u32) -> Option<&'static str> {
    let reader = image::ImageReader::new(reader).with_guessed_format().ok()?;
    let mime = match reader.format()? {
        image::ImageFormat::Png => "image/png",
        image::ImageFormat::Jpeg => "image/jpeg",
        image::ImageFormat::Gif => "image/gif",
        image::ImageFormat::WebP => "image/webp",
        _ => return None,
    };
    let (width, height) = reader.into_dimensions().ok()?;
    (width > 0 && height > 0 && width <= max_side && height <= max_side).then_some(mime)
}

/// The sentence that hands the agent `path`, which must be absolute text.
pub(super) fn caption(path: &Path) -> Result<String, String> {
    let text = path
        .to_str()
        .ok_or_else(|| format!("Cannot attach {}: its path is not text", path.display()))?;
    if !path.is_absolute() {
        return Err(format!("Cannot attach {text}: its path is not absolute"));
    }
    let quoted = serde_json::to_string(text).map_err(|error| error.to_string())?;
    Ok(format!("{PREFIX}{quoted}"))
}

/// The path `text` hands the agent, when the whole of `text` is that
/// sentence.
pub(super) fn path(text: &str) -> Option<String> {
    let path: String = serde_json::from_str(text.strip_prefix(PREFIX)?).ok()?;
    path.starts_with('/').then_some(path)
}

/// [`caption`] for a stored image that goes by its path, after the
/// `[Image N]` label the message names it by, so the agent can tell which
/// numbered image the path is. For a provider whose prompt is one string.
pub(super) fn labeled_caption(
    reference: Option<&ImageReference>,
    path: &Path,
) -> Result<String, String> {
    let caption = caption(path)?;
    match reference {
        Some(reference) => Ok(format!(
            "{} {caption}",
            super::image_references::caption(reference)?
        )),
        None => Ok(caption),
    }
}

/// A file a one-string prompt ends by naming: its path, and the label it
/// went by when it was a stored image.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Trailing {
    pub label: Option<String>,
    pub path: String,
}

/// The file one line of a one-string prompt names, as
/// [`labeled_caption`] writes it.
fn trailing(line: &str) -> Option<Trailing> {
    if let Some(path) = path(line) {
        return Some(Trailing { label: None, path });
    }
    let end = line.strip_prefix("[Image ")?.find("] ")? + "[Image ".len() + 1;
    super::image_references::label_number(&line[..end])?;
    let path = path(&line[end + 1..])?;
    Some(Trailing {
        label: Some(line[..end].to_owned()),
        path,
    })
}

/// `text` without the sentences it ends with, one per line, and the files
/// they hand the agent, in order. For a provider whose prompt is one string.
pub(super) fn split_trailing(text: &str) -> (&str, Vec<Trailing>) {
    let mut rest = text;
    let mut files = Vec::new();
    loop {
        let (head, last) = rest.rsplit_once('\n').unwrap_or(("", rest));
        match trailing(last) {
            Some(found) if !rest.is_empty() => {
                files.push(found);
                rest = head;
            }
            _ => break,
        }
    }
    files.reverse();
    (rest, files)
}

/// What the transcript shows for a file handed over by `path`: the file
/// itself, by name, rather than the sentence that names it. A stored image
/// keeps the `reference` it goes by.
pub(super) fn item(id: String, path: String, reference: Option<ImageReference>) -> Item {
    let description = reference.as_ref().map_or_else(
        || {
            Path::new(&path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        },
        ImageReference::label,
    );
    Item {
        started_at: None,
        id,
        role: Role::User,
        content: ItemContent::Image {
            path,
            description,
            reference,
            steered: false,
        },
        at: None,
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    #[test]
    fn a_caption_reads_back_as_its_exact_path() {
        let path = Path::new("/home/u/Downloads/10Gmail121226B (2) (1).xlsx");
        let caption = caption(path).unwrap();
        assert_eq!(
            caption,
            "Attached file (read this exact path): \"/home/u/Downloads/10Gmail121226B (2) (1).xlsx\""
        );
        assert_eq!(super::path(&caption).as_deref(), path.to_str());
        // Beneath a message, it is known not to be its words.
        assert!(crate::chat::captions::names_files(&caption));
        // A quote or newline in a name can't end the sentence early.
        let odd = Path::new("/tmp/a \"b\"\nc.bin");
        assert_eq!(super::path(&caption_of(odd)).as_deref(), odd.to_str());
        assert!(super::caption(Path::new("relative.xlsx")).is_err());
        // Prose that merely mentions the words is no attachment.
        assert_eq!(
            super::path("Attached file (read this exact path): see above"),
            None
        );
        assert_eq!(super::path("Look at \"/etc/passwd\""), None);
    }

    fn caption_of(path: &Path) -> String {
        caption(path).unwrap()
    }

    /// A 1×1 PNG.
    pub(in crate::chat::protocol) const PIXEL: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8,
        0xcf, 0xc0, 0xf0, 0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    #[test]
    fn only_an_image_whose_header_reads_goes_inline() {
        assert_eq!(image_type(PIXEL, 8000), Some("image/png"));
        assert_eq!(image_type(PIXEL, 0), None, "larger than the provider takes");
        // Just the signature, or bytes that are no image at all.
        assert_eq!(image_type(b"\x89PNG\r\n\x1a\n", 8000), None);
        assert_eq!(image_type(b"PK\x03\x04", 8000), None);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("misnamed.png");
        std::fs::write(&path, b"not an image").unwrap();
        assert_eq!(image_file_type(&path, 8000), None);
        std::fs::write(&path, PIXEL).unwrap();
        assert_eq!(image_file_type(&path, 8000), Some("image/png"));
        assert_eq!(
            image_file_type(&directory.path().join("missing.png"), 8000),
            None
        );

        assert_eq!(image_extension_mime("PNG"), Some("image/png"));
        assert_eq!(image_extension_mime("jpeg"), Some("image/jpeg"));
        assert_eq!(image_extension_mime("gif"), Some("image/gif"));
        assert_eq!(image_extension_mime("WebP"), Some("image/webp"));
        assert_eq!(image_extension_mime("txt"), None);

        assert_eq!(
            read_inline_image(&path, PIXEL.len() as u64, u32::MAX).unwrap(),
            Some(("image/png", PIXEL.to_vec()))
        );
        assert_eq!(
            read_inline_image(&path, (PIXEL.len() - 1) as u64, u32::MAX).unwrap(),
            None
        );
        let corrupt = directory.path().join("corrupt.png");
        std::fs::write(&corrupt, b"not png bytes").unwrap();
        assert_eq!(read_inline_image(&corrupt, 1024, u32::MAX).unwrap(), None);
        assert!(read_inline_image(&directory.path().join("missing.png"), 1024, u32::MAX).is_err());
    }

    #[test]
    fn trailing_captions_split_from_the_message_in_order() {
        let file = |path: &str| Trailing {
            label: None,
            path: path.into(),
        };
        let a = caption_of(Path::new("/w/a.xlsx"));
        let b = caption_of(Path::new("/w/b.zip"));
        let text = format!("Summarize these\n{a}\n{b}");
        assert_eq!(
            split_trailing(&text),
            ("Summarize these", vec![file("/w/a.xlsx"), file("/w/b.zip")])
        );
        assert_eq!(split_trailing(&a), ("", vec![file("/w/a.xlsx")]));
        // A stored image keeps the label it went by.
        let labeled = format!("Compare [Image 3]\n[Image 3] {a}");
        assert_eq!(
            split_trailing(&labeled),
            (
                "Compare [Image 3]",
                vec![Trailing {
                    label: Some("[Image 3]".into()),
                    path: "/w/a.xlsx".into(),
                }]
            )
        );
        // A caption in the middle of the message is what the reader wrote.
        let middle = format!("{a}\nthen this");
        assert_eq!(split_trailing(&middle), (middle.as_str(), vec![]));
        assert_eq!(split_trailing("plain"), ("plain", vec![]));
        assert_eq!(split_trailing(&format!("[Image] {a}")).1, vec![]);
        assert_eq!(split_trailing(&format!("[Image 07] {a}")).1, vec![]);
    }
}

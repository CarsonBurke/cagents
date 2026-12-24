//! The pictures a conversation shows: which an item names, where each lies on
//! this computer, and how large it is before the phone asks for its bytes.
//!
//! The phone names a picture by its item and an ID made here, never by a
//! path. Only an agent's own text and the image items its tools returned name
//! files; what the person wrote could name any file through a phone that may
//! only read. An agent can be led to name a file too, by a page it read, so
//! only a phone that may start work, which could have an agent read any file
//! out, is shown the files; another opens the images the computer stored, as
//! before. A picture on the web is never fetched, here or by the phone:
//! that would tell its host about the conversation. One committed to the
//! conversation's own repository, such as a pull request's, is read from
//! there.

use std::{
    collections::HashMap,
    io::Read as _,
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
};

use cagents::{
    chat,
    chat_pictures::{self, CommittedPicture, Unread},
    device_service::{FileStamp, MAX_DEVICE_IMAGE_BYTES},
    digest::hex,
    document_link::{self, DocumentLink},
    markdown_syntax::TRANSCRIPT_OPTIONS,
};
use cagents_mobile_api as api;
use pulldown_cmark::{Event, Parser, Tag};
use sha2::{Digest, Sha256};

/// The most pictures one item shows; a longer list is a page of links.
const MAX_PICTURES: usize = 32;
/// The most of a file read to find its size: a photo's comes after its
/// embedded thumbnail and colour profile.
const HEADER_BYTES: u64 = 512 * 1024;
/// How much is read at first, which holds most pictures' size.
const FIRST_BYTES: u64 = 16 * 1024;
/// How long after its text a file may be written and still be what the text
/// showed.
const SETTLE_MS: u64 = 2_000;

/// Where a picture's bytes come from.
#[derive(Debug, PartialEq, Eq)]
pub enum Source<'a> {
    /// The computer's image store, which checks its receipt.
    Stored(&'a chat::ImageReference),
    File(PathBuf),
    /// The repository the conversation is in, if it holds the commit.
    Committed(CommittedPicture),
}

/// The picture of `item` that a phone names, or the one an image item is; a
/// file only for a phone that may see `files`.
pub fn find<'a>(
    item: &'a chat::Item,
    picture: Option<&str>,
    directory: &Path,
    files: bool,
) -> Option<Source<'a>> {
    let source = named(item, picture, directory)?;
    (files || matches!(source, Source::Stored(_))).then_some(source)
}

fn named<'a>(item: &'a chat::Item, picture: Option<&str>, directory: &Path) -> Option<Source<'a>> {
    match &item.content {
        chat::ItemContent::Image {
            path, reference, ..
        } => picture
            .is_none_or(|picture| picture == id(""))
            .then(|| match reference {
                Some(reference) => Some(Source::Stored(reference)),
                None => shown_file(item, path, directory).map(Source::File),
            })
            .flatten(),
        _ => {
            let picture = picture?;
            let address = addresses(item)
                .into_iter()
                .find(|address| id(address) == picture)?;
            match chat_pictures::committed(&address) {
                Some(picture) => Some(Source::Committed(picture)),
                None => located(&address, directory).map(Source::File),
            }
        }
    }
}

/// The file an image item without a receipt is, when an agent's tool named
/// it: relative to the conversation's folder, as the tool saw it.
fn shown_file(item: &chat::Item, path: &str, directory: &Path) -> Option<PathBuf> {
    let path = directory.join(path);
    (item.role != chat::Role::User && path.is_absolute()).then_some(path)
}

fn id(address: &str) -> String {
    let digest = Sha256::digest(address.as_bytes());
    hex(&digest[..8])
}

/// The addresses of the images an agent's text names, in order, each once.
fn addresses(item: &chat::Item) -> Vec<String> {
    let chat::ItemContent::Text {
        text,
        thinking: false,
        ..
    } = &item.content
    else {
        return Vec::new();
    };
    if item.role != chat::Role::Assistant || !text.contains("![") {
        return Vec::new();
    }
    let mut addresses: Vec<String> = Vec::new();
    for event in Parser::new_ext(text, TRANSCRIPT_OPTIONS) {
        if let Event::Start(Tag::Image { dest_url, .. }) = event
            && !addresses.iter().any(|held| **held == *dest_url)
        {
            addresses.push(dest_url.into_string());
            if addresses.len() == MAX_PICTURES {
                break;
            }
        }
    }
    addresses
}

/// The file an image address in a conversation's text names, as the desktop
/// finds it: relative to the conversation's folder and percent-decoded. A
/// web address, or one of another scheme, names none.
fn located(address: &str, directory: &Path) -> Option<PathBuf> {
    // The folder's own name for the text, which a relative address lies beside.
    let base = if directory.is_absolute() {
        directory.join(".chat")
    } else if Path::new(address).is_absolute() || address.starts_with("file:") {
        PathBuf::from("/.chat")
    } else {
        return None;
    };
    match document_link::resolve(&base, address) {
        Ok(DocumentLink::Local { path, .. }) if path != base => Some(path),
        _ => None,
    }
}

/// What is known of the files a conversation shows, so that text still
/// arriving doesn't read them again.
#[derive(Debug)]
pub struct Known {
    /// Whether the phone may see the files.
    files: bool,
    headers: HashMap<PathBuf, (FileStamp, Header)>,
    /// Each committed picture by its address, which always names the same
    /// one; none where the repository doesn't hold it.
    committed: HashMap<String, Option<api::Picture>>,
}

impl Known {
    pub fn new(files: bool) -> Self {
        Self {
            files,
            headers: HashMap::new(),
            committed: HashMap::new(),
        }
    }

    /// The pictures `item` shows, as the phone is told of them: none, nor
    /// whether a file exists, to one that may not see the files.
    pub fn of(&mut self, item: &chat::Item, directory: &Path) -> Vec<api::Picture> {
        // A commit the repository lacked may have been fetched since.
        self.committed.retain(|_, picture| picture.is_some());
        self.with(item, directory, &[])
    }

    /// Like [`Self::of`], but looks only for the files `held` doesn't tell
    /// of, so that text still arriving doesn't ask the disk for all of them
    /// with every word.
    pub fn with(
        &mut self,
        item: &chat::Item,
        directory: &Path,
        held: &[api::Picture],
    ) -> Vec<api::Picture> {
        if !self.files {
            return Vec::new();
        }
        if let chat::ItemContent::Image {
            path, reference, ..
        } = &item.content
        {
            return self.own(item, path, reference.is_some(), directory);
        }
        addresses(item)
            .into_iter()
            .filter_map(|address| {
                if let Some(held) = held.iter().find(|held| held.address == address) {
                    return Some(held.clone());
                }
                if let Some(picture) = chat_pictures::committed(&address) {
                    return self.committed(address, &picture, directory);
                }
                let path = located(&address, directory)?;
                let (mut picture, modified) = self.picture(&path);
                picture.id = id(&address);
                picture.address = address;
                picture.changed = picture.unavailable.is_none()
                    && item
                        .at
                        .zip(modified)
                        .is_some_and(|(shown, written)| written > shown + SETTLE_MS);
                Some(picture)
            })
            .collect()
    }

    /// The picture `address` names in the repository `directory` is in. One
    /// it doesn't hold is none, and stays a link.
    fn committed(
        &mut self,
        address: String,
        picture: &CommittedPicture,
        directory: &Path,
    ) -> Option<api::Picture> {
        if let Some(known) = self.committed.get(&address) {
            return known.clone();
        }
        let shown = match picture.read(directory, api::MAX_DOWNLOAD_IMAGE_BYTES) {
            Ok(bytes) => Some(match header(&bytes) {
                Header::Size(width, height) => api::Picture {
                    width,
                    height,
                    ..Default::default()
                },
                Header::Unfinished => api::Picture::default(),
                Header::Other => unavailable(NOT_A_PICTURE),
            }),
            Err(Unread::TooLarge) => Some(unavailable(TOO_LARGE)),
            Err(Unread::Absent) => None,
        }
        .map(|shown| api::Picture {
            id: id(&address),
            version: id(&address),
            address: address.clone(),
            ..shown
        });
        self.committed.insert(address, shown.clone());
        shown
    }

    /// The picture an image item is. An attached file that is no picture has
    /// none, and stays the row it is.
    fn own(
        &mut self,
        item: &chat::Item,
        path: &str,
        stored: bool,
        directory: &Path,
    ) -> Vec<api::Picture> {
        let file = if stored {
            Some(PathBuf::from(path)).filter(|path| path.is_absolute())
        } else {
            match shown_file(item, path, directory) {
                Some(path) if named_as_picture(&path) => Some(path),
                _ => return Vec::new(),
            }
        };
        let mut picture = file.map(|file| self.picture(&file).0).unwrap_or_default();
        picture.id = id("");
        if stored {
            // Its receipt, not this path, decides whether it can be read.
            picture.unavailable = None;
        }
        vec![picture]
    }

    /// The file at `path` and when it was written, in Unix milliseconds.
    fn picture(&mut self, path: &Path) -> (api::Picture, Option<u64>) {
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) => {
                self.headers.remove(path);
                return (
                    unavailable(if error.kind() == std::io::ErrorKind::NotFound {
                        "This picture isn’t on the computer."
                    } else {
                        "The computer can’t open this picture."
                    }),
                    None,
                );
            }
        };
        if !metadata.is_file() {
            return (unavailable(NOT_A_PICTURE), None);
        }
        let stamp = FileStamp::of(&metadata);
        let header = match self.headers.get(path) {
            Some((held, header)) if *held == stamp => *header,
            _ => {
                let Ok(header) = read_header(path) else {
                    return (unavailable("The computer can’t open this picture."), None);
                };
                self.headers.insert(path.to_path_buf(), (stamp, header));
                header
            }
        };
        let (width, height) = match header {
            Header::Size(width, height) => (width, height),
            Header::Unfinished => (0, 0),
            Header::Other => return (unavailable(NOT_A_PICTURE), None),
        };
        if stamp.len > MAX_DEVICE_IMAGE_BYTES as u64 {
            return (unavailable(TOO_LARGE), None);
        }
        let modified = stamp.modified.unwrap_or_default();
        (
            api::Picture {
                width,
                height,
                version: format!("{:x}-{:x}", modified.as_nanos(), stamp.len),
                ..Default::default()
            },
            stamp
                .modified
                .and_then(|modified| u64::try_from(modified.as_millis()).ok()),
        )
    }
}

const TOO_LARGE: &str = "This picture is too large to show here.";
const NOT_A_PICTURE: &str = "This file isn’t a picture the phone can show.";

fn unavailable(why: &str) -> api::Picture {
    api::Picture {
        unavailable: Some(why.into()),
        ..Default::default()
    }
}

fn named_as_picture(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ["png", "jpg", "jpeg", "gif", "webp"]
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
}

/// What the start of a file says it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Header {
    /// A picture this many pixels wide and high, as it shows.
    Size(u32, u32),
    /// A picture whose size lies further on.
    Unfinished,
    /// Not a picture the phone draws.
    Other,
}

/// Whether `bytes` are a picture the phone draws, whatever named them.
pub fn is_picture(bytes: &[u8]) -> bool {
    header(bytes) != Header::Other
}

fn read_header(path: &Path) -> std::io::Result<Header> {
    // Never waits for a writer, should the file have become a FIFO.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Ok(Header::Other);
    }
    let mut start = Vec::new();
    (&file).take(FIRST_BYTES).read_to_end(&mut start)?;
    let first = header(&start);
    if first != Header::Unfinished {
        return Ok(first);
    }
    (&file)
        .take(HEADER_BYTES - FIRST_BYTES)
        .read_to_end(&mut start)?;
    Ok(header(&start))
}

fn header(bytes: &[u8]) -> Header {
    let size = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        be32(bytes, 16).zip(be32(bytes, 20))
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        le16(bytes, 6).zip(le16(bytes, 8))
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        webp(bytes)
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        return jpeg(bytes);
    } else {
        None
    };
    match size {
        Some((width, height)) if width > 0 && height > 0 => Header::Size(width, height),
        _ => Header::Other,
    }
}

fn webp(bytes: &[u8]) -> Option<(u32, u32)> {
    match bytes.get(12..16)? {
        b"VP8 " if bytes.get(23..26)? == b"\x9d\x01\x2a" => {
            Some((le16(bytes, 26)? & 0x3fff, le16(bytes, 28)? & 0x3fff))
        }
        b"VP8L" if *bytes.get(20)? == 0x2f => {
            let bits = le16(bytes, 21)? | (le16(bytes, 23)? << 16);
            Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
        }
        b"VP8X" => {
            let edge =
                |at: usize| Some((le16(bytes, at)? | (u32::from(*bytes.get(at + 2)?) << 16)) + 1);
            Some((edge(24)?, edge(27)?))
        }
        _ => None,
    }
}

/// Follows a JPEG's segments to its frame, minding the turn its camera noted.
fn jpeg(bytes: &[u8]) -> Header {
    let mut at = 2;
    let mut sideways = false;
    loop {
        match bytes.get(at) {
            None => return Header::Unfinished,
            Some(0xff) => {}
            Some(_) => return Header::Other,
        }
        let Some(&marker) = bytes.get(at + 1) else {
            return Header::Unfinished;
        };
        match marker {
            // Fill before a marker.
            0xff => {
                at += 1;
                continue;
            }
            // Markers that carry nothing.
            0x01 | 0xd0..=0xd8 => {
                at += 2;
                continue;
            }
            // The picture's data or end, with no frame before it.
            0xd9 | 0xda => return Header::Other,
            _ => {}
        }
        let Some(length) = be16(bytes, at + 2) else {
            return Header::Unfinished;
        };
        if length < 2 {
            return Header::Other;
        }
        let next = at + 2 + length as usize;
        match marker {
            0xc0..=0xcf if !matches!(marker, 0xc4 | 0xc8 | 0xcc) => {
                return match (be16(bytes, at + 7), be16(bytes, at + 5)) {
                    (Some(0), _) | (_, Some(0)) => Header::Other,
                    (Some(width), Some(height)) if sideways => Header::Size(height, width),
                    (Some(width), Some(height)) => Header::Size(width, height),
                    _ => Header::Unfinished,
                };
            }
            0xe1 => {
                let segment = bytes.get(at + 4..next.min(bytes.len())).unwrap_or_default();
                sideways |= exif_sideways(segment).unwrap_or(false);
            }
            _ => {}
        }
        at = next;
    }
}

/// Whether Exif data says the picture shows on its side.
fn exif_sideways(segment: &[u8]) -> Option<bool> {
    let tiff = segment.strip_prefix(b"Exif\0\0")?;
    let little = match tiff.get(..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let short = |at| {
        if little {
            le16(tiff, at)
        } else {
            be16(tiff, at)
        }
    };
    let directory = if little {
        le16(tiff, 4)? | (le16(tiff, 6)? << 16)
    } else {
        be32(tiff, 4)?
    } as usize;
    if directory > tiff.len() {
        return None;
    }
    (0..short(directory)? as usize)
        .map(|entry| directory + 2 + entry * 12)
        .take_while(|entry| *entry < tiff.len())
        .find(|entry| short(*entry) == Some(0x0112))
        .and_then(|entry| short(entry + 8))
        .map(|orientation| (5..=8).contains(&orientation))
}

fn be16(bytes: &[u8], at: usize) -> Option<u32> {
    let bytes = bytes.get(at..at + 2)?;
    Some((u32::from(bytes[0]) << 8) | u32::from(bytes[1]))
}

fn le16(bytes: &[u8], at: usize) -> Option<u32> {
    let bytes = bytes.get(at..at + 2)?;
    Some((u32::from(bytes[1]) << 8) | u32::from(bytes[0]))
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    Some((be16(bytes, at)? << 16) | be16(bytes, at + 2)?)
}

#[cfg(test)]
#[path = "pictures_tests.rs"]
mod tests;

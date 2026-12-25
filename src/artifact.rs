//! Pages an agent shows in its conversation: `cagents artifact show
//! FILE.html` hands the daemon the page, which keeps a copy of it under this
//! instance's data directory and names it by an ID of its own. The
//! conversation draws the command as a card that opens that copy.
//!
//! A page is an agent's output, so it is untrusted. Nothing here runs or
//! renders it: the daemon stores its bytes unchanged and bounded, the CLI
//! reads only its `<title>`, and the application opens the copy in a browser
//! that runs in a process of its own.
//!
//! Each copy is `ID.html` beside a record, `ID.json`, in one private
//! directory. A record only gains fields with defaults, so a later snapshot
//! (`ID.png`) or a live view served by ID reads the copies kept before it.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// The largest page kept. A client request carries at most one MiB of bytes;
/// a report with its charts' script inline fits well within it.
pub const MAX_PAGE_BYTES: u64 = 1024 * 1024;
/// The most characters of a title kept, cut at a character.
pub const MAX_TITLE_CHARS: usize = 120;
/// The directory, under the instance's data directory, that holds the copies.
pub const STORE_DIRECTORY: &str = "artifacts";
/// What a stored page's name ends with, after its ID.
pub const PAGE_EXTENSION: &str = "html";

/// The file name extensions `artifact show` takes as a page.
pub const PAGE_EXTENSIONS: &[&str] = &["html", "htm", "xhtml"];

/// A page the daemon kept, as `artifact show` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shown {
    pub id: Uuid,
    pub title: String,
    /// The kept copy, on the computer whose daemon kept it.
    pub path: PathBuf,
    pub bytes: u64,
}

/// What a page is, as its record keeps it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Html,
    /// A kind a newer cagents kept, read by an older one.
    #[serde(other)]
    Unknown,
}

/// The record kept beside a page. Later fields must default, so the records
/// kept before them still read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub version: u32,
    pub id: Uuid,
    pub kind: Kind,
    pub title: String,
    /// The conversation it was shown in: a session's terminal ID.
    pub session: Uuid,
    /// The name of the file the agent gave, for reading, not opening.
    pub source: String,
    pub bytes: u64,
    pub sha256: String,
    pub created_ms: u64,
}

impl Record {
    /// Whether this is the record of the page `shown` names. A card reads
    /// its size back from a label, which rounds it.
    pub fn describes(&self, shown: &Shown) -> bool {
        self.id == shown.id
            && self.title == shown.title
            && (self.bytes == shown.bytes
                || read_size_label(&size_label(self.bytes)) == Some(shown.bytes))
    }
}

/// This instance's page directory.
pub fn store_directory() -> Option<PathBuf> {
    crate::instance::project_dirs().map(|dirs| dirs.data_dir().join(STORE_DIRECTORY))
}

/// The name of the copy kept for `id`.
pub fn page_name(id: Uuid) -> String {
    format!("{}.{PAGE_EXTENSION}", id.as_hyphenated())
}

/// Whether `path` has the shape of the copy a daemon keeps for `id`: that
/// name, in a directory of the store's name. Another computer's data
/// directory isn't known here, so this is what its reported path is held to.
pub fn is_page_path(path: &Path, id: Uuid) -> bool {
    path.is_absolute()
        && path
            .file_name()
            .is_some_and(|name| name == page_name(id).as_str())
        && path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == STORE_DIRECTORY)
}

/// Whether `name` ends in an extension a page has.
pub fn is_page_name(name: &Path) -> bool {
    name.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            PAGE_EXTENSIONS
                .iter()
                .any(|page| extension.eq_ignore_ascii_case(page))
        })
}

/// `title` as one line of at most [`MAX_TITLE_CHARS`] characters: control
/// characters and runs of white space become one space.
pub fn clean_title(title: &str) -> String {
    let words = title
        .split(|character: char| character.is_whitespace() || character.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    match words.char_indices().nth(MAX_TITLE_CHARS) {
        Some((end, _)) => {
            let cut = &words[..words[..end].char_indices().last().map_or(0, |(at, _)| at)];
            format!("{}…", cut.trim_end())
        }
        None => words,
    }
}

/// The text of a page's first `<title>` element, cleaned, when it has one
/// with words in it. Read from at most the page's first 64 KiB.
pub fn html_title(page: &[u8]) -> Option<String> {
    let head = &page[..page.len().min(64 * 1024)];
    let head = String::from_utf8_lossy(head);
    let lower = head.to_ascii_lowercase();
    let open = lower.find("<title")?;
    let start = open + lower[open..].find('>')? + 1;
    let end = start + lower[start..].find("</title")?;
    let title = clean_title(&decode_entities(&head[start..end]));
    (!title.is_empty()).then_some(title)
}

/// The few character references a title commonly holds.
fn decode_entities(text: &str) -> String {
    let mut decoded = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        decoded.push_str(&rest[..at]);
        rest = &rest[at..];
        // `;` is ASCII, so the bytes before it end at a character.
        let Some(end) = rest.as_bytes()[..rest.len().min(12)]
            .iter()
            .position(|&byte| byte == b';')
        else {
            decoded.push('&');
            rest = &rest[1..];
            continue;
        };
        let name = &rest[1..end];
        let character = match name {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            _ => name
                .strip_prefix("#x")
                .or_else(|| name.strip_prefix("#X"))
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .or_else(|| {
                    name.strip_prefix('#')
                        .and_then(|decimal| decimal.parse().ok())
                })
                .and_then(char::from_u32),
        };
        match character {
            Some(character) => {
                decoded.push(character);
                rest = &rest[end + 1..];
            }
            None => {
                decoded.push('&');
                rest = &rest[1..];
            }
        }
    }
    decoded.push_str(rest);
    decoded
}

/// How the CLI's confirmation begins: `Attached artifact ID "Title" to this
/// conversation.`
const ATTACHED: &str = "Attached artifact ";
const ATTACHED_END: &str = " to this conversation.";
/// How the line naming the kept copy begins.
const SAVED_COPY: &str = "Saved copy: ";

/// What `artifact show` prints for a person or an agent, which a transcript
/// reads back with [`read_shown`].
pub fn shown_lines(shown: &Shown) -> String {
    format!(
        "{ATTACHED}{} {}{ATTACHED_END}\n{SAVED_COPY}{} ({})",
        shown.id.as_hyphenated(),
        serde_json::Value::String(shown.title.clone()),
        shown.path.display(),
        size_label(shown.bytes),
    )
}

/// Whether `line` is the first of the lines [`shown_lines`] prints.
pub fn opens_shown(line: &str) -> bool {
    line.starts_with(ATTACHED)
}

/// The page [`shown_lines`] printed, read from a command's output.
pub fn read_shown(output: &str) -> Option<Shown> {
    let mut lines = output
        .lines()
        .skip_while(|line| !line.starts_with(ATTACHED));
    let attached = lines
        .next()?
        .strip_prefix(ATTACHED)?
        .strip_suffix(ATTACHED_END)?;
    let (id, title) = attached.split_once(' ')?;
    let saved = lines.next()?.strip_prefix(SAVED_COPY)?;
    let (path, size) = saved.rsplit_once(" (")?;
    Some(Shown {
        id: id.parse().ok()?,
        title: serde_json::from_str(title).ok()?,
        path: PathBuf::from(path),
        bytes: read_size_label(size.strip_suffix(')')?)?,
    })
}

/// A size as the CLI and the card say it: bytes, else whole KiB rounded up,
/// else MiB to a tenth, as `840 bytes`, `24 KB` or `1 MB`.
pub fn size_label(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    if bytes < 1024 {
        format!("{bytes} bytes")
    } else if bytes < MIB {
        format!("{} KB", bytes.div_ceil(1024))
    } else {
        let tenths = (bytes * 10).div_ceil(MIB);
        match tenths % 10 {
            0 => format!("{} MB", tenths / 10),
            tenth => format!("{}.{tenth} MB", tenths / 10),
        }
    }
}

fn read_size_label(label: &str) -> Option<u64> {
    if let Some(bytes) = label.strip_suffix(" bytes") {
        bytes.parse().ok()
    } else if let Some(kib) = label.strip_suffix(" KB") {
        kib.parse::<u64>().ok()?.checked_mul(1024)
    } else {
        let mib = label.strip_suffix(" MB")?;
        let (whole, tenth) = mib.split_once('.').unwrap_or((mib, "0"));
        let tenths = whole
            .parse::<u64>()
            .ok()?
            .checked_mul(10)?
            .checked_add(tenth.parse::<u64>().ok().filter(|tenth| *tenth < 10)?)?;
        Some(tenths.checked_mul(1024 * 1024)? / 10)
    }
}

pub mod kept;
#[cfg(any(feature = "host", not(feature = "ui")))]
pub mod store;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_are_one_bounded_line() {
        assert_eq!(clean_title("  Bytes\n\tsaved\u{7}  "), "Bytes saved");
        let long = "word ".repeat(60);
        let cleaned = clean_title(&long);
        assert_eq!(cleaned.chars().count(), MAX_TITLE_CHARS);
        assert!(cleaned.ends_with('…'));
        assert_eq!(
            clean_title(&"é".repeat(200)).chars().count(),
            MAX_TITLE_CHARS
        );
    }

    #[test]
    fn a_page_title_is_read_from_its_title_element() {
        let page = b"<!doctype html><HTML><head><Title lang=en>\n Bytes &amp; time &#8212; &#x2192; &bogus; saved</TITLE>";
        assert_eq!(
            html_title(page).as_deref(),
            Some("Bytes & time \u{2014} \u{2192} &bogus; saved")
        );
        assert_eq!(html_title(b"<title>  </title>"), None);
        assert_eq!(html_title(b"<h1>No title</h1>"), None);
        assert_eq!(html_title(b"<title>unterminated"), None);
        // An ampersand no reference follows, before text of several bytes a
        // character.
        assert_eq!(
            html_title("<title>A & B \u{2014} C \u{2014} D</title>".as_bytes()).as_deref(),
            Some("A & B \u{2014} C \u{2014} D")
        );
    }

    #[test]
    fn the_confirmation_reads_back_as_printed() {
        let shown = Shown {
            id: Uuid::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef),
            title: "Bytes \"saved\" (by #7300)".into(),
            path: PathBuf::from("/home/me/.local/share/cagents/artifacts/x (1).html"),
            bytes: 24 * 1024 + 1,
        };
        let printed = shown_lines(&shown);
        assert_eq!(
            printed,
            "Attached artifact 01234567-89ab-cdef-0123-456789abcdef \"Bytes \\\"saved\\\" (by #7300)\" to this conversation.\nSaved copy: /home/me/.local/share/cagents/artifacts/x (1).html (25 KB)"
        );
        let read = read_shown(&format!("warning first\n{printed}\n")).unwrap();
        assert_eq!(read.bytes, 25 * 1024);
        assert_eq!(
            Shown {
                bytes: shown.bytes,
                ..read
            },
            shown
        );
        assert_eq!(read_shown("cagents: refused"), None);
        let small = Shown {
            bytes: 840,
            ..shown
        };
        assert_eq!(read_shown(&shown_lines(&small)).unwrap().bytes, 840);
    }

    #[test]
    fn sizes_read_back_from_their_labels() {
        for (bytes, label, read) in [
            (840, "840 bytes", 840),
            (1024, "1 KB", 1024),
            (24 * 1024 + 1, "25 KB", 25 * 1024),
            (1024 * 1024, "1 MB", 1024 * 1024),
            (1024 * 1024 * 3 / 2, "1.5 MB", 1024 * 1024 * 3 / 2),
            (256 * 1024 * 1024, "256 MB", 256 * 1024 * 1024),
        ] {
            assert_eq!(size_label(bytes), label);
            assert_eq!(read_size_label(label), Some(read), "{label}");
        }
        assert_eq!(read_size_label("1.25 MB"), None);
    }

    #[test]
    fn a_kind_from_a_newer_cagents_still_reads() {
        assert_eq!(
            serde_json::from_str::<Kind>("\"snapshot\"").unwrap(),
            Kind::Unknown
        );
        assert_eq!(serde_json::to_string(&Kind::Html).unwrap(), "\"html\"");
    }

    #[test]
    fn a_reported_copy_must_name_its_page_in_a_store() {
        let id = Uuid::from_u128(7);
        let named = format!("/data/cagents/artifacts/{}", page_name(id));
        assert!(is_page_path(Path::new(&named), id));
        assert!(!is_page_path(Path::new(&named), Uuid::from_u128(8)));
        assert!(!is_page_path(
            Path::new(&format!("/data/cagents/other/{}", page_name(id))),
            id
        ));
        assert!(!is_page_path(
            Path::new(&format!("artifacts/{}", page_name(id))),
            id
        ));
        assert!(is_page_name(Path::new("report.HTML")));
        assert!(!is_page_name(Path::new("report.md")));
    }
}

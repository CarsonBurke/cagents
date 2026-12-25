//! Opens a folder or document of this computer on the Linux desktop.
//!
//! A file's kind is settled once, from its name and contents together, and the
//! file goes to the application the person chose for that kind, the same way
//! on every desktop. Kinds that aren't documents are only selected in the
//! file manager.
use std::{
    ffi::OsString,
    future::Future,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use tokio::process::Command;

use super::{Held, OpenFailure, Opened, RevealOutcome, Url, run_opener};
use crate::{external_editor, location::SanitizedLocation};

/// The parts of the desktop that open local items.
pub(super) struct Desktop {
    /// Opens a folder, given its URL.
    folder_opener: Box<dyn Fn() -> Command + Send + Sync>,
    /// Prints the desktop entry that opens the type it is given.
    default_application: Box<dyn Fn() -> Command + Send + Sync>,
    /// Where desktop entries are, the person's own first.
    entries: Vec<PathBuf>,
    /// How long an application that can't open a file has to say so. One
    /// still running after that is showing it.
    settled: Duration,
}

impl Desktop {
    pub(super) fn current() -> Self {
        Self {
            folder_opener: Box::new(|| Command::new(super::FOLDER_OPENER)),
            default_application: Box::new(|| {
                let mut query = Command::new("xdg-mime");
                query.args(["query", "default"]);
                query
            }),
            entries: external_editor::desktop_directories(),
            settled: Duration::from_secs(1),
        }
    }

    /// Opens `url`, or has `select` show it in its folder and says why.
    pub(super) async fn open<S, SF>(&self, url: &Url, select: S) -> Result<Opened, OpenFailure>
    where
        S: FnOnce(PathBuf) -> SF,
        SF: Future<Output = Result<RevealOutcome, String>>,
    {
        let presented = SanitizedLocation::from(url);
        let failed = |message: String| OpenFailure {
            message: format!("could not open {presented}: {message}"),
            may_have_opened: false,
        };
        let path = url
            .to_file_path()
            .map_err(|()| failed("it is on another computer".to_owned()))?;
        let item = tokio::task::spawn_blocking(move || Item::classify(&path))
            .await
            .map_err(|error| failed(error.to_string()))?
            .map_err(|error| failed(error.to_string()))?;
        let (path, held) = match item {
            Item::Folder(path) => {
                // The closing slash makes this name nothing but a folder.
                let folder = Url::from_directory_path(&path)
                    .map_err(|()| failed("its location is not absolute".to_owned()))?;
                let mut opener = (self.folder_opener)();
                opener.arg(folder.as_str());
                return run_opener(opener)
                    .await
                    .map(|()| Opened::WithApplication)
                    .map_err(|failure| OpenFailure {
                        message: format!(
                            "could not open {presented}; system opener {}",
                            failure.message
                        ),
                        ..failure
                    });
            }
            Item::Document(path, types) => {
                // What was classified is what opens, with the link's query
                // and fragment, such as a saved page's section.
                let mut resolved = Url::from_file_path(&path)
                    .map_err(|()| failed("its location is not absolute".to_owned()))?;
                resolved.set_query(url.query());
                resolved.set_fragment(url.fragment());
                if self
                    .hand_over(types, &path, &resolved)
                    .await
                    .map_err(|failure| OpenFailure {
                        message: format!(
                            "could not open {presented}; its application {}",
                            failure.message
                        ),
                        ..failure
                    })?
                {
                    return Ok(Opened::WithApplication);
                }
                (path, Held::NoApplication)
            }
            Item::Held(path, held) => (path, held),
        };
        // A link is selected as what it leads to, which is what was judged,
        // even when that is in another folder.
        select(path)
            .await
            .map(|_| Opened::ShownInFolder(held))
            .map_err(failed)
    }

    /// Starts the application for the first of `types` that has one, or
    /// returns false when none does.
    async fn hand_over(&self, types: &[&str], path: &Path, url: &Url) -> Result<bool, OpenFailure> {
        for kind in types {
            let Some(entry) = self.application(kind).await else {
                continue;
            };
            let Some(launch) = Launch::new(&entry, path, url) else {
                continue;
            };
            match start(launch.command, self.settled).await {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                // GLib found no terminal it knows.
                Err(_) if launch.in_terminal => {}
                Err(failure) => return Err(failure),
            }
        }
        Ok(false)
    }

    /// The desktop entry of the application that opens `kind`.
    async fn application(&self, kind: &str) -> Option<PathBuf> {
        let mut query = (self.default_application)();
        let output = query
            .arg(kind)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .ok()?;
        let answer = String::from_utf8(output.stdout).ok()?;
        let id = answer.lines().next()?.trim();
        // An entry's ID is its path below `applications`, with a dash for
        // each slash.
        let nested = id.replacen('-', "/", 1);
        self.entries
            .iter()
            .flat_map(|directory| [directory.join(id), directory.join(&nested)])
            .find(|entry| {
                id.ends_with(".desktop")
                    && !entry
                        .components()
                        .any(|part| matches!(part, Component::ParentDir))
                    && entry.is_file()
            })
    }
}

/// How a desktop entry starts its application on a file.
struct Launch {
    command: Command,
    in_terminal: bool,
}

impl Launch {
    /// The start of `entry` that opens the file at `path`, whose URL is `url`, or
    /// nothing when it isn't one that can be given a file.
    fn new(entry: &Path, path: &Path, url: &Url) -> Option<Self> {
        let value = |key| external_editor::desktop_value(entry, key);
        if value("Terminal").is_some_and(|terminal| terminal == "true") {
            // GLib knows how to find the person's terminal.
            let mut launch = Command::new("gio");
            launch.arg("launch").arg(entry).arg(url.as_str());
            return Some(Self {
                command: launch,
                in_terminal: true,
            });
        }
        let mut arguments = Vec::<OsString>::new();
        let mut given = false;
        for argument in shlex::split(&unescape(&value("Exec")?))? {
            match argument.as_str() {
                "%f" | "%F" => {
                    arguments.push(path.into());
                    given = true;
                }
                "%u" | "%U" => {
                    arguments.push(url.as_str().into());
                    given = true;
                }
                "%i" => {
                    if let Some(icon) = value("Icon") {
                        arguments.extend(["--icon".into(), icon.into()]);
                    }
                }
                "%c" => arguments.extend(value("Name").map(OsString::from)),
                "%k" => arguments.push(entry.into()),
                "%d" | "%D" | "%n" | "%N" | "%v" | "%m" => {}
                // A file name inside a longer argument could be read as part of
                // whatever that is, such as a shell script.
                argument
                    if ["%f", "%F", "%u", "%U"]
                        .iter()
                        .any(|code| argument.contains(code)) =>
                {
                    return None;
                }
                argument => arguments.push(argument.replace("%%", "%").into()),
            }
        }
        if !given {
            arguments.push(path.into());
        }
        let mut arguments = arguments.into_iter();
        let mut command = Command::new(arguments.next()?);
        command.args(arguments);
        Some(Self {
            command,
            in_terminal: false,
        })
    }
}

/// Undoes the escapes of a desktop entry's string, which come before the
/// quoting of its `Exec` key.
fn unescape(value: &str) -> String {
    let mut text = String::with_capacity(value.len());
    let mut characters = value.chars();
    while let Some(character) = characters.next() {
        if character != '\\' {
            text.push(character);
            continue;
        }
        match characters.next() {
            Some('s') => text.push(' '),
            Some('n') => text.push('\n'),
            Some('t') => text.push('\t'),
            Some('r') => text.push('\r'),
            Some('\\') => text.push('\\'),
            Some(other) => text.extend(['\\', other]),
            None => text.push('\\'),
        }
    }
    text
}

/// Starts `application` and leaves it running, or returns false when it isn't
/// installed.
async fn start(mut application: Command, settled: Duration) -> Result<bool, OpenFailure> {
    let mut child = match application
        .stdin(Stdio::null())
        // Applications name the file in their diagnostics, which must not
        // reach cagents' own streams.
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(OpenFailure {
                message: format!("could not be started: {error}"),
                may_have_opened: false,
            });
        }
    };
    // Tokio reaps a child dropped while it runs.
    match tokio::time::timeout(settled, child.wait()).await {
        Ok(Ok(status)) if !status.success() => Err(OpenFailure {
            message: format!("exited with {status}"),
            may_have_opened: true,
        }),
        Ok(Err(error)) => Err(OpenFailure {
            message: format!("could not be followed: {error}"),
            may_have_opened: true,
        }),
        Ok(Ok(_)) | Err(_) => Ok(true),
    }
}

/// A local item, as what any link to it leads to.
#[derive(Debug, PartialEq, Eq)]
enum Item {
    Folder(PathBuf),
    /// A file to open as the first of these types that has an application.
    Document(PathBuf, &'static [&'static str]),
    Held(PathBuf, Held),
}

impl Item {
    fn classify(path: &Path) -> io::Result<Self> {
        let path = path.canonicalize()?;
        let metadata = path.symlink_metadata()?;
        if metadata.is_dir() {
            return Ok(Self::Folder(path));
        }
        if !metadata.is_file() {
            return Ok(Self::Held(path, Held::Unrecognized));
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        let mut start = Vec::new();
        if file.metadata()?.is_file() {
            file.take(START).read_to_end(&mut start)?;
        } else {
            return Ok(Self::Held(path, Held::Unrecognized));
        }
        Ok(match document_types(&path, &start) {
            Ok(types) => Self::Document(path, types),
            Err(held) => Self::Held(path, held),
        })
    }
}

/// How much of a file is read to tell its type.
const START: u64 = 8 * 1024;

/// Kinds that are programs, or that Linux handlers run rather than show:
/// desktop entries; AppImages; Java archives and Web Start files; and
/// Windows programs, installers, shortcuts, scripts and registry files,
/// which Wine registers itself for.
const RUNNABLE_EXTENSIONS: &[&str] = &[
    "appimage", "bat", "class", "cmd", "com", "cpl", "desktop", "exe", "hta", "jar", "jnlp", "lnk",
    "msi", "msp", "pif", "reg", "scr", "vbe", "vbs", "wsf", "wsh",
];

/// How compiled programs start: ELF, Windows and Java.
const RUNNABLE_STARTS: &[&[u8]] = &[b"\x7fELF", b"MZ", b"\xca\xfe\xba\xbe"];

/// What a kind of document looks like.
enum Contents {
    /// These bytes at the start.
    Starts(&'static [&'static [u8]]),
    /// These bytes at this offset.
    At(usize, &'static [u8]),
    /// A RIFF file of this form.
    Riff(&'static [u8]),
    /// An ISO media file of one of these brands, or of any when empty.
    Media(&'static [&'static [u8]]),
    Pdf,
    Text,
    Any(&'static [Contents]),
}

impl Contents {
    fn matches(&self, start: &[u8]) -> bool {
        let at = |offset: usize, bytes: &[u8]| {
            start
                .get(offset..)
                .is_some_and(|rest| rest.starts_with(bytes))
        };
        match self {
            Self::Any(kinds) => kinds.iter().any(|kind| kind.matches(start)),
            Self::Starts(any) => any.iter().any(|bytes| start.starts_with(bytes)),
            Self::At(offset, bytes) => at(*offset, bytes),
            Self::Riff(form) => at(0, b"RIFF") && at(8, form),
            Self::Media(brands) => {
                at(4, b"ftyp") && (brands.is_empty() || brands.iter().any(|brand| at(8, brand)))
            }
            // Viewers accept a PDF whose header is not quite at the start.
            Self::Pdf => start.windows(5).take(1024).any(|bytes| bytes == b"%PDF-"),
            Self::Text => {
                start.starts_with(b"\xff\xfe")
                    || start.starts_with(b"\xfe\xff")
                    || !start.contains(&0)
            }
        }
    }
}

/// A kind of document: its extensions, what it looks like, and the types to
/// look for an application under, most specific first.
type Kind = (&'static [&'static str], Contents, &'static [&'static str]);

/// The type of source files and scripts too, which open in the editor.
const PLAIN_TEXT: &[&str] = &["text/plain"];

const ZIP: Contents = Contents::Starts(&[b"PK\x03\x04", b"PK\x05\x06"]);
/// Office applications read each of these under any of their extensions: ZIP
/// files, the older compound files that also hold encrypted documents, and
/// text, such as RTF or a table saved as HTML.
const OFFICE: Contents = Contents::Any(&[
    ZIP,
    Contents::Starts(&[b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1"]),
    Contents::Text,
]);
const ASF: Contents = Contents::Starts(&[b"\x30\x26\xb2\x75\x8e\x66\xcf\x11"]);
const MATROSKA: Contents = Contents::Starts(&[b"\x1a\x45\xdf\xa3"]);
const OGG: Contents = Contents::Starts(&[b"OggS"]);
const GZIP: Contents = Contents::Starts(&[b"\x1f\x8b"]);

/// Kinds their contents alone identify, whatever the file is called. A
/// browser shows images and PDFs where nothing else does.
const RECOGNIZED: &[Kind] = &[
    (&["pdf"], Contents::Pdf, &["application/pdf", "text/html"]),
    (
        &["png", "apng"],
        Contents::Starts(&[b"\x89PNG\r\n\x1a\n"]),
        &["image/png", "text/html"],
    ),
    (
        &["jpg", "jpeg", "jpe", "jfif"],
        Contents::Starts(&[b"\xff\xd8\xff"]),
        &["image/jpeg", "text/html"],
    ),
    (
        &["gif"],
        Contents::Starts(&[b"GIF8"]),
        &["image/gif", "text/html"],
    ),
    (
        &["webp"],
        Contents::Riff(b"WEBP"),
        &["image/webp", "text/html"],
    ),
    (
        &["avif"],
        Contents::Media(&[b"avif", b"avis"]),
        &["image/avif", "text/html"],
    ),
    (
        &["heic", "heif"],
        Contents::Media(&[b"heic", b"heix", b"hevc", b"mif1", b"msf1"]),
        &["image/heif", "image/heic"],
    ),
    (
        &["jxl"],
        Contents::Starts(&[b"\xff\x0a", b"\0\0\0\x0cJXL "]),
        &["image/jxl"],
    ),
    (
        &["tif", "tiff"],
        Contents::Starts(&[b"II*\0", b"MM\0*", b"II+\0", b"MM\0+"]),
        &["image/tiff"],
    ),
    (
        &["bmp"],
        Contents::Starts(&[b"BM"]),
        &["image/bmp", "text/html"],
    ),
    (
        &["ico"],
        Contents::Starts(&[b"\0\0\x01\0"]),
        &["image/vnd.microsoft.icon", "image/x-icon", "text/html"],
    ),
    (
        &["mov"],
        // Older QuickTime files start with their movie or its data.
        Contents::Any(&[
            Contents::Media(&[b"qt  "]),
            Contents::At(4, b"moov"),
            Contents::At(4, b"mdat"),
            Contents::At(4, b"wide"),
        ]),
        &["video/quicktime", "video/mp4"],
    ),
    (
        &["m4a", "m4b"],
        Contents::Media(&[b"M4A ", b"M4B "]),
        &["audio/mp4", "audio/x-m4a"],
    ),
    (&["mp4", "m4v"], Contents::Media(&[]), &["video/mp4"]),
    (&["webm"], MATROSKA, &["video/webm", "video/x-matroska"]),
    (&["mkv"], MATROSKA, &["video/x-matroska", "video/webm"]),
    (
        &["avi"],
        Contents::Riff(b"AVI "),
        &["video/x-msvideo", "video/vnd.avi", "video/avi"],
    ),
    (
        &["wav"],
        Contents::Riff(b"WAVE"),
        &["audio/x-wav", "audio/wav", "audio/vnd.wave"],
    ),
    (&["ogg", "oga"], OGG, &["audio/ogg", "audio/x-vorbis+ogg"]),
    (&["opus"], OGG, &["audio/x-opus+ogg", "audio/ogg"]),
    (&["ogv"], OGG, &["video/ogg", "video/x-theora+ogg"]),
    (
        &["flac"],
        Contents::Starts(&[b"fLaC"]),
        &["audio/flac", "audio/x-flac"],
    ),
    (
        &["mp3"],
        Contents::Starts(&[
            b"ID3",
            b"\xff\xfb",
            b"\xff\xfa",
            b"\xff\xf3",
            b"\xff\xf2",
            b"\xff\xe3",
            b"\xff\xe2",
        ]),
        &["audio/mpeg"],
    ),
    (
        &["aac"],
        Contents::Starts(&[b"\xff\xf1", b"\xff\xf9"]),
        &["audio/aac", "audio/x-aac"],
    ),
    (
        &["mpg", "mpeg"],
        Contents::Starts(&[b"\0\0\x01\xba", b"\0\0\x01\xb3"]),
        &["video/mpeg"],
    ),
    (&["wmv"], ASF, &["video/x-ms-wmv", "video/x-ms-asf"]),
    (&["wma"], ASF, &["audio/x-ms-wma", "video/x-ms-asf"]),
    (&["flv"], Contents::Starts(&[b"FLV\x01"]), &["video/x-flv"]),
    (
        &["aif", "aiff"],
        Contents::Starts(&[b"FORM"]),
        &["audio/x-aiff", "audio/aiff"],
    ),
    (
        &["psd"],
        Contents::Starts(&[b"8BPS"]),
        &["image/vnd.adobe.photoshop", "image/x-psd"],
    ),
    (
        &["djvu", "djv"],
        Contents::Starts(&[b"AT&TFORM"]),
        &["image/vnd.djvu", "image/x-djvu"],
    ),
    (
        &["xcf"],
        Contents::Starts(&[b"gimp xcf "]),
        &["image/x-xcf"],
    ),
    (
        &["mid", "midi"],
        Contents::Starts(&[b"MThd"]),
        &["audio/midi", "audio/x-midi"],
    ),
    (
        &["mobi"],
        Contents::At(60, b"BOOKMOBI"),
        &["application/x-mobipocket-ebook"],
    ),
    (
        &["ttf"],
        Contents::Starts(&[b"\0\x01\0\0", b"true"]),
        &["font/ttf", "application/x-font-ttf"],
    ),
    (
        &["otf"],
        Contents::Starts(&[b"OTTO"]),
        &["font/otf", "application/x-font-otf"],
    ),
];

/// Kinds that need their name too: containers other kinds share, and text.
/// Office documents that carry macros have extensions of their own, which are
/// left out.
const NAMED: &[Kind] = &[
    (&["html", "htm"], Contents::Text, &["text/html"]),
    (
        &["xhtml", "xht"],
        Contents::Text,
        &["application/xhtml+xml", "text/html"],
    ),
    (&["svg"], Contents::Text, &["image/svg+xml", "text/html"]),
    (
        &["md", "markdown"],
        Contents::Text,
        &["text/markdown", "text/plain"],
    ),
    (&["csv"], Contents::Text, &["text/csv", "text/plain"]),
    (
        &["tsv"],
        Contents::Text,
        &["text/tab-separated-values", "text/plain"],
    ),
    (
        &["json"],
        Contents::Text,
        &["application/json", "text/plain"],
    ),
    (
        &["xml"],
        Contents::Text,
        &["application/xml", "text/xml", "text/plain"],
    ),
    (
        &["yaml", "yml"],
        Contents::Text,
        &["application/yaml", "application/x-yaml", "text/plain"],
    ),
    (
        &["toml"],
        Contents::Text,
        &["application/toml", "text/plain"],
    ),
    (&["css"], Contents::Text, &["text/css", "text/plain"]),
    (&["tex"], Contents::Text, &["text/x-tex", "text/plain"]),
    (
        &["diff", "patch"],
        Contents::Text,
        &["text/x-patch", "text/plain"],
    ),
    (&["ics"], Contents::Text, &["text/calendar", "text/plain"]),
    (&["vcf"], Contents::Text, &["text/vcard", "text/plain"]),
    (&["eml"], Contents::Text, &["message/rfc822", "text/plain"]),
    (
        &["rtf"],
        Contents::Starts(&[b"{\\rtf"]),
        &["application/rtf", "text/rtf"],
    ),
    (
        &["docx"],
        OFFICE,
        &["application/vnd.openxmlformats-officedocument.wordprocessingml.document"],
    ),
    (
        &["xlsx"],
        OFFICE,
        &["application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"],
    ),
    (
        &["pptx"],
        OFFICE,
        &["application/vnd.openxmlformats-officedocument.presentationml.presentation"],
    ),
    (
        &["odt"],
        OFFICE,
        &["application/vnd.oasis.opendocument.text"],
    ),
    (
        &["ods"],
        OFFICE,
        &["application/vnd.oasis.opendocument.spreadsheet"],
    ),
    (
        &["odp"],
        OFFICE,
        &["application/vnd.oasis.opendocument.presentation"],
    ),
    (
        &["odg"],
        OFFICE,
        &["application/vnd.oasis.opendocument.graphics"],
    ),
    (&["doc"], OFFICE, &["application/msword"]),
    (&["xls"], OFFICE, &["application/vnd.ms-excel"]),
    (&["ppt"], OFFICE, &["application/vnd.ms-powerpoint"]),
    (&["epub"], ZIP, &["application/epub+zip"]),
    (
        &["zip"],
        ZIP,
        &["application/zip", "application/x-zip-compressed"],
    ),
    (
        &["rar"],
        Contents::Starts(&[b"Rar!\x1a\x07"]),
        &["application/vnd.rar", "application/x-rar"],
    ),
    (
        &["tar"],
        Contents::At(257, b"ustar"),
        &["application/x-tar"],
    ),
    (
        &["tgz"],
        GZIP,
        &["application/x-compressed-tar", "application/gzip"],
    ),
    (
        &["svgz"],
        GZIP,
        &["image/svg+xml-compressed", "image/svg+xml", "text/html"],
    ),
    (&["gz"], GZIP, &["application/gzip"]),
    (
        &["xz"],
        Contents::Starts(&[b"\xfd7zXZ\0"]),
        &["application/x-xz"],
    ),
    (
        &["bz2"],
        Contents::Starts(&[b"BZh"]),
        &["application/x-bzip2", "application/x-bzip"],
    ),
    (
        &["zst"],
        Contents::Starts(&[b"\x28\xb5\x2f\xfd"]),
        &["application/zstd"],
    ),
    (
        &["7z"],
        Contents::Starts(&[b"7z\xbc\xaf\x27\x1c"]),
        &["application/x-7z-compressed"],
    ),
];

/// The types to open the file at `path` as, which starts with `start`, or why
/// it is only shown in its folder.
fn document_types(path: &Path, start: &[u8]) -> Result<&'static [&'static str], Held> {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    let extension = extension.as_deref();
    let binary = !Contents::Text.matches(start);
    if extension.is_some_and(|extension| RUNNABLE_EXTENSIONS.contains(&extension))
        || (binary && RUNNABLE_STARTS.iter().any(|bytes| start.starts_with(bytes)))
    {
        return Err(Held::Program);
    }
    let named = extension.and_then(|extension| {
        RECOGNIZED
            .iter()
            .chain(NAMED)
            .find(|(extensions, ..)| extensions.contains(&extension))
    });
    // An image saved under another image's name is still that image. Text can
    // start like some of these, so only what text can't be, or a PDF, counts.
    let recognized = || {
        if !binary && !start.starts_with(b"%PDF-") {
            return None;
        }
        RECOGNIZED
            .iter()
            .find(|(_, contents, _)| contents.matches(start))
    };
    if let Some((.., types)) = named
        .filter(|(_, contents, _)| contents.matches(start))
        .or_else(recognized)
    {
        Ok(types)
    } else if named.is_some() {
        Err(Held::Mismatched)
    } else if binary {
        Err(Held::Unrecognized)
    } else {
        Ok(PLAIN_TEXT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ZIP_FILE: &[u8] = b"PK\x03\x04\x14\0\x08\x08\x08\0content.xml";
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
    const PDF: &[u8] = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n";
    const WINDOWS_PROGRAM: &[u8] = b"MZ\x90\0\x03\0\0\0";
    const PROGRAM: &[u8] = b"\x7fELF\x02\x01\x01\0";

    fn types(name: &str, start: &[u8]) -> Result<&'static str, Held> {
        document_types(Path::new(name), start).map(|types| types[0])
    }

    #[test]
    fn ordinary_documents_open_as_their_own_kind() {
        let media = |brand: &str| [b"\0\0\0\x20ftyp", brand.as_bytes(), b"\0\0\0\0"].concat();
        let mut tar = vec![0; 512];
        tar[257..262].copy_from_slice(b"ustar");
        for (name, start, kind) in [
            ("paper.pdf", PDF, "application/pdf"),
            ("PAPER.PDF", PDF, "application/pdf"),
            ("late.pdf", b"\r\n\r\n%PDF-1.4\n\0", "application/pdf"),
            ("shot.png", PNG, "image/png"),
            ("photo.jpeg", b"\xff\xd8\xff\xe0\0\x10JFIF", "image/jpeg"),
            ("a.gif", b"GIF89a\x01\0", "image/gif"),
            ("a.webp", b"RIFF\x24\0\0\0WEBPVP8 ", "image/webp"),
            ("a.avif", &media("avif"), "image/avif"),
            (
                "a.svg",
                b"<svg xmlns='http://www.w3.org/2000/svg'/>",
                "image/svg+xml",
            ),
            ("a.mp4", &media("isom"), "video/mp4"),
            ("a.webm", b"\x1a\x45\xdf\xa3\x9f\0", "video/webm"),
            ("a.mp3", b"ID3\x04\0\0", "audio/mpeg"),
            ("speech.mp3", b"\xff\xe3\x18\xc4", "audio/mpeg"),
            ("tune.mid", b"MThd\0\0\0\x06", "audio/midi"),
            ("clip.mov", &media("qt  "), "video/quicktime"),
            ("old.mov", b"\0\0\x07\x9amoov\0\0", "video/quicktime"),
            ("scan.tif", b"II+\0\x08\0\0\0", "image/tiff"),
            (
                "plan.odg",
                ZIP_FILE,
                "application/vnd.oasis.opendocument.graphics",
            ),
            ("page.html", b"<!doctype html>\n<p>caf\xe9", "text/html"),
            ("page.htm", b"\xff\xfe<\0p\0", "text/html"),
            ("notes.md", b"# Notes\n", "text/markdown"),
            ("data.csv", b"a,b\n", "text/csv"),
            ("data.json", b"{}", "application/json"),
            ("notes.txt", b"hello\n", "text/plain"),
            ("empty.txt", b"", "text/plain"),
            ("Makefile", b"all:\n", "text/plain"),
            (".gitignore", b"target\n", "text/plain"),
            ("release-0.2", b"BMW\n", "text/plain"),
            ("main.rs", b"const PDF: &[u8] = b\"%PDF-\";\n", "text/plain"),
            // Scripts open in the editor, whatever runs their own type.
            ("build.sh", b"#!/bin/sh\n", "text/plain"),
            ("tool.py", b"import os\n", "text/plain"),
            ("a.zip", ZIP_FILE, "application/zip"),
            ("a.tar", &tar, "application/x-tar"),
            (
                "a.docx",
                ZIP_FILE,
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            ),
            (
                "a.xls",
                b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1\0",
                "application/vnd.ms-excel",
            ),
            ("table.xls", b"<table>", "application/vnd.ms-excel"),
            ("letter.doc", b"{\\rtf1", "application/msword"),
            ("tone.wav", b"RIFF\x24\0\0\0WAVEfmt ", "audio/x-wav"),
            // Contents that say what they are need no name for it.
            ("download", PDF, "application/pdf"),
            ("image", PNG, "image/png"),
            ("shot.jpg", PNG, "image/png"),
        ] {
            assert_eq!(types(name, start), Ok(kind), "{name}");
        }
    }

    #[test]
    fn anything_else_is_held_and_says_why() {
        for (name, start, held) in [
            ("Start.desktop", &b"[Desktop Entry]\n"[..], Held::Program),
            ("tool.JAR", ZIP_FILE, Held::Program),
            ("setup.exe", WINDOWS_PROGRAM, Held::Program),
            ("keys.reg", b"REGEDIT4\n", Held::Program),
            ("tool.AppImage", PROGRAM, Held::Program),
            ("tool", PROGRAM, Held::Program),
            ("paper.pdf", PROGRAM, Held::Program),
            ("photo.png", WINDOWS_PROGRAM, Held::Program),
            ("paper.pdf", ZIP_FILE, Held::Mismatched),
            ("page.html", ZIP_FILE, Held::Mismatched),
            ("notes.md", ZIP_FILE, Held::Mismatched),
            (
                "photo.png",
                b"[Desktop Entry]\nExec=true\n",
                Held::Mismatched,
            ),
            ("paper.pdf", b"", Held::Mismatched),
            ("notes.txt", ZIP_FILE, Held::Unrecognized),
            ("download", ZIP_FILE, Held::Unrecognized),
            ("disk.iso", &[0; 64], Held::Unrecognized),
            ("macros.docm", ZIP_FILE, Held::Unrecognized),
            (
                "package.deb",
                b"!<arch>\ndebian-binary   \0",
                Held::Unrecognized,
            ),
        ] {
            assert_eq!(types(name, start), Err(held), "{name}");
        }
    }

    #[test]
    fn a_desktop_entrys_command_is_given_the_file() {
        let root = tempfile::tempdir().unwrap();
        let entry = root.path().join("app.desktop");
        let path = Path::new("/home/me/My $(file).pdf");
        let mut url = Url::from_file_path(path).unwrap();
        url.set_fragment(Some("page=2"));
        let run = |body: &str| {
            std::fs::write(
                &entry,
                format!("# comment\n[Desktop Entry]\nName=App\nIcon=app\n{body}\n[Desktop Action new]\nExec=other\n"),
            )
            .unwrap();
            Launch::new(&entry, path, &url).map(|launch| {
                let command = launch.command.as_std();
                std::iter::once(command.get_program())
                    .chain(command.get_args())
                    .map(|argument| argument.to_str().unwrap().to_owned())
                    .collect::<Vec<_>>()
            })
        };
        let file = path.to_str().unwrap();
        let uri = "file:///home/me/My%20$(file).pdf#page=2";
        for (exec, expected) in [
            ("Exec=app %U", Some(vec!["app", uri])),
            (
                "Exec=app %i -t %c --rate=100%% %f",
                Some(vec![
                    "app",
                    "--icon",
                    "app",
                    "-t",
                    "App",
                    "--rate=100%",
                    file,
                ]),
            ),
            ("Exec=app --new", Some(vec!["app", "--new", file])),
            (
                "Exec = \"/opt/my app\" \"a \\\\$ b\" %F",
                Some(vec!["/opt/my app", "a $ b", file]),
            ),
            (
                "Exec=flatpak run org.app @@u %u @@",
                Some(vec!["flatpak", "run", "org.app", "@@u", uri, "@@"]),
            ),
            (
                "Exec=vi %f\nTerminal=true",
                Some(vec!["gio", "launch", entry.to_str().unwrap(), uri]),
            ),
            ("Exec=sh -c \"app %f\"", None),
            ("Exec=app \"unclosed", None),
            ("Type=Link", None),
        ] {
            assert_eq!(
                run(exec),
                expected.map(|arguments| arguments.into_iter().map(str::to_owned).collect()),
                "{exec}"
            );
        }
    }

    /// A desktop whose applications record what they are given in `log`, as
    /// `application: argument`: a `viewer` for PDFs, a `browser` for pages and
    /// an `editor` for plain text. Its queries also run `meanwhile`.
    fn desktop(root: &Path, meanwhile: &str) -> (Desktop, PathBuf) {
        let log = root.join("opened");
        let entries = root.join("applications");
        std::fs::create_dir_all(entries.join("vendor")).unwrap();
        let record = |name: &str| {
            format!(
                "[Desktop Entry]\nExec=/bin/sh -c \"printf '%%s: %%s' \\\\$0 \\\\$1 > '{}'\" {name} %u\n",
                log.display()
            )
        };
        std::fs::write(entries.join("vendor/viewer.desktop"), record("viewer")).unwrap();
        std::fs::write(entries.join("browser.desktop"), record("browser")).unwrap();
        std::fs::write(entries.join("editor.desktop"), record("editor")).unwrap();
        let answer = format!(
            "{meanwhile}\ncase $1 in application/pdf) echo vendor-viewer.desktop ;; \
             text/html) echo browser.desktop ;; text/plain) echo editor.desktop ;; esac"
        );
        let folders = log.clone();
        let desktop = Desktop {
            folder_opener: Box::new(move || {
                let mut opener = Command::new("/bin/sh");
                opener
                    .args(["-c", "printf 'folder: %s' \"$1\" > \"$0\""])
                    .arg(&folders);
                opener
            }),
            default_application: Box::new(move || {
                let mut query = Command::new("/bin/sh");
                query.args(["-c", &answer, "query"]);
                query
            }),
            entries: vec![root.join("none"), entries],
            // Tests wait for the application, however slow the computer.
            settled: Duration::from_secs(120),
        };
        (desktop, log)
    }

    async fn open(desktop: &Desktop, url: &Url) -> (Result<Opened, OpenFailure>, Option<PathBuf>) {
        let selected = std::sync::Mutex::new(None);
        let outcome = desktop
            .open(url, |path| {
                *selected.lock().unwrap() = Some(path);
                async { Ok(RevealOutcome::Selected) }
            })
            .await;
        (outcome, selected.into_inner().unwrap())
    }

    #[tokio::test]
    async fn local_items_open_in_the_application_for_their_kind() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let root_path = root.path().canonicalize().unwrap();
        let write = |name: &str, contents: &[u8], mode: u32| {
            let path = root_path.join(name);
            std::fs::write(&path, contents).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        };
        let paper = write("paper #1.pdf", PDF, 0o600);
        let page = write("page.html", b"<p>", 0o644);
        let notes = write("notes.md", b"# Notes\n", 0o644);
        let script = write("build.sh", b"#!/bin/sh\n", 0o755);
        let photo = write("photo.heic", b"\0\0\0\x18ftypheic\0\0\0\0", 0o644);
        let program = write("tool", PROGRAM, 0o755);
        let folder = root_path.join("folder");
        std::fs::create_dir(&folder).unwrap();
        let link = root_path.join("link.png");
        std::os::unix::fs::symlink(&program, &link).unwrap();
        let pipe = root_path.join("pipe.pdf");
        let name = std::ffi::CString::new(pipe.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (desktop, log) = desktop(&root_path, ":");
        let link_to = |path: &Path| Url::from_file_path(path).unwrap();
        let mut section = link_to(&page);
        section.set_query(Some("tab=1"));
        section.set_fragment(Some("usage"));

        for (item, application) in [
            (link_to(&paper), format!("viewer: {}", link_to(&paper))),
            (section.clone(), format!("browser: {section}")),
            // Nothing opens Markdown itself, so the text editor does.
            (link_to(&notes), format!("editor: {}", link_to(&notes))),
            (link_to(&script), format!("editor: {}", link_to(&script))),
            (link_to(&folder), format!("folder: {}/", link_to(&folder))),
        ] {
            let _ = std::fs::remove_file(&log);
            let (outcome, selected) = open(&desktop, &item).await;
            assert_eq!(outcome.unwrap(), Opened::WithApplication, "{item}");
            assert_eq!(selected, None, "{item}");
            assert_eq!(std::fs::read_to_string(&log).unwrap(), application);
        }
        let _ = std::fs::remove_file(&log);
        for (item, shown, held) in [
            (&program, &program, Held::Program),
            // A link is judged by what it leads to, whatever its own name.
            (&link, &program, Held::Program),
            (&pipe, &pipe, Held::Unrecognized),
            (&photo, &photo, Held::NoApplication),
        ] {
            let (outcome, selected) = open(&desktop, &link_to(item)).await;
            assert_eq!(outcome.unwrap(), Opened::ShownInFolder(held));
            assert_eq!(selected.as_ref(), Some(shown));
            assert!(!log.exists(), "{}", item.display());
        }
    }

    /// The kind is settled once.
    #[tokio::test]
    async fn the_application_follows_the_settled_kind() {
        let root = tempfile::tempdir().unwrap();
        let root_path = root.path().canonicalize().unwrap();
        let paper = root_path.join("paper.pdf");
        std::fs::write(&paper, PDF).unwrap();
        let replace = format!("printf 'PK\\003\\004' > '{}'", paper.display());
        let (desktop, log) = desktop(&root_path, &replace);
        let url = Url::from_file_path(&paper).unwrap();
        let (outcome, _) = open(&desktop, &url).await;
        assert_eq!(outcome.unwrap(), Opened::WithApplication);
        assert_eq!(std::fs::read(&paper).unwrap(), b"PK\x03\x04");
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            format!("viewer: {url}")
        );
    }

    #[tokio::test]
    async fn an_application_that_fails_or_is_missing_is_told_apart() {
        let root = tempfile::tempdir().unwrap();
        let root_path = root.path().canonicalize().unwrap();
        let page = root_path.join("page.html");
        std::fs::write(&page, b"<p>").unwrap();
        let url = Url::from_file_path(&page).unwrap();
        let (desktop, _) = desktop(&root_path, ":");
        let entry = root_path.join("applications/browser.desktop");

        std::fs::write(&entry, "[Desktop Entry]\nExec=/bin/false %u\n").unwrap();
        let failure = open(&desktop, &url).await.0.unwrap_err();
        assert!(failure.may_have_opened());

        // A type whose application is gone leaves the next one's.
        let viewer = root_path.join("applications/vendor/viewer.desktop");
        std::fs::write(&viewer, "[Desktop Entry]\nExec=/gone/viewer %u\n").unwrap();
        let paper = root_path.join("paper.pdf");
        std::fs::write(&paper, PDF).unwrap();
        let paper = Url::from_file_path(&paper).unwrap();
        let (outcome, _) = open(&desktop, &paper).await;
        assert!(
            outcome.unwrap_err().may_have_opened(),
            "the browser was tried"
        );

        std::fs::write(&entry, "[Desktop Entry]\nExec=/gone/browser %u\n").unwrap();
        let (outcome, selected) = open(&desktop, &url).await;
        assert_eq!(outcome.unwrap(), Opened::ShownInFolder(Held::NoApplication));
        assert_eq!(selected, Some(page));
    }

    #[tokio::test]
    async fn an_unreachable_local_item_is_a_definite_failure() {
        let root = tempfile::tempdir().unwrap();
        let (desktop, _) = desktop(root.path(), ":");
        for url in [
            Url::from_file_path(root.path().join("gone.txt")).unwrap(),
            Url::parse("file://elsewhere.example/home/notes.md").unwrap(),
        ] {
            let (outcome, selected) = open(&desktop, &url).await;
            let failure = outcome.unwrap_err();
            assert!(!failure.may_have_opened(), "{url}");
            assert!(
                failure.into_message().starts_with("could not open"),
                "{url}"
            );
            assert_eq!(selected, None, "{url}");
        }
    }
}

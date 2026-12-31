//! The installed fonts, for all text of a window.
//!
//! Before any text can be shaped, every font has to say what it is called and
//! how it looks. Asking them means opening each file, over a thousand on many
//! desktops, which can take half a second. So what they say is kept in the
//! cache folder, and a launch opens only the files that are new or have
//! changed.

use cagents::secure_file;
use cosmic::iced::advanced::graphics::text::{
    self,
    cosmic_text::{fontdb, skrifa},
};
use serde::{Deserialize, Serialize};
use skrifa::raw::TableProvider;
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// Has every window of this program get the installed fonts from here. Call it
/// before anything asks for the font system.
pub fn install() {
    text::load_installed_fonts_with(load);
}

/// Begins to read the fonts, beside the rest of a launch. Otherwise the first
/// text to be shaped waits for all of it.
pub fn read_ahead() {
    beside("font-scan", || {
        text::font_system();
    });
}

fn beside(name: &str, work: impl FnOnce() + Send + 'static) {
    let started = std::thread::Builder::new().name(name.into()).spawn(work);
    if let Err(error) = started {
        tracing::debug!(%error, name, "Could not start a thread");
    }
}

/// Puts the installed fonts into `database`, without the faces that can't be
/// shaped.
fn load(database: &mut fontdb::Database) {
    let path = cagents::instance::project_dirs().map(|dirs| dirs.cache_dir().join("fonts.json"));
    let kept = path.as_deref().map(List::read).unwrap_or_default();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64);
    let changed = fill(database, folders(), kept, now);
    crate::ui_trace::startup("fonts read");
    if let Some((list, path)) = changed.zip(path) {
        // Whoever waits for the fonts need not wait for this.
        beside("font-list", move || {
            if let Err(error) = list.write(&path) {
                tracing::debug!(%error, "Could not keep what the fonts say");
            }
        });
    }
}

/// What the font files said when they were last opened, by their paths.
#[derive(Debug, Default, Serialize, Deserialize)]
struct List {
    version: u32,
    fonts: HashMap<String, Font>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Font {
    stamp: Stamp,
    faces: Vec<Face>,
}

/// Tells whether a file is still the one that was read: writing to it, or
/// putting another in its place, changes this.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
    inode: u64,
    bytes: u64,
    /// Seconds and nanoseconds, as those below.
    modified: (i64, i64),
    changed: (i64, i64),
}

/// What a face says, which is all of [`fontdb::FaceInfo`] but the languages
/// that the names of its family are in. Nothing asks for those.
#[derive(Debug, Serialize, Deserialize)]
struct Face {
    index: u32,
    families: Vec<String>,
    post_script_name: String,
    #[serde(with = "Style")]
    style: fontdb::Style,
    weight: u16,
    #[serde(with = "Stretch")]
    stretch: fontdb::Stretch,
    monospaced: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "fontdb::Style")]
enum Style {
    Normal,
    Italic,
    Oblique,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "fontdb::Stretch")]
enum Stretch {
    UltraCondensed,
    ExtraCondensed,
    Condensed,
    SemiCondensed,
    Normal,
    SemiExpanded,
    Expanded,
    ExtraExpanded,
    UltraExpanded,
}

/// Raise it when the same fonts would say something else, such as after an
/// update of fontdb that reads their names in another way.
const VERSION: u32 = 1;

/// A list is far smaller, with thousands of fonts too.
const MAX_BYTES: u64 = 64 << 20;

impl List {
    /// The list at `path`, empty if there is none that can be used.
    fn read(path: &Path) -> Self {
        let read = || -> io::Result<Self> {
            let file = secure_file::open_existing_private_file_readonly(path)?;
            let mut bytes = Vec::new();
            file.take(MAX_BYTES).read_to_end(&mut bytes)?;
            Ok(serde_json::from_slice(&bytes)?)
        };
        match read() {
            Ok(list) if list.version == VERSION => list,
            Ok(_) => Self::default(),
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    tracing::debug!(%error, "Could not read what the fonts said last");
                }
                Self::default()
            }
        }
    }

    /// Replaces the list at `path`. One that a power cut leaves damaged isn't
    /// used, so nothing here waits for the disk.
    fn write(&self, path: &Path) -> io::Result<()> {
        let folder = path
            .parent()
            .ok_or_else(|| io::Error::other("the list has no folder"))?;
        secure_file::prepare_private_directory(folder)?;
        let mut file = tempfile::Builder::new()
            .prefix(".fonts-")
            .tempfile_in(folder)?;
        file.write_all(&serde_json::to_vec(self)?)?;
        file.persist(path)?;
        Ok(())
    }
}

impl Stamp {
    fn of(metadata: &fs::Metadata) -> Self {
        Self {
            inode: metadata.ino(),
            bytes: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }

    /// Whether another change to the file would show, at `now` in seconds. Two
    /// that come close together can have the same time.
    fn is_settled(&self, now: i64) -> bool {
        self.changed.0 < now - 2
    }
}

impl Face {
    fn of(face: &fontdb::FaceInfo) -> Self {
        Self {
            index: face.index,
            families: face.families.iter().map(|(name, _)| name.clone()).collect(),
            post_script_name: face.post_script_name.clone(),
            style: face.style,
            weight: face.weight.0,
            stretch: face.stretch,
            monospaced: face.monospaced,
        }
    }

    fn info(&self, path: &Path) -> fontdb::FaceInfo {
        fontdb::FaceInfo {
            id: fontdb::ID::dummy(),
            source: fontdb::Source::File(path.to_owned()),
            index: self.index,
            families: self
                .families
                .iter()
                .map(|name| (name.clone(), fontdb::Language::Unknown))
                .collect(),
            post_script_name: self.post_script_name.clone(),
            style: self.style,
            weight: fontdb::Weight(self.weight),
            stretch: self.stretch,
            monospaced: self.monospaced,
        }
    }
}

/// Puts the fonts in `folders` into `database`, without opening those that are
/// as they were in `kept`. Returns the list for the next launch if it is
/// another one. `now` is in seconds.
fn fill(
    database: &mut fontdb::Database,
    folders: Vec<PathBuf>,
    mut kept: List,
    now: i64,
) -> Option<List> {
    let mut fonts = HashMap::with_capacity(kept.fonts.len());
    let mut changed = false;
    for path in font_files(folders) {
        let Ok(stamp) = fs::metadata(&path).map(|metadata| Stamp::of(&metadata)) else {
            continue;
        };
        let known = path
            .to_str()
            .and_then(|name| kept.fonts.remove(name))
            .filter(|font| font.stamp == stamp);
        let read = known.is_none();
        let faces = match known {
            Some(font) => font.faces,
            None => match faces(&path) {
                Ok(faces) => faces,
                Err(error) => {
                    tracing::debug!(path = %path.display(), %error, "Could not read a font");
                    continue;
                }
            },
        };
        for face in &faces {
            database.push_face_info(face.info(&path));
        }
        if let Some(name) = path.to_str()
            && (!read || stamp.is_settled(now))
        {
            changed |= read;
            fonts.insert(name.to_owned(), Font { stamp, faces });
        }
    }
    // Those left over are gone, or were changed.
    (changed || !kept.fonts.is_empty()).then_some(List {
        version: VERSION,
        fonts,
    })
}

/// Opens the font file at `path` to see which faces it has.
fn faces(path: &Path) -> io::Result<Vec<Face>> {
    let mut database = fontdb::Database::new();
    database.load_font_file(path)?;
    let mut faces = Vec::with_capacity(database.len());
    for face in database.faces() {
        let usable = database
            .with_face_data(face.id, declares_advances)
            .ok_or_else(|| io::Error::other("it could not be opened again"))?;
        if usable {
            faces.push(Face::of(face));
        } else {
            tracing::info!(
                path = %path.display(),
                face = face.index,
                "Left out an installed font that declares no advances"
            );
        }
    }
    Ok(faces)
}

/// Whether face `index` of the font `data` declares horizontal advances: an
/// `hhea` table whose `numberOfHMetrics` is not zero.
///
/// macOS ships bitmap faces without them, such as GB18030 Bitmap, which
/// reports itself monospaced. swash looks a glyph's advance up at
/// `numberOfHMetrics - 1`, which underflows: shaping one panics wherever
/// overflow checks are on, the development runner included, and measures
/// zero width elsewhere. Such a face is never offered or drawn with.
fn declares_advances(data: &[u8], index: u32) -> bool {
    skrifa::FontRef::from_index(data, index)
        .and_then(|font| font.hhea())
        .is_ok_and(|hhea| hhea.number_of_h_metrics() > 0)
}

/// The font files in `folders` and in the folders in those, each once, in the
/// order they are found.
fn font_files(folders: Vec<PathBuf>) -> Vec<PathBuf> {
    fn enter(folder: &Path, seen: &mut HashSet<PathBuf>, files: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(folder) else {
            return;
        };
        for entry in entries.flatten() {
            let (path, kind) = match entry.file_type() {
                Ok(kind) if kind.is_symlink() => {
                    let Ok(path) = entry.path().canonicalize() else {
                        continue;
                    };
                    let Ok(metadata) = fs::metadata(&path) else {
                        continue;
                    };
                    (path, metadata.file_type())
                }
                Ok(kind) => (entry.path(), kind),
                Err(_) => continue,
            };
            if kind.is_dir() {
                if seen.insert(path.clone()) {
                    enter(&path, seen, files);
                }
            } else if kind.is_file() && is_font(&path) && seen.insert(path.clone()) {
                files.push(path);
            }
        }
    }

    let mut seen = HashSet::new();
    let mut files = Vec::new();
    for folder in folders {
        // All paths here have their links followed, so that a font that can be
        // reached in two ways is one font.
        if let Ok(folder) = folder.canonicalize()
            && seen.insert(folder.clone())
        {
            enter(&folder, &mut seen, &mut files);
        }
    }
    files
}

fn is_font(path: &Path) -> bool {
    path.extension().is_some_and(|extension| {
        ["ttf", "ttc", "otf", "otc"]
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known))
    })
}

/// Where fontconfig's settings say that this computer keeps its fonts. These
/// are the folders [`fontdb::Database::load_system_fonts`] reads.
#[cfg(not(target_os = "macos"))]
fn folders() -> Vec<PathBuf> {
    use std::env::var_os;

    let home = var_os("HOME").map(PathBuf::from);
    let mut fontconfig = fontconfig_parser::FontConfig::default();
    if let Some(file) = var_os("FONTCONFIG_FILE") {
        let _ = fontconfig.merge_config(Path::new(&file));
    } else {
        let own = var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| Some(home.as_ref()?.join(".config")))
            .map(|folder| folder.join("fontconfig/fonts.conf"));
        if own.is_none_or(|own| fontconfig.merge_config(&own).is_err()) {
            let _ = fontconfig.merge_config("/etc/fonts/local.conf");
        }
        let _ = fontconfig.merge_config("/etc/fonts/fonts.conf");
    }
    if !fontconfig.dirs.is_empty() {
        return fontconfig.dirs.into_iter().map(|dir| dir.path).collect();
    }
    let mut folders = vec![
        PathBuf::from("/usr/share/fonts"),
        PathBuf::from("/usr/local/share/fonts"),
    ];
    if let Some(home) = home {
        folders.push(home.join(".fonts"));
        folders.push(home.join(".local/share/fonts"));
    }
    folders
}

/// Where macOS keeps its fonts. These are the folders
/// [`fontdb::Database::load_system_fonts`] reads.
#[cfg(target_os = "macos")]
fn folders() -> Vec<PathBuf> {
    let mut folders = vec![
        PathBuf::from("/Library/Fonts"),
        PathBuf::from("/System/Library/Fonts"),
    ];
    // Each font macOS has downloaded is in a folder of its own.
    folders.extend(
        fs::read_dir("/System/Library/AssetsV2")
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("com_apple_MobileAsset_Font")
            })
            .map(|entry| entry.path()),
    );
    folders.push(PathBuf::from("/Network/Library/Fonts"));
    if let Some(home) = std::env::var_os("HOME") {
        folders.push(Path::new(&home).join("Library/Fonts"));
    }
    folders
}

#[cfg(test)]
mod tests;

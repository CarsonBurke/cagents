use std::{
    collections::BTreeMap,
    io::{Read, Write},
    path::{Path, PathBuf},
};

use cagents::model::EditorNavigation;
use cagents_ui_kit::editor::language::DocumentLanguage;

const fn default_sidebar_open() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Session {
    #[serde(with = "session_paths")]
    pub paths: Vec<PathBuf>,
    pub active: Option<usize>,
    #[serde(default = "default_sidebar_open")]
    pub sidebar_open: bool,
    /// File-tree folders the user opened, keyed by worktree path. Everything
    /// else renders collapsed, so whole project trees stay cheap to load.
    #[serde(default)]
    pub expanded_directories: BTreeMap<String, Vec<String>>,
    /// The language chosen for each tab's file, in [`Session::paths`] order,
    /// where its name does not type it: an untitled note read as Markdown,
    /// say. A tab past the end chose none.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "readable_entries"
    )]
    pub languages: Vec<Option<DocumentLanguage>>,
    /// How each tab's file was left, in [`Session::paths`] order. A tab past
    /// the end, or one showing a folder, has none.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "readable_entries"
    )]
    pub views: Vec<Option<TabView>>,
    /// The window's size and state when it closed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "readable_entry"
    )]
    pub window: Option<WindowGeometry>,
}

/// Maximum UTF-8 byte length of a saved Find query in `session.json`.
const MAX_SAVED_FIND_BYTES: usize = 4096;

/// Where a tab's file was left: the caret, selection and scroll, whether it
/// showed its rendered preview (and at what scroll offset), and whether Find
/// was open (and its query).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TabView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor: Option<EditorNavigation>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub preview: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_scroll: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub find: Option<String>,
}

impl TabView {
    /// Returns a finite, strictly positive preview scroll offset, or `None`
    /// for top-of-document (`<= 0.0`) and non-finite values so `NaN` can
    /// never poison `PartialEq` or serialize as `null`.
    pub fn sanitize_preview_scroll(offset: f32) -> Option<f32> {
        (offset.is_finite() && offset > 0.0).then_some(offset)
    }

    /// Strips control characters (including line breaks and NULs) and caps a
    /// saved single-line Find query on a UTF-8 char boundary.
    pub fn sanitize_find_query(query: &str) -> String {
        let mut out = String::with_capacity(query.len().min(MAX_SAVED_FIND_BYTES));
        for ch in query.chars() {
            if ch.is_control() {
                continue;
            }
            if out.len() + ch.len_utf8() > MAX_SAVED_FIND_BYTES {
                break;
            }
            out.push(ch);
        }
        out
    }

    pub fn sanitized_preview_scroll(&self) -> Option<f32> {
        self.preview_scroll.and_then(Self::sanitize_preview_scroll)
    }

    pub fn sanitized_find(&self) -> Option<String> {
        self.find.as_deref().map(Self::sanitize_find_query)
    }
}

/// The window's logical size, before any maximizing, and whether it was
/// maximized.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WindowGeometry {
    pub width: f32,
    pub height: f32,
    #[serde(default)]
    pub maximized: bool,
}

impl WindowGeometry {
    /// The largest side the window reopens at: twice it is still within
    /// the 8192 pixels a GPU surface can always have, on a display scaled
    /// by two. The window then fits its display; see `MonitorSize`.
    pub const LARGEST: f32 = 4096.0;

    /// The size to open at: within `minimum` and [`Self::LARGEST`], so a
    /// damaged or hand-edited session, or one from a larger display, can't
    /// open an unusable window.
    pub fn size(self, minimum: (f32, f32)) -> Option<(f32, f32)> {
        const LARGEST: f32 = WindowGeometry::LARGEST;
        (self.width.is_finite() && self.height.is_finite()).then(|| {
            (
                self.width.clamp(minimum.0, LARGEST),
                self.height.clamp(minimum.1, LARGEST),
            )
        })
    }
}

/// An entry of the session this build may not be able to read, as a later
/// one may write it.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum Entry<T> {
    Known(Option<T>),
    Unknown(serde::de::IgnoredAny),
}

impl<T> Entry<T> {
    fn value(self) -> Option<T> {
        match self {
            Self::Known(value) => value,
            Self::Unknown(_) => None,
        }
    }
}

/// Reads one entry per tab, taking an entry this build can't read for none
/// rather than refusing the session and every tab in it.
fn readable_entries<'de, D, T>(deserializer: D) -> Result<Vec<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    // A list a later build wrote as something else reads as no entries,
    // rather than losing the whole session.
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Entries<T> {
        List(Vec<Entry<T>>),
        Unknown(serde::de::IgnoredAny),
    }
    Ok(
        match <Entries<T> as serde::Deserialize>::deserialize(deserializer)? {
            Entries::List(entries) => entries.into_iter().map(Entry::value).collect(),
            Entries::Unknown(_) => Vec::new(),
        },
    )
}

/// [`readable_entries`] for a single entry.
fn readable_entry<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    Ok(<Entry<T> as serde::Deserialize>::deserialize(deserializer)?.value())
}

/// A path to open at startup, as [`Session::startup_paths`] lists them.
#[derive(Debug, Clone, PartialEq)]
pub struct StartupPath {
    pub path: PathBuf,
    pub focus: bool,
    /// The language the reader chose for this file in the last session.
    pub language: Option<DocumentLanguage>,
    /// Where the reader left this file in the last session.
    pub view: Option<TabView>,
}

// UTF-8 paths retain the legacy JSON string representation. Unix filenames
// that cannot be represented as text carry their original bytes explicitly.
// A second launch hands its paths to the running editor the same way.
pub(crate) mod session_paths {
    use serde::{Deserialize, Deserializer, Serialize, Serializer, ser::SerializeSeq};
    use std::{
        ffi::OsString,
        os::unix::ffi::{OsStrExt, OsStringExt},
        path::{Path, PathBuf},
    };

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct UnixPath<T> {
        unix_bytes: T,
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum SavedPath {
        Text(String),
        Unix(UnixPath<Vec<u8>>),
    }

    /// One path, as text when it is UTF-8.
    struct Encoded<'a>(&'a Path);

    impl Serialize for Encoded<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let bytes = self.0.as_os_str().as_bytes();
            if bytes.contains(&0) {
                return Err(serde::ser::Error::custom(
                    "session path contains a NUL byte",
                ));
            }
            match self.0.to_str() {
                Some(text) => serializer.serialize_str(text),
                None => UnixPath { unix_bytes: bytes }.serialize(serializer),
            }
        }
    }

    fn decode<E: serde::de::Error>(path: SavedPath) -> Result<PathBuf, E> {
        let bytes = match path {
            SavedPath::Text(text) => text.into_bytes(),
            SavedPath::Unix(path) => path.unix_bytes,
        };
        if bytes.contains(&0) {
            return Err(E::custom("session path contains a NUL byte"));
        }
        Ok(PathBuf::from(OsString::from_vec(bytes)))
    }

    pub fn serialize<S: Serializer>(paths: &[PathBuf], serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence = serializer.serialize_seq(Some(paths.len()))?;
        for path in paths {
            sequence.serialize_element(&Encoded(path))?;
        }
        sequence.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<PathBuf>, D::Error> {
        Vec::<SavedPath>::deserialize(deserializer)?
            .into_iter()
            .map(decode)
            .collect()
    }

    /// [`serialize`] for a single path.
    pub fn serialize_one<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
        Encoded(path).serialize(serializer)
    }

    /// [`deserialize`] for a single path.
    pub fn deserialize_one<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<PathBuf, D::Error> {
        decode(SavedPath::deserialize(deserializer)?)
    }
}

impl Default for Session {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            active: None,
            sidebar_open: default_sidebar_open(),
            expanded_directories: BTreeMap::new(),
            languages: Vec::new(),
            views: Vec::new(),
            window: None,
        }
    }
}

impl Session {
    /// The saved tabs to reopen, the saved active one focused unless
    /// `restore_focus` is false because the launch names files of its own.
    pub fn startup_paths(&self, restore_focus: bool) -> Vec<StartupPath> {
        self.paths
            .iter()
            .enumerate()
            .map(|(index, path)| StartupPath {
                path: path.clone(),
                focus: restore_focus && self.active == Some(index),
                language: self.languages.get(index).copied().flatten(),
                view: self.views.get(index).cloned().flatten(),
            })
            .collect()
    }
}

/// Why the saved session couldn't be loaded, for a person to read.
#[derive(Debug)]
pub enum SessionError {
    /// The file couldn't be read, and may hold a good session.
    Unreadable(String),
    /// What the file holds isn't a session.
    Invalid(String),
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Unreadable(message) | Self::Invalid(message)) = self;
        formatter.write_str(message)
    }
}

pub fn load_session(settings: &Path) -> Result<Session, SessionError> {
    let path = settings.with_file_name("session.json");
    match std::fs::File::open(&path) {
        Ok(file) => serde_json::from_reader(file.take(4 * 1024 * 1024)).map_err(|error| {
            let message = format!("{}: {error}", path.display());
            if error.is_io() {
                SessionError::Unreadable(message)
            } else {
                SessionError::Invalid(message)
            }
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Session::default()),
        Err(error) => Err(SessionError::Unreadable(format!(
            "{}: {error}",
            path.display()
        ))),
    }
}

/// Moves a session file that isn't a session out of the way of the next
/// save, and returns where it is kept. No file already there is replaced.
pub fn set_aside_session(settings: &Path) -> std::io::Result<PathBuf> {
    let path = settings.with_file_name("session.json");
    let mut copy = 1;
    loop {
        let kept = settings.with_file_name(match copy {
            1 => "session.unreadable.json".to_owned(),
            _ => format!("session.unreadable-{copy}.json"),
        });
        // Unlike a rename, a hard link refuses an existing name.
        match std::fs::hard_link(&path, &kept) {
            Ok(()) => {
                std::fs::remove_file(&path)?;
                return Ok(kept);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => copy += 1,
            Err(error) => return Err(error),
        }
    }
}

pub fn save_session(settings: &Path, session: &Session) -> Result<(), String> {
    let document = serde_json::to_vec(session).map_err(|error| error.to_string())?;
    save_atomic(&settings.with_file_name("session.json"), &document)
}

pub fn load_language_server_assistance(settings: &Path) -> Result<bool, String> {
    let path = settings.with_file_name("language-server-assistance");
    let mut value = String::new();
    match std::fs::File::open(&path) {
        Ok(file) => {
            file.take(16)
                .read_to_string(&mut value)
                .map_err(|error| format!("{}: {error}", path.display()))?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    }
    match value.trim() {
        "enabled" => Ok(true),
        "disabled" => Ok(false),
        _ => Err(format!(
            "Invalid language-server assistance preference in {}",
            path.display()
        )),
    }
}

pub fn save_language_server_assistance(settings: &Path, enabled: bool) -> Result<(), String> {
    save_atomic(
        &settings.with_file_name("language-server-assistance"),
        if enabled { b"enabled\n" } else { b"disabled\n" },
    )
}

fn save_atomic(path: &Path, contents: &[u8]) -> Result<(), String> {
    let directory = path.parent().ok_or("Settings directory is unavailable")?;
    // The shared settings writer creates and validates this directory first.
    let mut temporary =
        tempfile::NamedTempFile::new_in(directory).map_err(|error| error.to_string())?;
    temporary
        .write_all(contents)
        .and_then(|()| temporary.as_file().sync_all())
        .map_err(|error| error.to_string())?;
    temporary.persist(path).map_err(|error| error.to_string())?;
    std::fs::File::open(directory)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| error.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct EditorShortcuts {
    pub new_tab: String,
    pub open_file: String,
    pub open_folder: String,
    pub save_file: String,
    pub save_as: String,
    pub close_tab: String,
    pub find_in_file: String,
    pub replace_in_file: String,
    pub filter_files: String,
    pub quick_open: String,
    pub go_to_line: String,
    pub toggle_sidebar: String,
    pub back: String,
    pub forward: String,
    pub reopen_closed_tab: String,
    pub next_tab: String,
    pub previous_tab: String,
    pub review_toggle_viewed: String,
    pub review_next_file: String,
    pub review_previous_file: String,
    pub review_next_unviewed: String,
    pub review_next_change: String,
    pub review_previous_change: String,
    /// Switches whether Tab moves focus out of the editor rather than
    /// indenting.
    pub toggle_tab_focus: String,
}

impl Default for EditorShortcuts {
    fn default() -> Self {
        Self {
            new_tab: "Ctrl+T".into(),
            open_file: "Ctrl+O".into(),
            open_folder: "Ctrl+Shift+O".into(),
            save_file: "Ctrl+S".into(),
            save_as: "Ctrl+Shift+S".into(),
            close_tab: "Ctrl+W".into(),
            find_in_file: "Ctrl+F".into(),
            replace_in_file: "Ctrl+H".into(),
            filter_files: "Ctrl+Shift+F".into(),
            quick_open: "Ctrl+P".into(),
            go_to_line: "Ctrl+G".into(),
            toggle_sidebar: "Ctrl+B".into(),
            back: "Alt+Left".into(),
            forward: "Alt+Right".into(),
            reopen_closed_tab: "Ctrl+Shift+T".into(),
            next_tab: "Ctrl+PageDown".into(),
            previous_tab: "Ctrl+PageUp".into(),
            review_toggle_viewed: "Alt+V".into(),
            review_next_file: "Alt+Down".into(),
            review_previous_file: "Alt+Up".into(),
            review_next_unviewed: "Alt+Shift+Down".into(),
            review_next_change: "Alt+J".into(),
            review_previous_change: "Alt+K".into(),
            // As in Visual Studio Code.
            toggle_tab_focus: "Ctrl+M".into(),
        }
    }
}

/// The shortcuts saved beside `settings`, and what to tell the reader when
/// some of the file's entries were ignored.
pub fn load_shortcuts(settings: &Path) -> Result<(EditorShortcuts, Option<String>), String> {
    let path = settings.with_file_name("shortcuts.toml");
    let (shortcuts, ignored) = parse_shortcuts(read_shortcut_table(&path)?.unwrap_or_default())
        .map_err(|error| error.to_string())?;
    let notice = (!ignored.is_empty()).then(|| {
        format!(
            "{}: ignored {}. Each entry needs an action this version has and a shortcut in quotes.",
            path.display(),
            ignored.join(", ")
        )
    });
    Ok((shortcuts, notice))
}

/// The entries of the shortcut file at `path`, or `None` without a file.
fn read_shortcut_table(path: &Path) -> Result<Option<toml::Table>, String> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    let mut table: toml::Table =
        toml::from_str(&contents).map_err(|error| format!("{}: {error}", path.display()))?;
    // What find_in_file was called in older tables.
    if !table.contains_key("find_in_file")
        && let Some(value) = table.remove("search_files")
    {
        table.insert("find_in_file".into(), value);
    }
    Ok(Some(table))
}

/// Reads a shortcut table, giving actions the table predates their defaults
/// unless an action the table does bind already owns that chord; then the
/// new action stays unbound rather than making the whole table conflict,
/// which would wedge the shortcut settings until the pair was found.
///
/// An entry for an unknown action, or without a text value, counts as absent
/// and its key is returned beside the shortcuts.
fn parse_shortcuts(
    mut table: toml::Table,
) -> Result<(EditorShortcuts, Vec<String>), toml::de::Error> {
    let known = shortcut_entries(&EditorShortcuts::default());
    let mut ignored = Vec::new();
    table.retain(|key, value| {
        let usable = value.is_str() && known.contains_key(key);
        if !usable {
            ignored.push(key.to_owned());
        }
        usable
    });
    let mut shortcuts: EditorShortcuts = table.clone().try_into()?;
    let mut taken: Vec<String> = [
        &shortcuts.new_tab,
        &shortcuts.open_file,
        &shortcuts.open_folder,
        &shortcuts.save_file,
        &shortcuts.close_tab,
        &shortcuts.find_in_file,
        &shortcuts.filter_files,
        &shortcuts.quick_open,
        &shortcuts.toggle_sidebar,
    ]
    .into_iter()
    .map(|value| canonical_chord(value))
    .collect();
    // Explicit keys are taken as written and claim their chord
    // before the defaulted ones are resolved.
    let optional = [
        ("save_as", &mut shortcuts.save_as),
        ("go_to_line", &mut shortcuts.go_to_line),
        ("replace_in_file", &mut shortcuts.replace_in_file),
        ("back", &mut shortcuts.back),
        ("forward", &mut shortcuts.forward),
        ("reopen_closed_tab", &mut shortcuts.reopen_closed_tab),
        ("next_tab", &mut shortcuts.next_tab),
        ("previous_tab", &mut shortcuts.previous_tab),
        ("review_toggle_viewed", &mut shortcuts.review_toggle_viewed),
        ("review_next_file", &mut shortcuts.review_next_file),
        ("review_previous_file", &mut shortcuts.review_previous_file),
        ("review_next_unviewed", &mut shortcuts.review_next_unviewed),
        ("review_next_change", &mut shortcuts.review_next_change),
        (
            "review_previous_change",
            &mut shortcuts.review_previous_change,
        ),
        ("toggle_tab_focus", &mut shortcuts.toggle_tab_focus),
    ];
    let (explicit, defaulted): (Vec<_>, Vec<_>) = optional
        .into_iter()
        .partition(|(key, _)| table.contains_key(*key));
    taken.extend(
        explicit
            .iter()
            .map(|(_, value)| canonical_chord(value))
            .filter(|chord| !chord.is_empty()),
    );
    for (_, value) in defaulted {
        let chord = canonical_chord(value);
        if taken.contains(&chord) {
            value.clear();
        } else {
            taken.push(chord);
        }
    }
    Ok((shortcuts, ignored))
}

fn shortcut_entries(shortcuts: &EditorShortcuts) -> toml::Table {
    toml::Table::try_from(shortcuts).expect("every shortcut is text")
}

/// A chord in the form two spellings of the same binding share.
fn canonical_chord(value: &str) -> String {
    cagents::settings::parse_shortcut(value).map_or_else(
        |_| value.trim().to_ascii_lowercase(),
        |binding| format!("{binding:?}"),
    )
}

/// Refuses a chord of a `changed` entry that `table` gives to another action
/// as well. Only one of the two would answer to it, and the shortcut settings
/// would take no further change until the pair was found.
fn refuse_taken_chord(table: &toml::Table, changed: &[String]) -> Result<(), String> {
    let (shortcuts, _) = parse_shortcuts(table.clone()).map_err(|error| error.to_string())?;
    let entries = shortcut_entries(&shortcuts);
    let chords: Vec<(&String, &str, String)> = entries
        .iter()
        .filter_map(|(key, value)| {
            let written = value.as_str()?.trim();
            Some((key, written, canonical_chord(written)))
        })
        .filter(|(_, _, chord)| !chord.is_empty())
        .collect();
    for (key, written, chord) in chords.iter().filter(|(key, ..)| changed.contains(key)) {
        if let Some((other, ..)) = chords
            .iter()
            .find(|(other, _, taken)| other != key && taken == chord)
        {
            let action = |key: &str| key.replace('_', " ");
            return Err(format!(
                "Shortcuts weren't saved. {written} for \"{}\" already belongs to \"{}\", \
                 which changed outside this window. Choose another.",
                action(key),
                action(other),
            ));
        }
    }
    Ok(())
}

/// Saves the shortcuts that differ from `base`, what this window last read or
/// wrote, leaving the file's other entries as they are: another window's
/// changes, or ones made by hand since. A file that cannot be read is left
/// alone, since what it binds would be lost, and so is one that gives a
/// changed action's chord to another. Without a `base` the file is replaced
/// whatever it holds.
pub fn save_shortcuts(
    settings: &Path,
    base: Option<&EditorShortcuts>,
    shortcuts: &EditorShortcuts,
) -> Result<(), String> {
    let path = settings.with_file_name("shortcuts.toml");
    let mut table = shortcut_entries(shortcuts);
    if let Some(base) = base {
        let base = shortcut_entries(base);
        let current = read_shortcut_table(&path).map_err(|error| {
            format!("Shortcuts weren't saved. Fix the file, or reset all settings to replace it.\n{error}")
        })?;
        // A file deleted since says nothing about any shortcut, so none goes
        // back to its default.
        if let Some(mut current) = current {
            table.retain(|key, value| base.get(key) != Some(&*value));
            let changed: Vec<String> = table.keys().cloned().collect();
            current.extend(table);
            refuse_taken_chord(&current, &changed)?;
            table = current;
        }
    }
    let contents = toml::to_string_pretty(&table).map_err(|error| error.to_string())?;
    save_atomic(&path, contents.as_bytes())
}

#[cfg(test)]
mod tests {
    fn parsed(contents: &str) -> EditorShortcuts {
        let (shortcuts, ignored) = parse_shortcuts(toml::from_str(contents).unwrap()).unwrap();
        assert!(ignored.is_empty(), "{ignored:?}");
        shortcuts
    }

    #[test]
    fn navigation_defaults_yield_to_existing_file_and_review_bindings() {
        let shortcuts = parsed(
            r#"quick_open = "alt+left"
               review_previous_file = "Alt+Right""#,
        );
        assert!(shortcuts.back.is_empty());
        assert!(shortcuts.forward.is_empty());
        assert_eq!(shortcuts.quick_open, "alt+left");
        assert_eq!(shortcuts.review_previous_file, "Alt+Right");
        let saved = toml::to_string(&shortcuts).unwrap();
        assert_eq!(parsed(&saved), shortcuts);
    }

    #[test]
    fn save_as_yields_its_chord_to_an_older_table() {
        let shortcuts = parsed("filter_files = \"ctrl+shift+s\"\n");
        assert_eq!(shortcuts.filter_files, "ctrl+shift+s");
        assert!(shortcuts.save_as.is_empty());
        assert_eq!(parsed("").save_as, "Ctrl+Shift+S");
    }

    #[test]
    fn tab_defaults_yield_to_chords_an_older_table_binds() {
        let shortcuts = parsed("open_folder = \"Ctrl+Shift+T\"\nback = \"ctrl+pagedown\"\n");
        assert!(shortcuts.reopen_closed_tab.is_empty());
        assert!(shortcuts.next_tab.is_empty());
        assert_eq!(shortcuts.previous_tab, "Ctrl+PageUp");
        assert_eq!(parsed(""), EditorShortcuts::default());
    }

    #[test]
    fn replace_in_file_default_yields_to_a_table_that_already_uses_ctrl_h() {
        let shortcuts = parsed("toggle_sidebar = \"ctrl+h\"\n");
        assert!(shortcuts.replace_in_file.is_empty());
        assert_eq!(shortcuts.toggle_sidebar, "ctrl+h");

        let older = parsed("quick_open = \"Ctrl+P\"\n");
        assert_eq!(older.replace_in_file, "Ctrl+H");
    }

    #[test]
    fn new_review_navigation_defaults_do_not_steal_existing_chords() {
        let shortcuts = parsed("quick_open = \"Alt+J\"\nfilter_files = \"Alt+Shift+Down\"\n");
        assert!(shortcuts.review_next_change.is_empty());
        assert!(shortcuts.review_next_unviewed.is_empty());
        assert_eq!(shortcuts.review_previous_change, "Alt+K");
    }

    #[test]
    fn tab_focus_default_yields_to_a_table_that_already_uses_ctrl_m() {
        let shortcuts = parsed("go_to_line = \"ctrl+m\"\n");
        assert!(shortcuts.toggle_tab_focus.is_empty());
        assert_eq!(shortcuts.go_to_line, "ctrl+m");

        let older = parsed("quick_open = \"Ctrl+P\"\n");
        assert_eq!(older.toggle_tab_focus, "Ctrl+M");
    }
    use super::*;

    /// A table written before the review actions existed may already give
    /// Alt+V (or an arrow chord) to something else; the review action then
    /// stays unbound instead of the whole table failing to validate.
    #[test]
    fn loading_an_older_table_unbinds_a_review_default_another_action_owns() {
        let directory = tempfile::tempdir().unwrap();
        let settings = directory.path().join("settings.toml");
        std::fs::write(
            settings.with_file_name("shortcuts.toml"),
            "quick_open = \"alt+v\"\nfilter_files = \"Alt+Down\"\n",
        )
        .unwrap();

        let shortcuts = load_shortcuts(&settings).unwrap().0;

        assert_eq!(shortcuts.quick_open, "alt+v");
        assert_eq!(shortcuts.review_toggle_viewed, "", "Alt+V is quick open's");
        assert_eq!(shortcuts.review_next_file, "", "Alt+Down filters files");
        assert_eq!(
            shortcuts.review_previous_file,
            EditorShortcuts::default().review_previous_file,
            "an unclaimed default is kept"
        );

        // Explicit keys are taken as written, conflicts and all, and
        // they claim their chord from the defaulted review keys.
        std::fs::write(
            settings.with_file_name("shortcuts.toml"),
            "quick_open = \"Alt+V\"\nreview_toggle_viewed = \"Alt+V\"\nreview_previous_file = \"Alt+Down\"\n",
        )
        .unwrap();
        let shortcuts = load_shortcuts(&settings).unwrap().0;
        assert_eq!(shortcuts.review_toggle_viewed, "Alt+V");
        assert_eq!(shortcuts.review_previous_file, "Alt+Down");
        assert_eq!(shortcuts.review_next_file, "", "Alt+Down was claimed");
    }

    /// A table that already gives Ctrl+G to another action keeps it there,
    /// and Go to line stays unbound until the reader picks a chord.
    #[test]
    fn go_to_line_gives_way_to_an_older_table_that_binds_ctrl_g() {
        let directory = tempfile::tempdir().unwrap();
        let settings = directory.path().join("settings.toml");
        std::fs::write(
            settings.with_file_name("shortcuts.toml"),
            "find_in_file = \"ctrl+g\"\n",
        )
        .unwrap();
        let shortcuts = load_shortcuts(&settings).unwrap().0;
        assert_eq!(shortcuts.find_in_file, "ctrl+g");
        assert_eq!(shortcuts.go_to_line, "");

        std::fs::write(
            settings.with_file_name("shortcuts.toml"),
            "find_in_file = \"Ctrl+F\"\n",
        )
        .unwrap();
        assert_eq!(load_shortcuts(&settings).unwrap().0.go_to_line, "Ctrl+G");
    }

    #[test]
    fn session_round_trip_preserves_order_selection_and_unusual_file_names() {
        let directory = tempfile::tempdir().unwrap();
        let settings = directory.path().join("settings.toml");
        let session = Session {
            paths: vec!["/project/z\nλ.txt".into(), "/project/a.txt".into()],
            active: Some(0),
            sidebar_open: false,
            expanded_directories: BTreeMap::from([(
                "/project".into(),
                vec!["src".into(), "src/nested".into()],
            )]),
            languages: vec![None, Some(DocumentLanguage::PlainText)],
            views: vec![
                Some(TabView {
                    editor: Some(EditorNavigation {
                        caret: cagents::model::EditorPosition {
                            line: 40,
                            column: 3,
                        },
                        selection: Some(cagents::model::EditorPosition {
                            line: 41,
                            column: 0,
                        }),
                        scroll_line: 30,
                        scroll_vertical: 2.5,
                        scroll_horizontal: 0.0,
                    }),
                    preview: false,
                    preview_scroll: None,
                    find: Some("needle".into()),
                }),
                Some(TabView {
                    editor: None,
                    preview: true,
                    preview_scroll: Some(384.5),
                    find: Some(String::new()),
                }),
            ],
            window: Some(WindowGeometry {
                width: 1024.0,
                height: 700.0,
                maximized: true,
            }),
        };
        save_session(&settings, &session).unwrap();
        assert_eq!(load_session(&settings).unwrap(), session);
        let previous_reader = std::fs::File::open(settings.with_file_name("session.json")).unwrap();
        let replacement = Session {
            paths: vec![session.paths[1].clone()],
            active: Some(0),
            sidebar_open: true,
            expanded_directories: BTreeMap::new(),
            ..Session::default()
        };
        save_session(&settings, &replacement).unwrap();
        assert_eq!(load_session(&settings).unwrap(), replacement);
        assert_eq!(
            serde_json::from_reader::<_, Session>(previous_reader).unwrap(),
            session
        );
    }

    #[test]
    fn a_language_this_build_does_not_know_keeps_the_session() {
        let session: Session = serde_json::from_str(
            r#"{"paths":["/a","/b","/c"],"active":0,"languages":["plain-text",null,"rst"]}"#,
        )
        .unwrap();
        assert_eq!(session.paths.len(), 3);
        assert_eq!(
            session.languages,
            vec![Some(DocumentLanguage::PlainText), None, None]
        );
    }

    #[test]
    fn legacy_session_paths_remain_strings_and_preserve_no_selection() {
        let document = r#"{"paths":["/project/z\nλ.txt","/project/a.txt"],"active":null}"#;
        let session: Session = serde_json::from_str(document).unwrap();
        assert_eq!(session.active, None);
        assert_eq!(
            session.paths,
            vec![PathBuf::from("/project/z\nλ.txt"), "/project/a.txt".into()]
        );
        let encoded = serde_json::to_value(&session).unwrap();
        assert_eq!(
            encoded["paths"],
            serde_json::from_str::<serde_json::Value>(document).unwrap()["paths"]
        );
        assert!(session.startup_paths(true).iter().all(|start| !start.focus));
    }

    #[test]
    fn raw_byte_session_paths_save_order_selection_and_atomic_replacement() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        let directory = tempfile::tempdir().unwrap();
        let settings = directory.path().join("settings.toml");
        let raw = directory
            .path()
            .join(OsString::from_vec(b"raw-\xff.txt".to_vec()));
        let normal = directory.path().join("normal.txt");
        let mut session = Session {
            paths: vec![normal.clone(), raw.clone()],
            active: Some(1),
            ..Session::default()
        };
        save_session(&settings, &session).unwrap();
        assert_eq!(load_session(&settings).unwrap(), session);
        let mut previous_reader =
            std::fs::File::open(settings.with_file_name("session.json")).unwrap();
        let document: serde_json::Value =
            serde_json::from_reader(previous_reader.try_clone().unwrap()).unwrap();
        assert_eq!(document["paths"][0], normal.to_str().unwrap());
        assert_eq!(
            document["paths"][1]["unix_bytes"],
            serde_json::json!(raw.as_os_str().as_encoded_bytes())
        );
        session.paths.swap(0, 1);
        session.active = None;
        save_session(&settings, &session).unwrap();
        assert_eq!(load_session(&settings).unwrap(), session);
        // A reader of the old inode still sees the complete prior snapshot.
        std::io::Seek::rewind(&mut previous_reader).unwrap();
        let previous: Session = serde_json::from_reader(previous_reader).unwrap();
        assert_eq!(previous.paths, vec![normal, raw]);
        assert_eq!(previous.active, Some(1));
    }

    #[test]
    fn invalid_session_paths_do_not_replace_a_saved_snapshot() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        let directory = tempfile::tempdir().unwrap();
        let settings = directory.path().join("settings.toml");
        let original = Session {
            paths: vec!["/project/a.txt".into()],
            active: Some(0),
            ..Session::default()
        };
        save_session(&settings, &original).unwrap();
        let invalid = Session {
            paths: vec![OsString::from_vec(b"bad\0path".to_vec()).into()],
            ..Session::default()
        };
        assert!(save_session(&settings, &invalid).is_err());
        assert_eq!(load_session(&settings).unwrap(), original);
    }

    #[test]
    fn malformed_session_paths_are_rejected() {
        for paths in [
            r#"[{"unix_bytes":[256]}]"#,
            r#"[{"unix_bytes":[0]}]"#,
            r#"["bad\u0000path"]"#,
            r#"[{"unix_bytes":[255],"extra":true}]"#,
        ] {
            assert!(
                serde_json::from_str::<Session>(&format!(r#"{{"paths":{paths},"active":null}}"#))
                    .is_err()
            );
        }
    }

    #[test]
    fn session_without_sidebar_state_restores_an_open_sidebar() {
        let directory = tempfile::tempdir().unwrap();
        let settings = directory.path().join("settings.toml");
        std::fs::write(
            settings.with_file_name("session.json"),
            r#"{"paths":[],"active":null}"#,
        )
        .unwrap();
        assert!(load_session(&settings).unwrap().sidebar_open);
    }

    #[test]
    fn a_tab_view_this_build_cannot_read_keeps_the_session() {
        let session: Session = serde_json::from_str(
            r#"{"paths":["/a","/b","/c"],"active":0,"views":[{"preview":true},{"editor":{"caret":"later"}},null],"window":{"width":900.0,"height":600.0}}"#,
        )
        .unwrap();
        assert_eq!(session.paths.len(), 3);
        assert_eq!(
            session.views,
            vec![
                Some(TabView {
                    editor: None,
                    preview: true,
                    ..TabView::default()
                }),
                None,
                None
            ]
        );
        // Corrupt preview_scroll or find types drop only that tab's view.
        let bad_fields: Session = serde_json::from_str(
            r#"{"paths":["/a","/b","/c"],"active":0,"views":[{"preview":true,"preview_scroll":482.5,"find":"needle"},{"preview":true,"preview_scroll":"not-a-number"},{"find":123}]}"#,
        )
        .unwrap();
        assert_eq!(
            bad_fields.views,
            vec![
                Some(TabView {
                    editor: None,
                    preview: true,
                    preview_scroll: Some(482.5),
                    find: Some("needle".into()),
                }),
                None,
                None,
            ]
        );
        // Unknown future fields inside TabView are ignored cleanly.
        let future: Session = serde_json::from_str(
            r#"{"paths":["/a"],"active":0,"views":[{"preview":true,"preview_scroll":120.0,"find":"","future_flag":true}]}"#,
        )
        .unwrap();
        assert_eq!(
            future.views,
            vec![Some(TabView {
                editor: None,
                preview: true,
                preview_scroll: Some(120.0),
                find: Some(String::new()),
            })]
        );
        // Sanitization guards against non-finite/non-positive scroll offsets,
        // control characters, and oversized Find queries on UTF-8 boundaries.
        assert_eq!(TabView::sanitize_preview_scroll(f32::NAN), None);
        assert_eq!(TabView::sanitize_preview_scroll(f32::INFINITY), None);
        assert_eq!(TabView::sanitize_preview_scroll(-12.0), None);
        assert_eq!(TabView::sanitize_preview_scroll(-0.0), None);
        assert_eq!(TabView::sanitize_preview_scroll(0.0), None);
        assert_eq!(TabView::sanitize_preview_scroll(245.5), Some(245.5));
        assert_eq!(TabView::sanitize_find_query("ab\ncd\r\0ef\t"), "abcdef");
        let long = "é".repeat(MAX_SAVED_FIND_BYTES);
        let sanitized = TabView::sanitize_find_query(&long);
        assert!(sanitized.len() <= MAX_SAVED_FIND_BYTES);
        assert!(sanitized.chars().all(|ch| ch == 'é'));
        // JSON has no infinity: such a size reads back as null.
        let unreadable: Session = serde_json::from_str(
            r#"{"paths":["/a"],"active":null,"window":{"width":null,"height":600.0}}"#,
        )
        .unwrap();
        assert_eq!((unreadable.paths.len(), unreadable.window), (1, None));
        let window = session.window.unwrap();
        assert!(!window.maximized);
        assert_eq!(window.size((720.0, 480.0)), Some((900.0, 600.0)));
        let tiny = WindowGeometry {
            width: 10.0,
            height: f32::INFINITY,
            maximized: false,
        };
        assert_eq!(tiny.size((720.0, 480.0)), None);
        assert_eq!(
            WindowGeometry {
                height: 1.0,
                ..tiny
            }
            .size((720.0, 480.0)),
            Some((720.0, 480.0))
        );
        // A list written as something else loses only that list.
        let odd: Session =
            serde_json::from_str(r#"{"paths":["/a"],"active":0,"views":5,"languages":"x"}"#)
                .unwrap();
        assert_eq!(odd.paths.len(), 1);
        assert!(odd.views.is_empty() && odd.languages.is_empty());
    }

    #[test]
    fn explicit_files_take_startup_focus_from_the_restored_tabs() {
        let session = Session {
            paths: vec!["/project/b".into(), "/project/a.txt".into()],
            active: Some(0),
            sidebar_open: true,
            expanded_directories: BTreeMap::new(),
            languages: vec![Some(DocumentLanguage::Markdown)],
            ..Session::default()
        };
        let start = |path: &str, focus, language| StartupPath {
            path: path.into(),
            focus,
            language,
            view: None,
        };
        assert_eq!(
            session.startup_paths(true),
            vec![
                start("/project/b", true, Some(DocumentLanguage::Markdown)),
                start("/project/a.txt", false, None),
            ],
        );
        assert_eq!(
            session.startup_paths(false),
            vec![
                start("/project/b", false, Some(DocumentLanguage::Markdown)),
                start("/project/a.txt", false, None),
            ],
        );
    }
}

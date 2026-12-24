//! Installed editor choices for native context menus. Discovery never runs in view.
use crate::sidebar::SidebarEditor;
use std::{
    borrow::Cow,
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[derive(Debug, Clone)]
pub struct Editor {
    pub choice: SidebarEditor,
    pub executable: PathBuf,
}

pub fn installed() -> Vec<Editor> {
    use std::os::unix::fs::PermissionsExt;
    let paths: Vec<_> = env::var_os("PATH")
        .map(|value| {
            env::split_paths(&value)
                .filter(|path| path.is_absolute())
                .collect()
        })
        .unwrap_or_default();
    let data = desktop_directories();
    let applications = application_directories();
    let mut editors: Vec<Editor> = Vec::new();
    for (id, name, binaries, desktops, fallback_icon) in [
        (
            "ceditor",
            "ceditor",
            &["ceditor"][..],
            &["io.github.cagents.ceditor.desktop"][..],
            "io.github.cagents.ceditor",
        ),
        (
            "code",
            "VS Code",
            &["code"][..],
            &["code.desktop", "visual-studio-code.desktop"][..],
            "visual-studio-code",
        ),
        (
            "codium",
            "VSCodium",
            &["codium"][..],
            &["codium.desktop", "vscodium.desktop"][..],
            "vscodium",
        ),
        (
            "cursor",
            "Cursor",
            &["cursor"][..],
            &["cursor.desktop"][..],
            "cursor",
        ),
        (
            "zed",
            "Zed",
            &["zed", "zeditor"][..],
            &["dev.zed.Zed.desktop", "zed.desktop"][..],
            "dev.zed.Zed",
        ),
        (
            "sublime",
            "Sublime Text",
            &["subl"][..],
            &["sublime_text.desktop", "sublime-text.desktop"][..],
            "sublime-text",
        ),
    ] {
        let executable = binaries
            .iter()
            .flat_map(|binary| paths.iter().map(move |path| path.join(binary)))
            .find(|path| {
                path.metadata().is_ok_and(|metadata| {
                    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
                })
            })
            .or_else(|| in_application(&applications, id));
        let executable = executable.or_else(|| {
            if id != "ceditor" {
                return None;
            }
            let sibling = crate::process::current_executable()
                .ok()?
                .parent()?
                .join("ceditor");
            sibling
                .metadata()
                .is_ok_and(|metadata| {
                    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
                })
                .then_some(sibling)
        });
        let Some(executable) = executable else {
            continue;
        };
        let icon = data
            .iter()
            .flat_map(|directory| desktops.iter().map(move |name| directory.join(name)))
            .find_map(|path| desktop_value(&path, "Icon"))
            .unwrap_or_else(|| fallback_icon.into());
        editors.push(Editor {
            choice: SidebarEditor {
                id: id.into(),
                name: name.into(),
                icon,
            },
            executable,
        });
    }
    editors
}

/// How `editor` draws beside its name. macOS has no icon theme to name one
/// from, so an editor there has the glyph for opening a file.
pub fn icon(editor: &SidebarEditor) -> cosmic::widget::icon::Handle {
    if Path::new(&editor.icon).is_absolute() {
        cosmic::widget::icon::from_path(PathBuf::from(&editor.icon))
    } else if cfg!(target_os = "macos") {
        crate::ui_controls::Icon::OpenFile.handle()
    } else {
        cosmic::widget::icon::from_name(editor.icon.as_str()).handle()
    }
}

/// Where macOS keeps applications; elsewhere there is no such place.
fn application_directories() -> Vec<PathBuf> {
    if !cfg!(target_os = "macos") {
        return Vec::new();
    }
    env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Applications"))
        .into_iter()
        .chain(["/Applications".into()])
        .collect()
}

/// The command line the editor `id` carries inside its macOS application. An
/// editor puts it on `PATH` only when asked to, so most never have.
fn in_application(applications: &[PathBuf], id: &str) -> Option<PathBuf> {
    let command = match id {
        "code" => "Visual Studio Code.app/Contents/Resources/app/bin/code",
        "codium" => "VSCodium.app/Contents/Resources/app/bin/codium",
        "cursor" => "Cursor.app/Contents/Resources/app/bin/cursor",
        "zed" => "Zed.app/Contents/MacOS/cli",
        "sublime" => "Sublime Text.app/Contents/SharedSupport/bin/subl",
        _ => return None,
    };
    applications
        .iter()
        .map(|directory| directory.join(command))
        .find(|path| path.is_file())
}

/// Where desktop entries are, the person's own first.
pub(crate) fn desktop_directories() -> Vec<PathBuf> {
    let mut directories = Vec::new();
    if let Some(home) = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
    {
        directories.push(home.join("applications"));
    }
    let data = env::var_os("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    directories.extend(
        env::split_paths(&data)
            .filter(|path| path.is_absolute())
            .map(|path| path.join("applications")),
    );
    directories
}

/// The value of `key` in the desktop entry at `path`, as it is written.
pub(crate) fn desktop_value(path: &Path, key: &str) -> Option<String> {
    use std::io::Read;
    let mut text = String::new();
    fs::File::open(path)
        .ok()?
        .take(1024 * 1024)
        .read_to_string(&mut text)
        .ok()?;
    let mut entry = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            entry = line == "[Desktop Entry]";
        }
        if entry
            && let Some((name, value)) = line.split_once('=')
            && name.trim_end() == key
        {
            let value = value.trim_start();
            if !value.is_empty() && !value.contains('\0') {
                return Some(value.into());
            }
        }
    }
    None
}

/// Where the caret sits in the file being opened, measured in every unit an
/// editor's command line counts columns in.
///
/// Lines are counted as VS Code and Zed count them in the saved text: `\n`,
/// `\r\n` and a lone `\r` each end one. Neither the built-in editor's lines
/// nor [`crate::lsp`]'s are quite that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caret {
    /// Zero-based.
    line: u32,
    /// What precedes the caret on its line, in Unicode scalars.
    scalars: u32,
    /// The same, in UTF-16 code units.
    utf16: u32,
}

impl Caret {
    /// The caret on zero-based `line`, after `before`: the line's text up to
    /// the caret.
    #[must_use]
    pub fn new(line: u32, before: &str) -> Self {
        let count = |units: usize| u32::try_from(units).unwrap_or(u32::MAX);
        Self {
            line,
            scalars: count(before.chars().count()),
            utf16: count(before.encode_utf16().count()),
        }
    }

    /// What follows a path to put the caret here: `:line:column`, 1-based.
    fn suffix(self, unit: Unit) -> String {
        let column = match unit {
            Unit::Utf16 => self.utf16,
            Unit::Scalars => self.scalars,
        };
        format!(
            ":{}:{}",
            self.line.saturating_add(1),
            column.saturating_add(1)
        )
    }
}

/// How an editor's command line is told where to put the caret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Syntax {
    /// `-g path:line:column`. `-g` is a boolean flag that makes every path
    /// argument, including those after `--`, carry a position.
    Goto,
    /// `path:line:column`.
    Suffix,
}

/// What a column counts.
#[derive(Debug, Clone, Copy)]
enum Unit {
    Utf16,
    Scalars,
}

/// The position syntax of the editor `id` names, if its command line has one.
///
/// Both numbers are 1-based in every syntax here.
fn position_syntax(id: &str) -> Option<(Syntax, Unit)> {
    match id {
        // `code --help`: `-g --goto <file:line[:character]>`. The column
        // becomes a Monaco `startColumn`, which indexes the line's UTF-16
        // string. Cursor and VSCodium inherit VS Code's command line.
        "code" | "codium" | "cursor" => Some((Syntax::Goto, Unit::Utf16)),
        // Zed's CLI parses `path:row:column` and, since zed-industries/zed
        // #51238 (March 2026), walks `column - 1` characters along the row
        // through `point_from_external_input`. Releases before it read the
        // column as a byte offset, which agrees only on ASCII lines.
        "zed" => Some((Syntax::Suffix, Unit::Scalars)),
        // `subl --help`: "Filenames may be given a :line or :line:column
        // suffix". Sublime Text counts columns in Unicode characters.
        "sublime" => Some((Syntax::Suffix, Unit::Scalars)),
        // ceditor has no position argument; anything else is unknown.
        _ => None,
    }
}

/// The arguments that open `path` in the editor `id` names, at `caret` when
/// that editor's command line can take a position.
///
/// The path is always one argv value after `--`, so neither a shell nor the
/// editor's option parser ever reads it.
fn arguments(id: &str, path: &Path, caret: Option<Caret>) -> Vec<OsString> {
    let positioned = caret
        .zip(position_syntax(id))
        .and_then(|(caret, (syntax, unit))| {
            let text = path.to_str()?;
            // The editor reads the position back out of the argument: VS Code
            // takes every `:`-separated number in the whole path, and Zed
            // reads both `name:row:column` and `name(row,column)` from the
            // file name. A path that already has those characters would be
            // cut in the wrong place, and opening at the top is better than
            // opening the wrong file.
            if text.contains(':') || (syntax == Syntax::Suffix && text.contains('(')) {
                return None;
            }
            Some((syntax, format!("{text}{}", caret.suffix(unit))))
        });
    match positioned {
        Some((Syntax::Goto, target)) => vec!["-g".into(), "--".into(), target.into()],
        Some((Syntax::Suffix, target)) => vec!["--".into(), target.into()],
        None => vec!["--".into(), path.into()],
    }
}

/// What an editor opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Item {
    Folder,
    /// A file, at a caret where one is known.
    File(Option<Caret>),
}

impl Item {
    const fn caret(self) -> Option<Caret> {
        match self {
            Self::Folder => None,
            Self::File(caret) => caret,
        }
    }
}

/// Whether the editor `id` names opens another computer's files itself, over
/// SSH: VS Code and its relatives through an extension, and Zed on its own.
pub fn opens_over_ssh(id: &str) -> bool {
    matches!(id, "code" | "codium" | "cursor" | "zed")
}

/// An SSH destination as `ssh` reads it: `[user@]host`, or the same as an
/// `ssh://` address, which can also name a port.
#[derive(Debug, PartialEq, Eq)]
struct Destination<'a> {
    user: Option<Cow<'a, str>>,
    /// Without the brackets an address puts around an IPv6 one.
    host: &'a str,
    port: Option<u16>,
}

impl<'a> Destination<'a> {
    fn of(destination: &'a str) -> Self {
        let address = destination.strip_prefix("ssh://");
        let rest = address.map_or(destination, |address| address.trim_end_matches('/'));
        let (user, host) = rest
            .rsplit_once('@')
            .map_or((None, rest), |(user, host)| (Some(user), host));
        // SSH decodes an address's user, and takes any other as it is.
        let user = user.map(|user| match address {
            Some(_) => unescaped(user),
            None => user.into(),
        });
        let (host, port) = address
            .and_then(|_| host.rsplit_once(':'))
            .and_then(|(name, port)| Some((name, Some(port.parse().ok()?))))
            .unwrap_or((host, None));
        let host = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host);
        Self { user, host, port }
    }

    /// The authority Remote - SSH resolves: the destination where it can
    /// stand in an address as it is, else its hexadecimal JSON form. An
    /// address loses capitals, and SSH configuration tells them apart.
    fn vscode(&self) -> String {
        let plain = |text: &str| {
            text.bytes()
                .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'_'))
        };
        let Self { host, port, .. } = *self;
        let user = self.user.as_deref();
        if port.is_none() && plain(host) && user.is_none_or(plain) {
            return user.map_or_else(|| host.to_owned(), |user| format!("{user}@{host}"));
        }
        let mut encoded = serde_json::Map::from_iter([("hostName".to_owned(), host.into())]);
        if let Some(user) = user {
            encoded.insert("user".into(), user.into());
        }
        if let Some(port) = port {
            encoded.insert("port".into(), port.into());
        }
        serde_json::Value::Object(encoded)
            .to_string()
            .bytes()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn zed(&self) -> String {
        let user = self
            .user
            .as_deref()
            .map_or_else(String::new, |user| format!("{}@", escaped(user)));
        let port = self
            .port
            .map_or_else(String::new, |port| format!(":{port}"));
        if self.host.contains(':') {
            format!("{user}[{}]{port}", self.host)
        } else {
            format!("{user}{}{port}", self.host)
        }
    }
}

/// `text` with each `%XX` as the byte it stands for, or as it is where that
/// makes no text.
fn unescaped(text: &str) -> Cow<'_, str> {
    let digit = |byte: Option<&u8>| char::from(*byte?).to_digit(16);
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        let escape = (byte == b'%')
            .then(|| digit(bytes.get(at + 1)).zip(digit(bytes.get(at + 2))))
            .flatten()
            .and_then(|(high, low)| u8::try_from(high * 16 + low).ok());
        decoded.push(escape.unwrap_or(byte));
        at += if escape.is_some() { 3 } else { 1 };
    }
    String::from_utf8(decoded).map_or(Cow::Borrowed(text), Cow::Owned)
}

/// `text` as a path in an address, where only slashes keep their meaning.
fn escaped(text: &str) -> String {
    use std::fmt::Write as _;
    text.bytes().fold(String::new(), |mut out, byte| {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
        out
    })
}

/// The arguments that open `path` on the computer SSH calls `destination` in
/// the editor `id` names, or `None` when that editor can't.
fn remote_arguments(id: &str, destination: &str, path: &Path, item: Item) -> Option<Vec<OsString>> {
    // An address holds text only.
    let text = path.to_str().filter(|_| opens_over_ssh(id))?;
    let destination = Destination::of(destination);
    let position = item
        .caret()
        .zip(position_syntax(id))
        .filter(|_| !text.contains([':', '(']))
        .map(|(caret, (_, unit))| caret.suffix(unit));
    let (syntax, position) = (position.is_some(), position.unwrap_or_default());
    let path = escaped(text);
    if id == "zed" {
        let address = format!("ssh://{}{path}{position}", destination.zed());
        return Some(vec!["--".into(), address.into()]);
    }
    let kind = match item {
        Item::Folder => "--folder-uri",
        Item::File(_) => "--file-uri",
    };
    let address = format!(
        "vscode-remote://ssh-remote+{}{path}{position}",
        destination.vscode()
    );
    let mut arguments: Vec<OsString> = vec![kind.into(), address.into()];
    if syntax {
        arguments.insert(0, "-g".into());
    }
    Some(arguments)
}

/// Launch a previously discovered editor on `path`, which is on the computer
/// SSH calls `destination`. The editor connects to it on its own.
pub fn launch_over_ssh(
    editor: &Editor,
    destination: &str,
    path: &Path,
    item: Item,
) -> Result<(), String> {
    if path.to_str().is_none() {
        return Err(format!(
            "{} can't be opened on another computer: its name isn't valid text.",
            path.display()
        ));
    }
    let arguments = remote_arguments(&editor.choice.id, destination, path, item)
        .filter(|_| path.is_absolute())
        .ok_or_else(|| {
            format!(
                "{} can't open {} on another computer.",
                editor.choice.name,
                path.display()
            )
        })?;
    let mut command = Command::new(&editor.executable);
    command.args(arguments);
    spawn(command, editor, path)
}

/// Launch a previously discovered editor, passing paths as a single argv value.
pub fn launch(editor: &Editor, path: &Path, item: Item) -> Result<(), String> {
    if !path.is_absolute() || !path.exists() {
        return Err("The selected file or directory is unavailable.".into());
    }
    let mut command = Command::new(&editor.executable);
    command
        .args(arguments(&editor.choice.id, path, item.caret()))
        .current_dir(if path.is_file() {
            path.parent().unwrap_or(path)
        } else {
            path
        });
    spawn(command, editor, path)
}

fn spawn(mut command: Command, editor: &Editor, path: &Path) -> Result<(), String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| {
            format!(
                "Could not open {} in {}: {error}",
                path.display(),
                editor.choice.name
            )
        })?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATH: &str = "/work/src/main.rs";

    #[test]
    fn an_editor_never_put_on_path_is_found_in_its_application() {
        let root = tempfile::tempdir().unwrap();
        let mine = root.path().join("mine");
        let shared = root.path().join("shared");
        let code = "Visual Studio Code.app/Contents/Resources/app/bin/code";
        for directory in [&mine, &shared] {
            let command = directory.join(code);
            fs::create_dir_all(command.parent().unwrap()).unwrap();
            fs::write(command, "").unwrap();
        }
        let applications = [mine.clone(), shared];
        assert_eq!(in_application(&applications, "code"), Some(mine.join(code)));
        assert_eq!(in_application(&applications, "zed"), None);
        assert_eq!(in_application(&applications, "ceditor"), None);
    }

    fn argv(id: &str, path: &str, caret: Option<Caret>) -> Vec<String> {
        arguments(id, Path::new(path), caret)
            .into_iter()
            .map(|argument| argument.into_string().unwrap())
            .collect()
    }

    #[test]
    fn a_caret_is_measured_in_every_unit_an_editor_counts() {
        // One scalar of each UTF-8 length, the last outside the Basic
        // Multilingual Plane and so two UTF-16 units.
        let caret = Caret::new(119, "aé→😀");
        assert_eq!(
            caret,
            Caret {
                line: 119,
                scalars: 4,
                utf16: 5,
            }
        );
        assert_eq!(
            Caret::new(0, ""),
            Caret {
                line: 0,
                scalars: 0,
                utf16: 0,
            }
        );
    }

    #[test]
    fn known_editors_open_at_the_caret_in_their_own_syntax() {
        // Line 120, column 8 as a reader counts them.
        let caret = Some(Caret::new(119, "let x ="));
        for id in ["code", "codium", "cursor"] {
            assert_eq!(
                argv(id, PATH, caret),
                ["-g", "--", "/work/src/main.rs:120:8"],
                "{id}"
            );
        }
        for id in ["zed", "sublime"] {
            assert_eq!(
                argv(id, PATH, caret),
                ["--", "/work/src/main.rs:120:8"],
                "{id}"
            );
        }
    }

    #[test]
    fn each_editor_gets_the_column_in_the_unit_it_counts() {
        let caret = Some(Caret::new(0, "aé→😀"));
        // VS Code columns index the line's UTF-16 string, while Zed and
        // Sublime Text count Unicode characters; all are 1-based.
        assert_eq!(argv("code", PATH, caret)[2], "/work/src/main.rs:1:6");
        assert_eq!(argv("zed", PATH, caret)[1], "/work/src/main.rs:1:5");
        assert_eq!(argv("sublime", PATH, caret)[1], "/work/src/main.rs:1:5");
    }

    #[test]
    fn editors_without_a_position_syntax_or_a_caret_get_the_plain_path() {
        let caret = Some(Caret::new(119, "let x ="));
        for id in ["ceditor", "unknown"] {
            assert_eq!(argv(id, PATH, caret), ["--", PATH], "{id}");
        }
        for id in ["code", "zed", "sublime", "ceditor"] {
            assert_eq!(argv(id, PATH, None), ["--", PATH], "{id}");
        }
    }

    /// Each editor reads the position back out of the argument by splitting
    /// on `:` (VS Code splits the whole path, Zed the file name) and Zed also
    /// reads `name(row,column)`, so a path that already has those characters
    /// would be cut in the wrong place. It opens at the top instead.
    #[test]
    fn a_path_the_editor_would_misread_opens_without_a_position() {
        let caret = Some(Caret::new(119, "let x ="));
        for id in ["code", "zed", "sublime"] {
            assert_eq!(
                argv(id, "/work/notes:5", caret),
                ["--", "/work/notes:5"],
                "{id}"
            );
        }
        for id in ["zed", "sublime"] {
            assert_eq!(
                argv(id, "/work/copy (1).md", caret),
                ["--", "/work/copy (1).md"],
                "{id}"
            );
        }
        assert_eq!(
            argv("code", "/work/copy (1).md", caret),
            ["-g", "--", "/work/copy (1).md:120:8"],
            "VS Code reads only colons"
        );
    }

    fn remote(id: &str, destination: &str, path: &str, item: Item) -> Vec<String> {
        remote_arguments(id, destination, Path::new(path), item)
            .unwrap()
            .into_iter()
            .map(|argument| argument.into_string().unwrap())
            .collect()
    }

    #[test]
    fn editors_open_another_computers_files_over_ssh() {
        let file = Item::File(Some(Caret::new(119, "let x =")));
        for id in ["code", "codium", "cursor"] {
            assert_eq!(
                remote(id, "me@build-host", PATH, file),
                [
                    "-g",
                    "--file-uri",
                    "vscode-remote://ssh-remote+me@build-host/work/src/main.rs:120:8"
                ],
                "{id}"
            );
            assert_eq!(
                remote(id, "build-host", "/srv/my project", Item::Folder),
                [
                    "--folder-uri",
                    "vscode-remote://ssh-remote+build-host/srv/my%20project"
                ],
                "{id}"
            );
        }
        assert_eq!(
            remote("zed", "ssh://me@build-host:2222", PATH, file),
            ["--", "ssh://me@build-host:2222/work/src/main.rs:120:8"]
        );
        // A name with its own colon is only part of the path.
        assert_eq!(
            remote("code", "build-host", "/work/notes:5", file),
            [
                "--file-uri",
                "vscode-remote://ssh-remote+build-host/work/notes%3A5"
            ]
        );
        assert_eq!(
            remote("zed", "me@::1", "/srv/100% #1?", Item::Folder),
            ["--", "ssh://me@[::1]/srv/100%25%20%231%3F"]
        );
        for id in ["ceditor", "sublime"] {
            assert_eq!(
                remote_arguments(id, "build-host", Path::new(PATH), file),
                None,
                "{id}"
            );
        }
    }

    #[test]
    fn a_destination_an_address_would_change_is_encoded() {
        let encoded = |destination| {
            let authority = Destination::of(destination).vscode();
            let bytes = authority
                .as_bytes()
                .chunks(2)
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                .collect::<Vec<_>>();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        };
        assert_eq!(
            encoded("Build-Host"),
            serde_json::json!({ "hostName": "Build-Host" })
        );
        assert_eq!(
            encoded("ssh://me@build-host:2222"),
            serde_json::json!({ "hostName": "build-host", "user": "me", "port": 2222 })
        );
        assert_eq!(
            encoded("ssh://me%40work@[::1]"),
            serde_json::json!({ "hostName": "::1", "user": "me@work" })
        );
        assert_eq!(
            Destination::of("ssh://me%40work@build-host").zed(),
            "me%40work@build-host"
        );
    }

    #[test]
    fn a_path_that_is_not_utf8_opens_without_a_position() {
        use std::os::unix::ffi::OsStrExt;
        let path = Path::new(std::ffi::OsStr::from_bytes(b"/work/\xff.rs"));
        assert_eq!(
            remote_arguments("code", "build-host", path, Item::File(None)),
            None
        );
        let caret = Some(Caret::new(119, "let x ="));
        for id in ["code", "zed", "sublime"] {
            assert_eq!(
                arguments(id, path, caret),
                [OsString::from("--"), path.as_os_str().to_owned()],
                "{id}"
            );
        }
    }
}

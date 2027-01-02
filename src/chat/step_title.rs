//! What a step of a conversation says it did, as its row and its group's
//! summary name it: "Read src/report.rs", "Searched for foo in src", "Ran
//! cargo test", "Edited 2 files".
//!
//! The desktop's transcript and the phone's are told from this one place,
//! so the two never name the same step differently. Nothing here draws: it
//! reads a step's content, the reading of its shell command and the title
//! of its tool call, and the directories the conversation runs in.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use super::command_reading::{self, Kind, Reading};
use super::tool_title::{Title, verb};
use super::{ChangeKind, CommandAction, ItemContent, ToolStatus};

/// The one-line summary a collapsed step shows.
///
/// This is the difference between a transcript that says `read · Completed` and
/// one that says `Read src/app.rs`. The provider's own label wins when it has
/// one, because the provider knows what it was doing; the fallbacks exist so an
/// adapter that cannot supply a label still produces something a reader can act
/// on rather than the word "Tool".
pub fn step_label(content: &ItemContent) -> Cow<'_, str> {
    Cow::Borrowed(match content {
        ItemContent::Text { .. } => "Thinking",
        ItemContent::Command {
            label,
            command,
            action,
            ..
        } => {
            if *action == CommandAction::Run {
                // What ran is the command, past what only sets it up. A
                // provider's description of it ("Run tests for module 295")
                // reads as a second verb after "Ran", and it is not what a
                // reader scanning for the command that failed is looking for;
                // the open step shows it.
                //
                // Until either arrives, as while the model writes the call,
                // it is a command all the same.
                match (command.trim().is_empty(), label.trim().is_empty()) {
                    (false, _) => {
                        let shown = command_reading::read(command).shown;
                        return Cow::Owned(first_line(&shown).to_owned());
                    }
                    (true, false) => first_line(label),
                    (true, true) => "a command",
                }
            } else if label.is_empty() && command.trim().is_empty() {
                // What a read, search or listing acts on has not arrived.
                match action {
                    CommandAction::Read => "a file",
                    _ => "files",
                }
            } else if label.is_empty() {
                first_line(command)
            } else if label == command {
                // Built-in reads/searches carry the exact target in both
                // fields. A filename or pattern may itself start with a verb.
                label
            } else {
                target(*action, label)
            }
        }
        ItemContent::Changes { changes, status } => match changes.as_slice() {
            // An edit whose input is still arriving: what it changes, and so
            // whether it adds or edits a file, is not known yet.
            [] if *status == ToolStatus::Running => "Preparing an edit",
            // One that ended without describing its change still edited,
            // or tried to edit, something.
            [] => "a file",
            [single] => single.path.as_str(),
            changes => return Cow::Owned(format!("{} files", changes.len())),
        },
        ItemContent::WebSearch { query, .. } => query.as_str(),
        // Its input is not read here: a row's title is formed once, with
        // its presentation (see `step_title`).
        ItemContent::Tool { name, .. } => return Cow::Owned(Title::unread(name).label),
        ItemContent::Image { description, .. } => description.as_str(),
        // As `chat::delivery_heading` has it, less a named sender's summary.
        ItemContent::Delivery { from, summary, .. } => {
            if !from.is_empty() {
                from.as_str()
            } else if !summary.is_empty() {
                summary.as_str()
            } else {
                // Its address is the provider's, not a name the reader knows.
                "Another agent"
            }
        }
    })
}

/// A command's label without the verb transcripts once stored in it.
///
/// Adapters used to write `Read src/app.rs` and `Search TODO`, which the verb
/// in front of every step turned into "Read Read src/app.rs". They write the
/// target alone now, and a transcript stored before that still holds the old
/// form, so the word is taken off here. Exact command targets are preserved
/// before this fallback; a distinct summary still lacks metadata to distinguish
/// a verb from a target name.
fn target(action: CommandAction, label: &str) -> &str {
    let stored = match action {
        CommandAction::Read => "Read ",
        CommandAction::Search => "Search ",
        CommandAction::List => "List ",
        CommandAction::Run => return label,
    };
    match label.strip_prefix(stored) {
        Some(target) if !target.is_empty() => target,
        _ => label,
    }
}

/// A step's verb and label together. A plain tool call's are its `title`,
/// formed once from its input when the call changed; nothing here reads the
/// input, so a row drawn before its title is formed names its tool alone.
pub fn step_title<'a>(
    content: &'a ItemContent,
    title: Option<&'a Title>,
) -> (&'static str, Cow<'a, str>) {
    match (content, title) {
        (ItemContent::Tool { .. }, Some(title)) => (title.verb, Cow::Borrowed(&title.label)),
        (content, _) => (step_verb(content), step_label(content)),
    }
}

/// What a shell command's row says it did: read a file, searched, listed a
/// directory, or ran something, rather than the script that did it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    pub verb: &'static str,
    pub label: String,
    /// Whether the label is the path of the one file the command read,
    /// which a row shows by its last components.
    pub path: bool,
    /// The full absolute path of that file when known, for hover tooltips.
    pub full_path: Option<String>,
}

impl Said {
    pub fn line(&self) -> String {
        if self.verb.is_empty() {
            return self.label.clone();
        }
        format!("{} {}", self.verb, self.label)
    }
}

/// How a row tells a shell command, from its reading: `shown` names a path
/// the command wrote, as the row places it.
///
/// `moved` is where a leading `cd` went, as the row names it, when that is
/// not where the command would have run anyway: a command, or a search or
/// listing that names no path, says it ran there.
pub fn command_said(
    reading: &Reading,
    status: ToolStatus,
    shown: &dyn Fn(&str) -> String,
    moved: Option<&str>,
) -> Said {
    let said = |verb: &'static str, label: String, path: bool| Said {
        verb,
        label,
        path,
        full_path: None,
    };
    let here = |path: &Option<String>| {
        path.as_deref()
            .is_none_or(|path| matches!(path, "." | "./"))
    };
    let ran = |verb: &'static str| {
        let mut label = first_line(&reading.shown).to_owned();
        if let Some(moved) = moved {
            label.push_str(&format!(" in {moved}"));
        }
        said(verb, label, false)
    };
    match &reading.kind {
        // A refused command never ran; one that failed or was stopped did,
        // and its exit code says how it ended.
        Kind::Run if status == ToolStatus::Denied => ran("Tried to run"),
        Kind::Run => ran(verb("Running", "Ran", "Ran").said(status)),
        Kind::Read(files) => {
            let read = verb("Reading", "Read", "Tried to read").said(status);
            match files.as_slice() {
                [file] => said(read, shown(file), true),
                files => said(
                    read,
                    files
                        .iter()
                        .map(|file| file_name(file))
                        .collect::<Vec<_>>()
                        .join(", "),
                    false,
                ),
            }
        }
        Kind::Search { query, path } => {
            let searched = verb("Searching", "Searched", "Tried to search").said(status);
            let mut label = format!("for {query}");
            let place = if here(path) {
                moved.map(str::to_owned)
            } else {
                path.as_deref().map(shown)
            };
            if let Some(place) = place {
                label.push_str(&format!(" in {place}"));
            }
            said(searched, label, false)
        }
        Kind::List(path) => {
            let listed = verb("Listing", "Listed", "Tried to list").said(status);
            let place = if here(path) {
                moved.map(str::to_owned)
            } else {
                path.as_deref().map(shown)
            };
            said(listed, place.unwrap_or_else(|| "files".to_owned()), false)
        }
    }
}

/// A path's last component, which is how a row naming several files tells
/// them apart.
fn file_name(path: &str) -> &str {
    let path = path.trim_end_matches('/');
    path.rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(path)
}

/// Whether a step's label is the path of the one file it acted on, which a
/// row shows by its last components; which the desktop's step row draws
/// by them.
pub fn names_path(content: &ItemContent, title: Option<&Title>) -> bool {
    match content {
        ItemContent::Changes { changes, .. } => changes.len() == 1,
        // A read or directory listing is labelled with the path it acted on,
        // whether that is also the command (a built-in read), beside a shell
        // command (Codex), or stored as "Read <file>"; one with no label shows
        // its command.
        ItemContent::Command {
            action: CommandAction::Read | CommandAction::List,
            label,
            ..
        } => !label.is_empty(),
        ItemContent::Tool { .. } => title.is_some_and(|title| title.path),
        _ => false,
    }
}

/// The file an edit's `path` names, as one key whether it is named
/// relative to `directory`, the conversation's folder, or in full within
/// it: relative to the folder there, and as written elsewhere, without `.`
/// or repeated separators. A `..` is kept, as the host keeps it, since a
/// link before it decides where it leads. A path already in that form, as
/// most are, is borrowed.
pub fn edited_file<'a>(path: &'a str, directory: &Path) -> Cow<'a, str> {
    use std::path::Component;
    let named = Path::new(path);
    let within = named
        .is_absolute()
        .then(|| named.strip_prefix(directory).ok())
        .flatten()
        .unwrap_or(named);
    let parts = || {
        within
            .components()
            .filter(|part| !matches!(part, Component::CurDir | Component::RootDir))
    };
    // A path is its own key where its text is just its parts, one
    // separator apart.
    let text = within.to_str().unwrap_or(path);
    let written = text.strip_prefix('/').unwrap_or(text);
    if written
        .split('/')
        .eq(parts().map(|part| part.as_os_str().to_str().unwrap_or_default()))
    {
        return Cow::Borrowed(text);
    }
    let mut key = String::with_capacity(text.len());
    if within.has_root() {
        key.push('/');
    }
    for (index, part) in parts().enumerate() {
        if index > 0 {
            key.push('/');
        }
        key.push_str(&part.as_os_str().to_string_lossy());
    }
    Cow::Owned(key)
}

/// A path as a step row shows it: relative to the working directory when it
/// is inside it, as the agent itself would name it, and otherwise from
/// `home`, the home directory of the computer the agent runs on, or the
/// root, so it still reads as lying outside.
///
/// An absolute path is read as written, without resolving links, but with
/// `.`, `..` and repeated separators taken out, so `/work/../etc/x` is not
/// shown as though it lay in `/work`.
pub fn shown_path<'a>(
    path: &'a str,
    working_directory: &Path,
    home: Option<&Path>,
) -> Cow<'a, str> {
    if !path.starts_with('/') {
        return Cow::Borrowed(path);
    }
    let path = lexical(Path::new(path));
    let root = lexical(working_directory);
    // Relative to the root itself, every path would lose the slash that
    // says where it lies.
    let inside = root.parent().is_some() && working_directory.is_absolute();
    match path.strip_prefix(&root) {
        Ok(relative) if inside && !relative.as_os_str().is_empty() => {
            Cow::Owned(relative.to_string_lossy().into_owned())
        }
        _ => Cow::Owned(path_from_home(&path, home).into_owned()),
    }
}

/// `path` as a clean absolute path, resolved against `working_directory` (or
/// `home` when written from `~`), without touching the filesystem. Returns
/// `None` when `path` is empty or relative to a non-absolute directory.
pub fn full_path(path: &str, working_directory: &Path, home: Option<&Path>) -> Option<String> {
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    let joined = if let Some(rest) = path.strip_prefix("~/") {
        home?.join(rest)
    } else if path == "~" {
        home?.to_path_buf()
    } else if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else if working_directory.is_absolute() {
        working_directory.join(path)
    } else {
        return None;
    };
    let normal = lexical(&joined);
    normal
        .is_absolute()
        .then(|| normal.to_string_lossy().into_owned())
}

/// `command` with `directory/` taken off the paths it writes in full, where
/// a path starts: at the start, after a space or a quote, or after `=`, so
/// `/mnt/backup/home/me/repo/x` keeps its whole path. `None` when it names
/// no path there.
pub fn relative_command(command: &str, directory: &Path) -> Option<String> {
    let prefix = directory.to_str().filter(|prefix| prefix.len() > 1)?;
    let prefix = format!("{}/", prefix.trim_end_matches('/'));
    let mut shown = String::with_capacity(command.len());
    let mut rest = command;
    let mut changed = false;
    while let Some(at) = rest.find(&prefix) {
        let (before, after) = rest.split_at(at);
        shown.push_str(before);
        let path = &after[prefix.len()..];
        let starts = shown.chars().next_back().is_none_or(|before| {
            before.is_whitespace() || matches!(before, '\'' | '"' | '=' | '(')
        });
        // What follows is a path in the directory, not the directory itself
        // or the quote that closes it.
        let names = path
            .chars()
            .next()
            .is_some_and(|next| !next.is_whitespace() && !matches!(next, '\'' | '"'));
        if starts && names {
            changed = true;
        } else {
            shown.push_str(&prefix);
        }
        rest = path;
    }
    shown.push_str(rest);
    changed.then_some(shown)
}

/// Where a command ran, as its caption shows it, or `None` when it ran in the
/// conversation's own directory, where commands run unless they say
/// otherwise. Naming that directory on every command would repeat one long
/// path down the whole conversation.
pub fn command_directory<'a>(
    working_directory: &'a str,
    conversation_directory: &Path,
    home: Option<&Path>,
) -> Option<Cow<'a, str>> {
    (!working_directory.is_empty()
        && lexical(Path::new(working_directory)) != lexical(conversation_directory))
    .then(|| shown_path(working_directory, conversation_directory, home))
}

/// `path` with `.`, `..` and repeated separators taken out, as written.
fn lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut normal = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match normal.components().next_back() {
                Some(Component::Normal(_)) => {
                    normal.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                None | Some(Component::ParentDir | Component::CurDir) => {
                    normal.push(component);
                }
            },
            component => normal.push(component),
        }
    }
    normal
}

/// The verb a step is introduced with, kept separate from its target so the two
/// can be typeset differently.
pub fn step_verb(content: &ItemContent) -> &'static str {
    match content {
        ItemContent::Text { .. } => "",
        // A step says what it is doing while it runs, and what it tried
        // when it did not happen; its status says why.
        // A command never known at all, cut off or stopped while the model
        // wrote it, is not known to have run.
        ItemContent::Command {
            action: CommandAction::Run,
            label,
            command,
            status,
            ..
        } if command.trim().is_empty() && label.trim().is_empty() => {
            verb("Running", "Ran", "Tried to run").said(*status)
        }
        ItemContent::Command { action, status, .. } => match action {
            CommandAction::Read => verb("Reading", "Read", "Tried to read"),
            CommandAction::Search => verb("Searching", "Searched", "Tried to search"),
            CommandAction::List => verb("Listing", "Listed", "Tried to list"),
            // A command that failed or was stopped did run, and its exit
            // code says how it ended; only a refused one never ran.
            CommandAction::Run if *status == ToolStatus::Denied => {
                return "Tried to run";
            }
            CommandAction::Run => verb("Running", "Ran", "Ran"),
        }
        .said(*status),
        ItemContent::Changes { changes, status } => match changes.as_slice() {
            // An edit whose input is still arriving names no verb yet.
            [] if *status == ToolStatus::Running => return "",
            [single] => match single.kind {
                ChangeKind::Added => verb("Adding", "Added", "Tried to add"),
                ChangeKind::Deleted => verb("Deleting", "Deleted", "Tried to delete"),
                ChangeKind::Updated => verb("Editing", "Edited", "Tried to edit"),
                ChangeKind::Renamed { .. } => verb("Renaming", "Renamed", "Tried to rename"),
            },
            _ => verb("Editing", "Edited", "Tried to edit"),
        }
        .said(*status),
        // A search reported before its query, as Codex can, says only that
        // it searched rather than leaving "for" without what followed it.
        ItemContent::WebSearch { query, .. } if query.trim().is_empty() => "Searched the web",
        ItemContent::WebSearch { .. } => "Searched the web for",
        ItemContent::Tool { .. } => "",
        ItemContent::Image { .. } => "Viewed",
        ItemContent::Delivery { from, summary, .. } if from.is_empty() && !summary.is_empty() => "",
        ItemContent::Delivery { kind, .. } => kind.verb(),
    }
}

/// A command's first line, which is what a label should show when a provider
/// offered none. A heredoc or a multi-line pipeline would otherwise push the
/// whole script into a one-line summary.
pub fn first_line(command: &str) -> &str {
    first_line_of(command)
}

/// The longest summary a group of one step keeps. The strip draws it on one
/// line and cuts it to the pane; this only bounds the text shaped for that,
/// as a one-line script can run to thousands of characters.
pub const SUMMARY_LIMIT: usize = 240;

/// A single step's summary, on one line and bounded for the strip.
/// The fade handles visual overflow; no ellipsis is injected into the text.
/// Full command text remains available in the open step.
pub fn headline(summary: String) -> String {
    let line = first_line_of(&summary);
    if line.len() == summary.len() && line.chars().count() <= SUMMARY_LIMIT {
        return summary;
    }
    line.chars().take(SUMMARY_LIMIT).collect()
}

fn first_line_of(command: &str) -> &str {
    let line = command.trim();
    match line.find('\n') {
        Some(end) => line[..end].trim_end(),
        None => line,
    }
}

/// This computer's home directory, from which its agents' `~` and the paths
/// a row shows outside the conversation's directory are written.
pub fn local_home() -> Option<&'static Path> {
    static HOME: std::sync::LazyLock<Option<PathBuf>> = std::sync::LazyLock::new(|| {
        directories::UserDirs::new().map(|dirs| dirs.home_dir().to_owned())
    });
    HOME.as_deref()
}

/// `path` with `home`, when it lies inside it, written as `~`.
pub fn path_from_home<'a>(path: &'a Path, home: Option<&Path>) -> Cow<'a, str> {
    let relative = home
        .and_then(|home| path.strip_prefix(home).ok())
        .filter(|relative| !relative.as_os_str().is_empty());
    match relative {
        Some(relative) => Cow::Owned(format!("~/{}", relative.display())),
        None => path.to_string_lossy(),
    }
}

/// How a shell command's row tells what it did, from its `reading`, with
/// the paths it names placed as the conversation's other rows place them:
/// from the directory it moved to, the one it ran in, or `conversation`,
/// the conversation's own. `home` is the home directory of the computer it
/// ran on, which a path written from `~` starts from.
pub fn said_command(
    content: &ItemContent,
    reading: &Reading,
    conversation: &Path,
    home: Option<&Path>,
) -> Said {
    let ItemContent::Command {
        working_directory,
        status,
        command,
        ..
    } = content
    else {
        return command_said(reading, ToolStatus::Succeeded, &str::to_owned, None);
    };
    // A command not yet known reads as nothing; its description, or that
    // it is a command, says more.
    if command.trim().is_empty() {
        let (verb, label) = step_title(content, None);
        return Said {
            verb,
            label: label.into_owned(),
            path: false,
            full_path: None,
        };
    }
    let ran_in = if working_directory.is_empty() {
        conversation.to_path_buf()
    } else {
        conversation.join(working_directory)
    };
    let at = |path: &str| match path.strip_prefix("~/") {
        Some(rest) => home.map(|home| home.join(rest)),
        None if path == "~" => home.map(Path::to_path_buf),
        None => Some(ran_in.join(path)),
    };
    let directory = match reading.directory.as_deref() {
        // Nothing here knows what it stands for.
        Some(directory) if command_reading::expands(directory) => None,
        Some(directory) => at(directory),
        None => Some(ran_in.clone()),
    };
    let resolve = |path: &str| {
        if path == "~" || path.starts_with("~/") {
            at(path)
        } else if Path::new(path).is_absolute() {
            Some(PathBuf::from(path))
        } else {
            directory.as_ref().map(|directory| directory.join(path))
        }
    };
    let shown = |path: &str| match resolve(path) {
        Some(full) => {
            let full = full.to_string_lossy();
            shown_path(&full, conversation, home).into_owned()
        }
        None => path.to_owned(),
    };
    // Where a leading `cd` went somewhere other than where the command
    // would have run anyway, the row says so, as the `cd` did.
    let moved = match (&reading.directory, &directory) {
        (None, _) => None,
        (Some(_), Some(directory)) => {
            let directory = directory.to_string_lossy();
            command_directory(&directory, &ran_in, home)
                .map(|_| shown_path(&directory, conversation, home).into_owned())
        }
        (Some(written), None) => Some(written.clone()),
    };
    let mut said = command_said(reading, *status, &shown, moved.as_deref());
    if said.path
        && let Kind::Read(files) = &reading.kind
        && let [file] = files.as_slice()
    {
        said.full_path = resolve(file)
            .map(|full| lexical(&full))
            .filter(|full| full.is_absolute())
            .map(|full| full.to_string_lossy().into_owned());
    }
    // What ran names its files as written; where it ran in the
    // conversation's own directory, that much of each path says nothing.
    // Elsewhere, a path made relative would read as relative to there.
    if !said.path
        && moved.is_none()
        && command_directory(&ran_in.to_string_lossy(), conversation, home).is_none()
        && let Some(label) = relative_command(&said.label, conversation)
    {
        said.label = label;
    }
    said
}

/// The verb, displayed path, and full absolute path (when known) of a step
/// on one file, named relative to the directory it ran in (or `conversation`
/// when none is recorded).
pub fn named_file_full(
    content: &ItemContent,
    title: Option<&Title>,
    conversation: &Path,
    home: Option<&Path>,
) -> Option<(&'static str, String, Option<String>)> {
    if !names_path(content, title) {
        return None;
    }
    let (verb, label) = step_title(content, title);
    let directory = match content {
        ItemContent::Command {
            working_directory, ..
        } if !working_directory.is_empty() => Path::new(working_directory.as_str()),
        _ => conversation,
    };
    let shown = shown_path(&label, directory, home).into_owned();
    let is_glob = matches!(
        content,
        ItemContent::Command {
            action: CommandAction::List,
            ..
        }
    ) && label.contains(['*', '?']);
    let full = if is_glob {
        None
    } else {
        let base = if directory.is_absolute() {
            Cow::Borrowed(directory)
        } else {
            Cow::Owned(conversation.join(directory))
        };
        full_path(&label, &base, home)
    };
    Some((verb, shown, full))
}

/// The verb and file of a step on one file, the file named the way the
/// agent working in its directory names it, by the part that tells it
/// apart. A command names the directory it ran in; anything else ran in
/// `conversation`, the conversation's.
pub fn named_file(
    content: &ItemContent,
    title: Option<&Title>,
    conversation: &Path,
    home: Option<&Path>,
) -> Option<(&'static str, String)> {
    named_file_full(content, title, conversation, home).map(|(verb, shown, _)| (verb, shown))
}

/// What a step's row says, as the desktop's row says it for a step that
/// did not work with another agent: a shell command by its `reading`, a
/// step on one file by that file, and anything else by its verb and label,
/// a tool call's from its `title`.
pub fn step_row(
    content: &ItemContent,
    title: Option<&Title>,
    reading: Option<&Reading>,
    conversation: &Path,
    home: Option<&Path>,
) -> Said {
    if let Some(reading) = reading {
        return said_command(content, reading, conversation, home);
    }
    match named_file_full(content, title, conversation, home) {
        Some((verb, label, full_path)) => Said {
            verb,
            label,
            path: true,
            full_path,
        },
        None => {
            let (verb, label) = step_title(content, title);
            Said {
                verb,
                label: label.into_owned(),
                path: false,
                full_path: None,
            }
        }
    }
}

/// What a step counts as in its group's summary, "Edited 2 files, ran 3
/// commands, read a file".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tally {
    /// A change to files, counted by the files it names.
    Edit,
    /// An edit whose input is still arriving, which names no file yet.
    Preparing,
    Run,
    /// Files read, counted one by one.
    Read,
    Search,
    List,
    /// A web search.
    Web,
    /// Any other tool call.
    Tool,
    /// A skill, which is read rather than used.
    Skill,
    /// Context added to the conversation.
    Context,
    /// An image viewed.
    Image,
}

/// What a step counts as in its group's summary, and how many: the files an
/// edit names or a shell command reads, and otherwise one. `reading` is a
/// shell command's, formed here when not given. `None` for what no summary
/// counts: text and deliveries.
pub fn tally(content: &ItemContent, reading: Option<&Reading>) -> Option<(Tally, usize)> {
    Some(match content {
        ItemContent::Changes { changes, status }
            if changes.is_empty() && *status == ToolStatus::Running =>
        {
            (Tally::Preparing, 1)
        }
        ItemContent::Changes { changes, .. } => (Tally::Edit, changes.len()),
        ItemContent::Command {
            action: CommandAction::Run,
            command,
            ..
        } => {
            let formed;
            let reading = match reading {
                Some(reading) => reading,
                None => {
                    formed = command_reading::read(command);
                    &formed
                }
            };
            match &reading.kind {
                Kind::Run => (Tally::Run, 1),
                Kind::Read(files) => (Tally::Read, files.len()),
                Kind::Search { .. } => (Tally::Search, 1),
                Kind::List(_) => (Tally::List, 1),
            }
        }
        ItemContent::Command { action, .. } => match action {
            CommandAction::Run => (Tally::Run, 1),
            CommandAction::Read => (Tally::Read, 1),
            CommandAction::Search => (Tally::Search, 1),
            CommandAction::List => (Tally::List, 1),
        },
        ItemContent::WebSearch { .. } => (Tally::Web, 1),
        ItemContent::Tool { name, .. } => match name.as_str() {
            "Skill" => (Tally::Skill, 1),
            "Claude context" | "Hook context" => (Tally::Context, 1),
            _ => (Tally::Tool, 1),
        },
        ItemContent::Image { .. } => (Tally::Image, 1),
        ItemContent::Text { .. } | ItemContent::Delivery { .. } => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{FileChange, LineOrigin};

    fn command(status: ToolStatus) -> ItemContent {
        ItemContent::Command {
            label: String::new(),
            command: "cargo check".into(),
            working_directory: "/tmp".into(),
            action: CommandAction::Run,
            status,
            exit_code: None,
            duration_ms: None,
            output: String::new(),
        }
    }

    #[test]
    fn a_file_named_in_full_within_the_folder_is_the_file_named_relative_to_it() {
        let folder = Path::new("/work/project");
        let key = |path| edited_file(path, folder);
        assert!(matches!(key("src/lib.rs"), Cow::Borrowed("src/lib.rs")));
        assert_eq!(key("/work/project/src/lib.rs"), "src/lib.rs");
        assert!(matches!(key("/work/project/src/lib.rs"), Cow::Borrowed(_)));
        assert_eq!(key("./src//lib.rs"), "src/lib.rs");
        assert_eq!(key("/work/project/./src/lib.rs"), "src/lib.rs");
        assert!(matches!(key("/etc/hosts"), Cow::Borrowed("/etc/hosts")));
        assert_eq!(key("/etc//hosts"), "/etc/hosts");
        // A `..` is kept: a link before it decides where it leads.
        assert_eq!(key("../shared/lib.rs"), "../shared/lib.rs");
        assert_eq!(key("/work/project/../shared/lib.rs"), "../shared/lib.rs");
        assert_eq!(key("/work/projects/lib.rs"), "/work/projects/lib.rs");
    }

    /// A row says where a leading `cd` took a command when that is not
    /// where it would have run anyway, and names a search or listing of
    /// where it already was by that alone.
    #[test]
    fn a_command_says_where_a_leading_cd_took_it() {
        let said = |line: &str, status, moved| {
            command_said(
                &command_reading::read(line),
                status,
                &|path| format!("p/{path}"),
                moved,
            )
        };
        let ok = ToolStatus::Succeeded;
        assert_eq!(
            said("cd /else && make", ok, Some("/else")).line(),
            "Ran make in /else"
        );
        assert_eq!(said("cd /work && make", ok, None).line(), "Ran make");
        assert_eq!(said("cd src && ls", ok, Some("src")).line(), "Listed src");
        assert_eq!(said("ls", ok, None).line(), "Listed files");
        assert_eq!(said("rg foo .", ok, None).line(), "Searched for foo");
        assert_eq!(
            said("rg foo lib", ok, None).line(),
            "Searched for foo in p/lib"
        );
        let read = said("cat a.rs", ToolStatus::Failed, None);
        assert_eq!(
            (read.line(), read.path),
            ("Tried to read p/a.rs".to_owned(), true)
        );
        assert_eq!(said("cat a.rs b.rs", ok, None).line(), "Read a.rs, b.rs");
        assert_eq!(
            said("rm -rf x", ToolStatus::Denied, None).line(),
            "Tried to run rm -rf x"
        );
    }

    #[test]
    fn a_command_without_a_provider_label_falls_back_to_its_first_line() {
        let content = ItemContent::Command {
            label: String::new(),
            command: "git add -A \\\n  && git commit".into(),
            working_directory: String::new(),
            action: CommandAction::Run,
            status: ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: Some(120),
            output: String::new(),
        };
        assert_eq!(step_label(&content), "git add -A \\");
        assert_eq!(step_verb(&content), "Ran");
    }

    /// Every place that names a command names the same one, and where it ran
    /// is said as it was written when the line doesn't show its value.
    #[test]
    fn a_running_command_is_named_past_what_sets_it_up() {
        let named = |line: &str| {
            let mut content = command(ToolStatus::Running);
            if let ItemContent::Command { label, command, .. } = &mut content {
                line.clone_into(command);
                "Run the tests".clone_into(label);
            }
            let reading = command_reading::read(line);
            let row = step_row(&content, None, Some(&reading), Path::new("/work"), None);
            (row.line(), step_label(&content).into_owned())
        };
        for (line, row, label) in [
            (
                "export PYTHONPATH=$PWD/src\npytest -q tests",
                "Running pytest -q tests",
                "pytest -q tests",
            ),
            (
                "cd \"$WORK\" && make check",
                "Running make check in $WORK",
                "make check",
            ),
            ("cd \"$WORK\" && ls", "Listing $WORK", "ls"),
            ("cd \"$WORK\" && cat a.rs", "Reading a.rs", "cat a.rs"),
            (
                "export PYTHONPATH=$PWD/src",
                "Running export PYTHONPATH=$PWD/src",
                "export PYTHONPATH=$PWD/src",
            ),
        ] {
            assert_eq!(named(line), (row.to_owned(), label.to_owned()), "{line}");
        }
    }

    #[test]
    fn multiline_shell_labels_do_not_expose_heredoc_payloads() {
        let mut content = command(ToolStatus::Running);
        if let ItemContent::Command { label, command, .. } = &mut content {
            *command = "cat > tests.rs <<'EOF'\nprivate payload\nEOF".into();
            *label = command.clone();
        }
        assert_eq!(step_label(&content), "cat > tests.rs <<'EOF'");
    }

    #[test]
    fn a_single_file_change_names_the_path_and_its_kind() {
        let content = ItemContent::Changes {
            changes: vec![FileChange {
                lines: LineOrigin::File,
                path: "src/app.rs".into(),
                kind: ChangeKind::Renamed {
                    from: "src/old.rs".into(),
                },
                diff: String::new(),
                patch_too_large: false,
            }],
            status: ToolStatus::Succeeded,
        };
        assert_eq!(step_label(&content), "src/app.rs");
        assert_eq!(step_verb(&content), "Renamed");
    }

    /// An edit whose input is still arriving has not said whether it adds or
    /// edits a file, so its row names neither rather than guessing one and
    /// changing its mind.
    #[test]
    fn an_edit_not_yet_described_does_not_guess_its_verb() {
        let content = ItemContent::Changes {
            changes: Vec::new(),
            status: ToolStatus::Running,
        };
        assert_eq!(step_verb(&content), "");
        assert_eq!(step_label(&content), "Preparing an edit");
        // One that ended without describing a change was never being prepared.
        for status in [ToolStatus::Succeeded, ToolStatus::Failed] {
            let content = ItemContent::Changes {
                changes: Vec::new(),
                status,
            };
            assert_ne!(step_label(&content), "Preparing an edit");
            assert_eq!(
                format!("{} {}", step_verb(&content), step_label(&content)),
                if status == ToolStatus::Failed {
                    "Tried to edit a file"
                } else {
                    "Edited a file"
                }
            );
        }
    }

    /// A command whose call is still being written, or whose provider never
    /// said it, is still a command: its row says so, or what its
    /// description says, rather than a bare "Running".
    #[test]
    fn a_command_not_yet_known_is_named_as_one() {
        let unknown = |action, label: &str, status| ItemContent::Command {
            label: label.into(),
            command: String::new(),
            working_directory: String::new(),
            action,
            status,
            exit_code: None,
            duration_ms: None,
            output: String::new(),
        };
        let row = |content: &ItemContent| {
            step_row(
                content,
                None,
                Some(&command_reading::read("")),
                Path::new("/work"),
                None,
            )
            .line()
        };
        for (action, line) in [
            (CommandAction::Run, "Running a command"),
            (CommandAction::Read, "Reading a file"),
            (CommandAction::Search, "Searching files"),
            (CommandAction::List, "Listing files"),
        ] {
            assert_eq!(row(&unknown(action, "", ToolStatus::Running)), line);
        }
        assert_eq!(
            row(&unknown(CommandAction::Run, "", ToolStatus::Succeeded)),
            "Ran a command"
        );
        for status in [ToolStatus::Stopped, ToolStatus::Ended, ToolStatus::Failed] {
            assert_eq!(
                row(&unknown(CommandAction::Run, "", status)),
                "Tried to run a command"
            );
        }
        // A command Claude Code knows by its description alone, as its
        // background tasks are, keeps the verb that says how it stands.
        for (status, line) in [
            (ToolStatus::Running, "Running npm run dev"),
            (ToolStatus::Succeeded, "Ran npm run dev"),
            (ToolStatus::Stopped, "Ran npm run dev"),
        ] {
            assert_eq!(
                row(&unknown(CommandAction::Run, "npm run dev", status)),
                line
            );
        }
        // Once the command arrives, it is what the row names.
        assert_eq!(
            step_row(
                &command(ToolStatus::Running),
                None,
                Some(&command_reading::read("cargo check")),
                Path::new("/work"),
                None,
            )
            .line(),
            "Running cargo check"
        );
    }

    /// A step's verb says how it stands: under way, done, or tried and not
    /// done. A command that failed still ran; a refused one did not.
    #[test]
    fn a_steps_verb_follows_its_status() {
        let ran = |action, status| {
            let mut content = command(status);
            if let ItemContent::Command { action: kind, .. } = &mut content {
                *kind = action;
            }
            step_verb(&content)
        };
        use CommandAction::{Read, Run};
        assert_eq!(ran(Run, ToolStatus::Running), "Running");
        assert_eq!(ran(Run, ToolStatus::Succeeded), "Ran");
        assert_eq!(ran(Run, ToolStatus::Failed), "Ran");
        assert_eq!(ran(Run, ToolStatus::Denied), "Tried to run");
        assert_eq!(ran(Read, ToolStatus::Running), "Reading");
        assert_eq!(ran(Read, ToolStatus::Failed), "Tried to read");
        let edit = |status| ItemContent::Changes {
            changes: vec![FileChange {
                lines: LineOrigin::File,
                path: "a.rs".into(),
                kind: ChangeKind::Updated,
                diff: String::new(),
                patch_too_large: false,
            }],
            status,
        };
        assert_eq!(step_verb(&edit(ToolStatus::Running)), "Editing");
        assert_eq!(step_verb(&edit(ToolStatus::Succeeded)), "Edited");
        assert_eq!(step_verb(&edit(ToolStatus::Denied)), "Tried to edit");
        // A search reported before its query ends on what it did, not "for".
        let search = |query: &str| ItemContent::WebSearch {
            query: query.into(),
            results: Vec::new(),
        };
        assert_eq!(step_verb(&search(" ")), "Searched the web");
        assert_eq!(step_verb(&search("iced")), "Searched the web for");
    }

    #[test]
    fn a_step_on_one_file_names_it_from_the_working_directory() {
        let edits = |paths: &[&str]| ItemContent::Changes {
            changes: paths
                .iter()
                .map(|path| FileChange {
                    lines: LineOrigin::File,
                    path: (*path).into(),
                    kind: ChangeKind::Updated,
                    diff: String::new(),
                    patch_too_large: false,
                })
                .collect(),
            status: ToolStatus::Succeeded,
        };
        let read = |label: &str, command: &str| ItemContent::Command {
            label: label.into(),
            command: command.into(),
            working_directory: "/work".into(),
            action: CommandAction::Read,
            status: ToolStatus::Succeeded,
            exit_code: None,
            duration_ms: None,
            output: String::new(),
        };
        assert!(names_path(&edits(&["/work/src/a.rs"]), None));
        assert!(!names_path(&edits(&["a.rs", "b.rs"]), None));
        assert!(!names_path(&edits(&[]), None));
        assert!(names_path(&read("/work/a.rs", "/work/a.rs"), None));
        // Codex labels a read with its file, beside the shell command.
        assert!(names_path(&read("src/a.rs", "sed -n 1,80p src/a.rs"), None));
        assert!(names_path(&read("Read a.rs", "cat a.rs"), None));
        assert!(!names_path(&read("", "cat a.rs"), None));
        let tool = ItemContent::Tool {
            name: "Write".into(),
            input: String::new(),
            output: String::new(),
            status: ToolStatus::Succeeded,
        };
        let written = Title::of(
            "Write",
            r#"{"file_path":"/work/a.rs"}"#,
            ToolStatus::Succeeded,
        );
        assert!(names_path(&tool, Some(&written)));
        let searched = Title::of("Grep", r#"{"pattern":"a.rs"}"#, ToolStatus::Succeeded);
        assert!(!names_path(&tool, Some(&searched)));

        let root = Path::new("/home/user/project");
        assert_eq!(
            shown_path("/home/user/project/src/a.rs", root, None),
            "src/a.rs"
        );
        assert_eq!(
            shown_path(
                "/home/user/project/src/a.rs",
                Path::new("/home/user/project/"),
                None
            ),
            "src/a.rs"
        );
        // A sibling that shares the directory's name as a prefix is outside it.
        assert_eq!(
            shown_path("/home/user/project-two/a.rs", root, None),
            "/home/user/project-two/a.rs"
        );
        assert_eq!(
            shown_path("/home/user/project", root, None),
            "/home/user/project"
        );
        assert_eq!(shown_path("/etc/hosts", root, None), "/etc/hosts");
        assert_eq!(shown_path("src/a.rs", root, None), "src/a.rs");
        // Outside it, a file under the home directory is named from there.
        assert_eq!(
            shown_path(
                "/home/user/.claude/settings.json",
                root,
                Some(Path::new("/home/user"))
            ),
            "~/.claude/settings.json"
        );
        assert_eq!(shown_path("/etc/hosts", Path::new("/"), None), "/etc/hosts");
        // Repeated separators, `.` and `..` are read as written.
        assert_eq!(
            shown_path("/home/user/project//src/./a.rs", root, None),
            "src/a.rs"
        );
        assert_eq!(
            shown_path("/home/user/project/../etc/x", root, None),
            "/home/user/etc/x"
        );
        assert_eq!(
            shown_path("/home/user/project/src/../a.rs", root, None),
            "a.rs"
        );
        // A relative path is the agent's own, shown as it gave it.
        assert_eq!(shown_path("../other/a.rs", root, None), "../other/a.rs");
    }

    #[test]
    fn a_command_loses_its_directory_only_where_a_path_starts() {
        let root = Path::new("/home/user/project");
        assert_eq!(
            relative_command("cargo fmt /home/user/project/src/a.rs", root).as_deref(),
            Some("cargo fmt src/a.rs")
        );
        assert_eq!(
            relative_command(
                "cp '/home/user/project/a b' --target=/home/user/project/out",
                root
            )
            .as_deref(),
            Some("cp 'a b' --target=out")
        );
        // Another directory that only ends with it keeps its whole path.
        assert_eq!(
            relative_command("cp /mnt/backup/home/user/project/x y", root),
            None
        );
        // The directory itself, with nothing after it, stays.
        assert_eq!(relative_command("ls /home/user/project/ -la", root), None);
        assert_eq!(relative_command("make", Path::new("/")), None);
    }

    #[test]
    fn full_path_and_step_rows_preserve_the_absolute_path_for_tooltips() {
        let root = Path::new("/work/project");
        let home = Some(Path::new("/home/user"));
        assert_eq!(
            full_path("/work/project/src/a.rs", root, home).as_deref(),
            Some("/work/project/src/a.rs")
        );
        assert_eq!(
            full_path("src/./a.rs", root, home).as_deref(),
            Some("/work/project/src/a.rs")
        );
        assert_eq!(
            full_path("~/.config/app.toml", root, home).as_deref(),
            Some("/home/user/.config/app.toml")
        );
        assert_eq!(
            full_path("/etc/hosts", root, home).as_deref(),
            Some("/etc/hosts")
        );
        assert_eq!(
            full_path("../../etc/hosts", Path::new("/project"), home).as_deref(),
            Some("/etc/hosts")
        );
        assert_eq!(full_path("src/a.rs", Path::new("relative"), home), None);
        assert_eq!(full_path("", root, home), None);

        let read = ItemContent::Command {
            label: "/work/project/src/a.rs".into(),
            command: "/work/project/src/a.rs".into(),
            working_directory: "/work/project".into(),
            action: CommandAction::Read,
            status: ToolStatus::Succeeded,
            exit_code: None,
            duration_ms: None,
            output: String::new(),
        };
        assert_eq!(
            named_file_full(&read, None, root, home),
            Some((
                "Read",
                "src/a.rs".into(),
                Some("/work/project/src/a.rs".into()),
            ))
        );

        let glob = ItemContent::Command {
            label: "**/*.rs".into(),
            command: "**/*.rs".into(),
            working_directory: "/work/project".into(),
            action: CommandAction::List,
            status: ToolStatus::Succeeded,
            exit_code: None,
            duration_ms: None,
            output: String::new(),
        };
        assert_eq!(
            named_file_full(&glob, None, root, home),
            Some(("Listed", "**/*.rs".into(), None))
        );

        let shell_read = ItemContent::Command {
            label: String::new(),
            command: "cd src && sed -n '1,20p' a.rs".into(),
            working_directory: "/work/project".into(),
            action: CommandAction::Run,
            status: ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: None,
            output: String::new(),
        };
        let reading = command_reading::read("cd src && sed -n '1,20p' a.rs");
        let said = said_command(&shell_read, &reading, root, home);
        assert_eq!(said.label, "src/a.rs");
        assert!(said.path);
        assert_eq!(said.full_path.as_deref(), Some("/work/project/src/a.rs"));

        let run_reading = command_reading::read("cargo check");
        let ran = said_command(&command(ToolStatus::Succeeded), &run_reading, root, home);
        assert!(!ran.path);
        assert_eq!(ran.full_path, None);

        // An absolute target still resolves even when a leading `cd ~/` has no home.
        let abs_after_home_cd = ItemContent::Command {
            label: String::new(),
            command: "cd ~/other && cat /etc/hosts".into(),
            working_directory: "/work/project".into(),
            action: CommandAction::Run,
            status: ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: None,
            output: String::new(),
        };
        let reading = command_reading::read("cd ~/other && cat /etc/hosts");
        let said = said_command(&abs_after_home_cd, &reading, root, None);
        assert_eq!(said.label, "/etc/hosts");
        assert_eq!(said.full_path.as_deref(), Some("/etc/hosts"));

        // A literal filename starting with `~` (not `~/` or `~`) resolves in the active dir.
        let tilde_name = ItemContent::Command {
            label: String::new(),
            command: "cd src && cat ~foo".into(),
            working_directory: "/work/project".into(),
            action: CommandAction::Run,
            status: ToolStatus::Succeeded,
            exit_code: Some(0),
            duration_ms: None,
            output: String::new(),
        };
        let reading = command_reading::read("cd src && cat ~foo");
        let said = said_command(&tilde_name, &reading, root, home);
        assert_eq!(said.label, "src/~foo");
        assert_eq!(said.full_path.as_deref(), Some("/work/project/src/~foo"));
    }
}

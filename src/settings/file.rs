//! The settings file as a person keeps it: read again while windows are open,
//! and copied before a reset replaces it.

use super::*;

/// Settings a window keeps for itself: the widths it was dragged to, the work
/// it was last filtered to and the switches of its panes that no settings page
/// shows. Each window saves them for the next one to start from, so another
/// window's copy says nothing about this one.
const WINDOW_SETTINGS: [&str; 7] = [
    "sidebar_width",
    "inspector_width",
    "inspector_fit",
    "candidates_pull_request_filter",
    "expand_description_sections",
    "editor_find_options",
    "editor_replace_preserve_case",
];

/// The settings that say which projects chats trust.
const TRUST_SETTINGS: [&str; 2] = ["trust_projects_in_chats", "project_trust"];

/// The settings that govern automatic deletion of finished worktrees.
const WORKTREE_CLEANUP_SETTINGS: [&str; 3] = [
    "delete_finished_worktrees",
    "delete_finished_worktrees_after_hours",
    "managed_worktree_directory",
];

/// What reading the settings file again found.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FileRead {
    /// The settings it holds. `None` when the file is missing, which says
    /// nothing about any setting, and when it could not be used at all.
    pub settings: Option<AppSettings>,
    pub problem: Option<FileProblem>,
}

/// What is wrong with the settings file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileProblem {
    /// One line of text for each fault, naming its line in the file where
    /// there is one.
    pub details: String,
    /// The values this build can't use, or `None` when nothing in the file
    /// could be used.
    pub unused: Option<UnusedValues>,
}

impl FileProblem {
    /// Whether nothing in the file could be used, so nothing can be saved to
    /// it either.
    pub fn refuses_file(&self) -> bool {
        self.unused.is_none()
    }

    /// Whether what the file says of the setting `name` is unknown: the file,
    /// that setting or a value within it could not be used.
    pub fn hides(&self, name: &str) -> bool {
        self.unused.as_ref().is_none_or(|unused| {
            unused
                .0
                .iter()
                .any(|path| matches!(path.first(), Some(Segment::Key(key)) if key == name))
        })
    }

    /// Whether it is unknown which projects chats trust.
    pub fn hides_trust(&self) -> bool {
        TRUST_SETTINGS.iter().any(|name| self.hides(name))
    }

    /// Whether it is unknown how automatic finished-worktree deletion is set.
    pub fn hides_worktree_cleanup(&self) -> bool {
        WORKTREE_CLEANUP_SETTINGS
            .iter()
            .any(|name| self.hides(name))
    }
}

/// Where in the settings file values stand that this build can't use.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnusedValues(Vec<Vec<Segment>>);

impl FileRead {
    fn refused(details: String) -> Self {
        Self {
            settings: None,
            problem: Some(FileProblem {
                details,
                unused: None,
            }),
        }
    }
}

/// Reads the settings file through the same checks as [`load`], and says what
/// is wrong with it instead of failing. A missing file is not an error, and
/// neither creates one nor stands for the defaults; one that an older version
/// left its settings to under another name is read from there.
pub fn read_file(path: &Path) -> FileRead {
    file_read(path, read_existing(path))
}

/// What the file at `path` holds, once read as `read`.
fn file_read(path: &Path, read: Result<Option<Vec<u8>>, SettingsError>) -> FileRead {
    let bytes = match read {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return match read_legacy(path) {
                Ok(settings) => FileRead {
                    settings: settings.map(|(settings, _)| settings),
                    problem: None,
                },
                Err(error) => FileRead::refused(format!(
                    "There is no settings.toml, and the older settings.json beside it \
                     can’t be used ({error})."
                )),
            };
        }
        Err(_) if through_symlink(path) => {
            return FileRead::refused(
                "It is reached through a symbolic link, which cagents doesn’t follow. \
                 Put the file itself there."
                    .into(),
            );
        }
        Err(error) => return FileRead::refused(error.to_string()),
    };
    match parse_toml(&bytes) {
        Ok(loaded) => {
            let document = std::str::from_utf8(&bytes).unwrap_or_default();
            let mut unused = Vec::new();
            let mut details = Vec::new();
            for (path, reason) in loaded.unusable() {
                unused.push(path.to_vec());
                let line = line_of_setting(document, path)
                    .map(|line| format!("Line {line}: "))
                    .unwrap_or_default();
                let reason = reason.trim().replace('\n', ", ");
                details.push(format!(
                    "{line}“{}” can’t be used ({reason}).",
                    dotted(path)
                ));
            }
            FileRead {
                settings: Some(loaded.settings),
                problem: (!details.is_empty()).then(|| FileProblem {
                    details: details.join("\n"),
                    unused: Some(UnusedValues(unused)),
                }),
            }
        }
        Err(error) => FileRead::refused(described(&bytes, &error)),
    }
}

/// The file's bytes, or `None` when there is no file.
fn read_existing(path: &Path) -> Result<Option<Vec<u8>>, SettingsError> {
    // Asked before the lock, which would create the directory it lives in.
    if missing(path) {
        return Ok(None);
    }
    let _lock = settings_lock(path)?;
    read_present(path)
}

/// [`read_existing`], under the lock its caller holds.
fn read_present(path: &Path) -> Result<Option<Vec<u8>>, SettingsError> {
    match read_private_file(path) {
        Err(SettingsError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        read => read.map(Some),
    }
}

pub(super) fn missing(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

fn through_symlink(path: &Path) -> bool {
    reject_symlink_components(path).is_err()
        && path.ancestors().any(|component| {
            fs::symlink_metadata(component).is_ok_and(|metadata| metadata.file_type().is_symlink())
        })
}

fn line_at(document: &[u8], offset: usize) -> usize {
    let before = &document[..offset.min(document.len())];
    before.iter().filter(|byte| **byte == b'\n').count() + 1
}

/// `error` on one line of text, led by the line of the file it is about.
fn described(document: &[u8], error: &SettingsError) -> String {
    match error {
        SettingsError::Toml(error) => {
            let message = error.message().trim().replace('\n', ", ");
            match error.span() {
                // A fault of the whole document, such as a key it lacks, has
                // no line of its own.
                Some(span) if span.start > 0 || (1..document.len()).contains(&span.end) => {
                    format!("Line {}: {message}.", line_at(document, span.start))
                }
                _ => format!("{message}."),
            }
        }
        SettingsError::Utf8(error) => format!(
            "Line {}: not UTF-8 text.",
            line_at(document, error.valid_up_to())
        ),
        error => error.to_string(),
    }
}

/// The line that sets `path`, or the closest table around it that the file
/// has. `None` for a setting the file holds under a name since retired.
fn line_of_setting(document: &str, path: &[Segment]) -> Option<usize> {
    let root = toml::de::DeTable::parse(document).ok()?;
    let mut table = Some(root.get_ref());
    let mut array: Option<&toml::de::DeArray<'_>> = None;
    let mut found = None;
    for segment in path {
        let value = match segment {
            Segment::Key(key) => {
                let Some((key, value)) = table.and_then(|table| table.get_key_value(key.as_str()))
                else {
                    break;
                };
                found = Some(key.span().start);
                value
            }
            Segment::Index(index) => {
                let Some(value) = array.and_then(|array| array.get(*index)) else {
                    break;
                };
                found = Some(value.span().start);
                value
            }
        };
        table = value.get_ref().as_table();
        array = value.get_ref().as_array();
    }
    found.map(|offset| line_at(document.as_bytes(), offset))
}

/// Saves `settings` unless there is a settings file already, or an older
/// version's to make it from.
pub fn save_if_missing(path: &Path, settings: &AppSettings) -> Result<(), SettingsError> {
    if !missing(path) {
        return Ok(());
    }
    let _lock = settings_lock(path)?;
    if missing(path) {
        migrate_legacy(path)?;
    }
    if missing(path) {
        save_unlocked(path, settings)?;
    }
    Ok(())
}

/// Changes the settings in the file at `path` and returns them. The rest of
/// the file stays, including what a newer build wrote. `None`, with the file as
/// it was, where `usable` refuses what reading it found.
pub fn change_file(
    path: &Path,
    usable: impl FnOnce(FileRead) -> Option<AppSettings>,
    change: impl FnOnce(&mut AppSettings),
) -> Result<Option<AppSettings>, SettingsError> {
    let _lock = settings_lock(path)?;
    if missing(path)
        && let Err(error) = migrate_legacy(path)
    {
        // Reading finds the same fault, for `usable` to judge.
        tracing::warn!(%error, "Cannot take over the older settings file");
    }
    let Some(mut settings) = usable(file_read(path, read_present(path))) else {
        return Ok(None);
    };
    change(&mut settings);
    save_unlocked(path, &settings)?;
    Ok(Some(settings))
}

/// Gives the value at `path` in `adopted` back what it is in `base`. Values
/// chosen together, and lists, go back whole. Where `base` has no table around
/// the value, what the file has beside it stays: that is the file's to say.
fn restore(adopted: &mut toml::Value, base: &toml::Value, path: &[Segment], policy: MergePolicy) {
    let [Segment::Key(key), rest @ ..] = path else {
        return;
    };
    let Some(adopted) = adopted.as_table_mut() else {
        return;
    };
    let value = base.get(key);
    if let (Some(value), Some(current), Some(policy), [Segment::Key(_), ..]) =
        (value, adopted.get_mut(key), policy.child(key), rest)
        && value.is_table()
        && current.is_table()
    {
        return restore(current, value, rest, policy);
    }
    if value.is_none() && !rest.is_empty() && policy.child(key).is_some() {
        return;
    }
    match value {
        Some(value) => adopted.insert(key.clone(), value.clone()),
        None => adopted.remove(key),
    };
}

/// What a window showing `window`, last in step with the file at `base`,
/// shows and saves from once the file reads `file`: the window's settings and
/// its new base. What the window changed and has not saved stays, as it would
/// in a save; so do the settings in `unused`, whose value in the file could
/// not be used, and those each window keeps for itself.
pub fn adopt_file(
    file: &AppSettings,
    base: &AppSettings,
    window: &AppSettings,
    unused: &UnusedValues,
) -> Result<(AppSettings, AppSettings), SettingsError> {
    let base = toml::Value::try_from(base)?;
    let window_values = toml::Value::try_from(window)?;
    let mut adopted = toml::Value::try_from(file)?;
    let kept = WINDOW_SETTINGS.map(|key| vec![Segment::Key(key.to_owned())]);
    for path in kept.iter().chain(&unused.0) {
        restore(&mut adopted, &base, path, MergePolicy::Settings);
    }
    let new_base = adopted.clone().try_into::<AppSettings>()?;
    merge_changed_fields(&base, &window_values, &mut adopted, MergePolicy::Settings);
    let mut settings = adopted.try_into::<AppSettings>()?;
    settings
        .keyboard_shortcuts
        .yield_conflicts_to(&window.keyboard_shortcuts);
    Ok((settings.validate()?, new_base))
}

/// `onto` with what changed from `base` to `changed`, by the rule a save merges
/// by.
#[cfg(feature = "ui")]
pub fn apply_changes(
    base: &AppSettings,
    changed: &AppSettings,
    onto: &AppSettings,
) -> Result<AppSettings, SettingsError> {
    let mut merged = toml::Value::try_from(onto)?;
    merge_changed_fields(
        &toml::Value::try_from(base)?,
        &toml::Value::try_from(changed)?,
        &mut merged,
        MergePolicy::Settings,
    );
    let mut settings = merged.try_into::<AppSettings>()?;
    settings
        .keyboard_shortcuts
        .yield_conflicts_to(&changed.keyboard_shortcuts);
    settings.validate()
}

/// Copies the settings file beside itself under a name of its own, readable
/// only by its owner, and returns the copy's path once it is on disk. `None`
/// when there is no file to copy.
#[cfg(feature = "ui")]
pub fn keep_copy(path: impl AsRef<Path>) -> Result<Option<PathBuf>, SettingsError> {
    let path = path.as_ref();
    let _lock = settings_lock(path)?;
    match read_to_copy(path)? {
        Some(bytes) => write_copy(path, &bytes).map(Some),
        None => Ok(None),
    }
}

/// Replaces the settings file with `settings`, of which `kept` is the copy
/// [`keep_copy`] made. A file changed since then is copied again first, so
/// nothing is replaced that no copy holds. Returns the copy that holds what
/// was replaced. With `keeps_trust`, the file goes on saying which projects
/// chats trust as it did.
#[cfg(feature = "ui")]
pub fn reset(
    path: impl AsRef<Path>,
    settings: &AppSettings,
    kept: Option<&Path>,
    keeps_trust: bool,
) -> Result<Option<PathBuf>, SettingsError> {
    let path = path.as_ref();
    let _lock = settings_lock(path)?;
    let mut copy = kept.map(Path::to_path_buf);
    let replaced = read_to_copy(path)?;
    if let Some(bytes) = &replaced {
        let held = kept
            .and_then(|kept| fs::read(kept).ok())
            .is_some_and(|held| held == *bytes);
        if !held {
            copy = Some(write_copy(path, bytes)?);
        }
    }
    let mut settings = settings.clone();
    if keeps_trust {
        let off = replaced.as_deref().map(turned_off).unwrap_or_default();
        let read = file_read(path, Ok(replaced));
        keep_worktree_cleanup(&read, &mut settings);
        if let Some(file) = &read.settings {
            settings.keep_daemon_settings(file);
        }
        keep_trust(read, off, &mut settings);
    }
    // Values there that can't be used would leave projects untrusted or
    // automatic deletion unreadable.
    save_replacing(
        path,
        &settings,
        &[
            "trust_projects_in_chats",
            "project_trust",
            "delete_finished_worktrees",
            "delete_finished_worktrees_after_hours",
            "managed_worktree_directory",
        ],
        &|_: &[Segment]| false,
    )?;
    Ok(copy)
}

/// Gives `settings` what the file read says of automatic finished-worktree
/// deletion. When unreadable, fails closed (`false`) so a reset from a device
/// window never turns automatic deletion on here unexpectedly.
#[cfg(feature = "ui")]
fn keep_worktree_cleanup(read: &FileRead, settings: &mut AppSettings) {
    if read
        .problem
        .as_ref()
        .is_some_and(FileProblem::hides_worktree_cleanup)
    {
        settings.delete_finished_worktrees = false;
    } else if let Some(file) = &read.settings {
        settings.delete_finished_worktrees = file.delete_finished_worktrees;
        settings.delete_finished_worktrees_after_hours = file.delete_finished_worktrees_after_hours;
    }
}

/// Gives `settings` what the file read says of trusted projects. Where that
/// can't be used chats trust no project, so none becomes trusted by the
/// default taking its place, and every project known to be turned off, in
/// `settings` or in the file, where they are `off`, stays off even where the
/// provider trusts it.
#[cfg(feature = "ui")]
fn keep_trust(read: FileRead, off: BTreeMap<String, bool>, settings: &mut AppSettings) {
    if read.problem.as_ref().is_some_and(FileProblem::hides_trust) {
        settings.trust_projects_in_chats = false;
        settings.project_trust.retain(|_, trusted| !*trusted);
        settings.project_trust.extend(off);
    } else if let Some(file) = read.settings {
        settings.trust_projects_in_chats = file.trust_projects_in_chats;
        settings.project_trust = file.project_trust;
    }
}

/// The projects `document` has a no for, or an answer that can't be read and
/// so may be one, also where it can't be used as settings but is TOML still.
#[cfg(feature = "ui")]
fn turned_off(document: &[u8]) -> BTreeMap<String, bool> {
    let answers = std::str::from_utf8(document)
        .ok()
        .and_then(|document| toml::from_str::<toml::Table>(document).ok())
        .and_then(|mut document| document.remove("project_trust"));
    let Some(toml::Value::Table(answers)) = answers else {
        return BTreeMap::new();
    };
    answers
        .into_iter()
        .filter(|(_, answer)| answer.as_bool() != Some(true))
        .map(|(project, _)| (project, false))
        .collect()
}

/// The settings file's bytes. A file its owner locked themselves out of is
/// opened to them again: a reset is the way out of that, and it may not
/// replace what it has not copied.
#[cfg(feature = "ui")]
fn read_to_copy(path: &Path) -> Result<Option<Vec<u8>>, SettingsError> {
    let read = match read_private_file(path) {
        Err(SettingsError::Io(error)) if error.raw_os_error() == Some(libc::EACCES) => {
            validate_owned_regular_file(path, &fs::symlink_metadata(path)?)?;
            fs::set_permissions(path, fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
            read_private_file(path)
        }
        read => read,
    };
    match read {
        Err(SettingsError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        read => read.map(Some),
    }
}

#[cfg(feature = "ui")]
fn write_copy(path: &Path, bytes: &[u8]) -> Result<PathBuf, SettingsError> {
    let parent = settings_parent(path)?;
    let directory = open_private_directory(parent)?;
    let name = path
        .file_name()
        .ok_or(SettingsError::DirectoryUnavailable)?
        .to_string_lossy();
    let mut temporary = tempfile::Builder::new()
        .prefix(".settings.toml.")
        .tempfile_in(parent)?;
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
    temporary.as_file_mut().write_all(bytes)?;
    temporary.as_file_mut().sync_all()?;
    let kept = format!(
        "{name}.bak-{}",
        jiff::Zoned::now().strftime("%Y%m%d-%H%M%S")
    );
    let mut attempt = 1_u32;
    loop {
        let copy = parent.join(match attempt {
            1 => kept.clone(),
            attempt => format!("{kept}-{attempt}"),
        });
        match temporary.persist_noclobber(&copy) {
            Ok(_) => {
                directory.sync_all()?;
                return Ok(copy);
            }
            Err(taken) if taken.error.kind() == io::ErrorKind::AlreadyExists => {
                temporary = taken.file;
                attempt += 1;
            }
            Err(failed) => return Err(failed.error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Provider;
    use std::os::unix::fs::symlink;

    fn settings_file() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        (directory, path)
    }

    fn details(read: &FileRead) -> &str {
        &read
            .problem
            .as_ref()
            .expect("the file has a problem")
            .details
    }

    #[test]
    fn a_missing_file_says_nothing_and_is_not_made() {
        let (directory, _) = settings_file();
        let path = directory.path().join("cagents/settings.toml");
        assert_eq!(read_file(&path), FileRead::default());
        assert!(!path.parent().unwrap().exists());
    }

    #[test]
    fn a_file_that_does_not_parse_is_refused_with_its_line() {
        let (_directory, path) = settings_file();
        fs::write(&path, "schema_version = 3\nui_scale = 1.25\nui_scale 1.5\n").unwrap();
        let read = read_file(&path);
        assert_eq!(read.settings, None);
        assert_eq!(read.problem.as_ref().unwrap().unused, None);
        assert!(details(&read).starts_with("Line 3: "), "{read:?}");
        assert!(!details(&read).contains('\n'), "{read:?}");

        fs::write(&path, b"schema_version = 3\n\n# \xff\n").unwrap();
        assert_eq!(details(&read_file(&path)), "Line 3: not UTF-8 text.");
    }

    #[test]
    fn values_that_cannot_be_used_are_named_with_their_lines_and_the_rest_is_read() {
        let (_directory, path) = settings_file();
        fs::write(
            &path,
            "schema_version = 3\nterminal_font_size = 18.0\npanes_side_by_side = 12\n\n\
             [keyboard_shortcuts]\n# mine\nnew_terminal = 4\n",
        )
        .unwrap();
        let read = read_file(&path);
        assert_eq!(read.settings.as_ref().unwrap().terminal_font_size, 18.0);
        let problem = read.problem.as_ref().unwrap();
        assert_eq!(problem.unused.as_ref().unwrap().0.len(), 2);
        for line in [
            "Line 3: “panes_side_by_side” can’t be used (",
            "Line 7: “keyboard_shortcuts.new_terminal” can’t be used (",
        ] {
            assert!(problem.details.contains(line), "{problem:?}");
        }
    }

    /// The app follows no symbolic link to its settings at a start, so it
    /// follows none in a window already open, and touches nothing behind it.
    #[test]
    fn a_linked_file_is_refused_in_plain_words() {
        let (directory, path) = settings_file();
        let target = directory.path().join("dotfiles.toml");
        fs::write(&target, "schema_version = 3\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        symlink(&target, &path).unwrap();
        let read = read_file(&path);
        assert_eq!(read.settings, None);
        assert!(details(&read).contains("symbolic link"), "{read:?}");
        assert!(load(&path).is_err());
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }

    #[test]
    fn adopting_the_file_keeps_what_the_window_has_not_saved_or_keeps_for_itself() {
        let base = AppSettings::default();
        let mut window = base.clone();
        window.terminal_font_size = 20.0;
        window.set_uses_provider(Provider::Muse, false);
        let mut file = base.clone();
        file.terminal_font_size = 16.0;
        file.ui_scale = 1.25;
        file.set_uses_provider(Provider::Antigravity, false);
        file.sidebar_width = base.sidebar_width + 20.0;
        file.editor_replace_preserve_case = !base.editor_replace_preserve_case;

        let (settings, new_base) =
            adopt_file(&file, &base, &window, &UnusedValues::default()).unwrap();
        assert_eq!(settings.terminal_font_size, 20.0, "changed here, unsaved");
        assert_eq!(settings.ui_scale, 1.25, "changed in the file");
        assert!(!settings.uses_provider(Provider::Muse));
        assert!(!settings.uses_provider(Provider::Antigravity));
        assert_eq!(settings.sidebar_width, window.sidebar_width);
        assert_eq!(
            settings.editor_replace_preserve_case,
            base.editor_replace_preserve_case
        );
        assert_eq!(new_base.terminal_font_size, 16.0);
        assert_eq!(new_base.sidebar_width, base.sidebar_width);
    }

    /// One bad value in a table costs that value, not its neighbours.
    #[test]
    fn a_value_that_cannot_be_used_holds_back_only_itself() {
        let (_directory, path) = settings_file();
        let mut base = AppSettings {
            panes_side_by_side: 5,
            ..AppSettings::default()
        };
        base.keyboard_shortcuts.new_terminal = vec!["Ctrl+Alt+T".into()];
        fs::write(
            &path,
            "schema_version = 3\npanes_side_by_side = 12\n\n[keyboard_shortcuts]\n\
             new_terminal = 4\nnew_channel = [\"Ctrl+Alt+Y\"]\n",
        )
        .unwrap();
        let read = read_file(&path);
        let unused = read.problem.unwrap().unused.unwrap();
        let (settings, _) = adopt_file(&read.settings.unwrap(), &base, &base, &unused).unwrap();
        assert_eq!(settings.panes_side_by_side, 5);
        assert_eq!(settings.keyboard_shortcuts.new_terminal, ["Ctrl+Alt+T"]);
        assert_eq!(settings.keyboard_shortcuts.new_channel, ["Ctrl+Alt+Y"]);
    }

    /// A permission mode that can't be used takes no other provider's default
    /// with it, which would let that provider do more than the file says.
    #[test]
    fn an_unusable_permission_mode_leaves_the_other_providers_defaults() {
        let (_directory, path) = settings_file();
        fs::write(
            &path,
            "schema_version = 3\n\n[chat_permission_modes]\ncodex = \"bypassPermissions\"\n\n\
             [new_agents]\nstart_with = \"fixed\"\n\n[new_agents.made]\n\
             permission_modes = [\"claude\", \"codex\"]\n\n[new_agents.permission_modes]\n\
             claude = 7\ncodex = \"readOnly\"\n",
        )
        .unwrap();
        let read = read_file(&path);
        let file = read.settings.unwrap();
        let unused = read.problem.unwrap().unused.unwrap();
        let base = AppSettings::default();
        let (settings, _) = adopt_file(&file, &base, &base, &unused).unwrap();
        assert_eq!(settings.new_agents, file.new_agents);
        assert_eq!(
            settings.chat_permission_mode(Provider::Codex),
            Some("readOnly")
        );
    }

    /// Whoever deletes the file under an open window loses nothing the window
    /// still shows: its next save writes all of it, not one changed setting
    /// among the defaults.
    #[test]
    fn a_save_after_the_file_was_deleted_writes_every_setting() {
        let (_directory, path) = settings_file();
        let base = AppSettings {
            ui_scale: 1.25,
            ..AppSettings::default()
        };
        let mut window = base.clone();
        window.terminal_font_size = 20.0;
        save_merged(&path, &base, &window).unwrap();
        assert_eq!(load(&path).unwrap(), window);
    }

    /// Settings an older version left behind that can't be read stand in the
    /// way of a new file, which would hide them for good.
    #[test]
    fn an_older_file_that_cannot_be_read_is_told_and_not_hidden() {
        let (directory, path) = settings_file();
        fs::write(directory.path().join("settings.json"), "{ broken").unwrap();
        let read = read_file(&path);
        assert_eq!(read.settings, None);
        assert!(read.problem.as_ref().unwrap().refuses_file());
        assert!(details(&read).contains("settings.json"), "{read:?}");
        assert!(save_if_missing(&path, &AppSettings::default()).is_err());
        assert!(!path.exists());
    }

    /// The next save writes only what the window changed, so a value the
    /// window could not use, or keeps apart, stays in the file as it was.
    #[test]
    fn a_save_after_adopting_keeps_the_hand_edit() {
        let (_directory, path) = settings_file();
        let base = AppSettings::default();
        save(&path, &base).unwrap();
        let mut table: toml::Table = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        table.insert("ui_scale".into(), 1.25.into());
        table.insert("panes_side_by_side".into(), 12.into());
        fs::write(&path, toml::to_string(&table).unwrap()).unwrap();

        let read = read_file(&path);
        let unused = read.problem.unwrap().unused.unwrap();
        let (mut window, base) =
            adopt_file(&read.settings.unwrap(), &base, &base, &unused).unwrap();
        window.terminal_font_size = 20.0;
        save_merged(&path, &base, &window).unwrap();
        let saved: toml::Table = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["ui_scale"].as_float(), Some(1.25));
        assert_eq!(saved["panes_side_by_side"].as_integer(), Some(12));
        assert_eq!(saved["terminal_font_size"].as_float(), Some(20.0));
    }

    /// Whoever opens the file by hand can look up every setting in it.
    #[test]
    fn the_documentation_names_every_setting() {
        let mut settings = AppSettings {
            dictation_model: Some("model".into()),
            chat_font_family: Some("family".into()),
            chat_font_size: Some(14.0),
            editor_font_family: Some("family".into()),
            editor_font_size: Some(14.0),
            ..AppSettings::default()
        };
        settings.custom_terminal_theme = Some(crate::terminal::TerminalTheme::Dark.palette());
        let documentation = include_str!("../../docs/configuration.md");
        let table = toml::Table::try_from(settings).unwrap();
        let missing: Vec<_> = table
            .keys()
            .filter(|key| {
                [format!("`{key}`"), format!("`{key}."), format!("`[{key}]`")]
                    .iter()
                    .all(|name| !documentation.contains(name))
            })
            .collect();
        assert_eq!(missing, Vec::<&String>::new());
    }

    #[test]
    fn a_file_is_made_only_where_there_is_none() {
        let (_directory, path) = settings_file();
        let settings = AppSettings {
            terminal_font_size: 20.0,
            ..AppSettings::default()
        };
        save_if_missing(&path, &settings).unwrap();
        assert_eq!(load(&path).unwrap(), settings);
        fs::write(&path, "broken").unwrap();
        save_if_missing(&path, &settings).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "broken");
    }

    #[cfg(feature = "ui")]
    mod reset {
        use super::*;

        fn copies(directory: &Path) -> Vec<PathBuf> {
            let mut copies: Vec<_> = fs::read_dir(directory)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.to_string_lossy().contains("settings.toml.bak-"))
                .collect();
            copies.sort();
            copies
        }

        #[test]
        fn a_reset_keeps_the_file_byte_for_byte_and_private() {
            let (directory, path) = settings_file();
            let written =
                "# mine\nschema_version = 3\nui_scale = 1.25\n\n[from_a_newer_build]\na = 1\n";
            fs::write(&path, written).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            let copy = keep_copy(&path).unwrap().unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), written);
            assert_eq!(
                super::super::reset(&path, &AppSettings::default(), Some(&copy), false).unwrap(),
                Some(copy.clone())
            );
            assert_eq!(load(&path).unwrap(), AppSettings::default());
            assert_eq!(fs::read_to_string(&copy).unwrap(), written);
            assert_eq!(
                fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
                PRIVATE_FILE_MODE
            );
            assert_eq!(copies(directory.path()), [copy]);
        }

        #[test]
        fn a_copy_never_replaces_an_earlier_one() {
            let (directory, path) = settings_file();
            let written: Vec<_> = (0..4).map(|turn| format!("turn = {turn}\n")).collect();
            let kept: Vec<_> = written
                .iter()
                .map(|text| {
                    fs::write(&path, text).unwrap();
                    keep_copy(&path).unwrap().unwrap()
                })
                .collect();
            assert_eq!(copies(directory.path()).len(), written.len());
            for (copy, text) in kept.iter().zip(&written) {
                assert_eq!(&fs::read_to_string(copy).unwrap(), text);
            }
        }

        #[test]
        fn a_file_changed_after_its_copy_is_copied_again_before_a_reset() {
            let (directory, path) = settings_file();
            fs::write(&path, "schema_version = 3\n").unwrap();
            let copy = keep_copy(&path).unwrap().unwrap();
            fs::write(&path, "schema_version = 3\nui_scale = 1.25\n").unwrap();
            let holding = super::super::reset(&path, &AppSettings::default(), Some(&copy), false)
                .unwrap()
                .unwrap();
            assert_eq!(copies(directory.path()).len(), 2);
            assert!(fs::read_to_string(holding).unwrap().contains("1.25"));
        }

        #[test]
        fn a_reset_that_keeps_trust_goes_by_the_file() {
            let answers = "[project_trust]\n\"/a\" = true\n\"/b\" = false\n";
            let (yes, no) = (("/a".to_owned(), true), ("/b".to_owned(), false));
            for (written, automatic, projects) in [
                (
                    format!(
                        "schema_version = 3\nui_scale = 1.25\ntrust_projects_in_chats = false\n{answers}"
                    ),
                    false,
                    vec![yes, no.clone()],
                ),
                (
                    format!("schema_version = 3\ntrust_projects_in_chats = \"no\"\n{answers}"),
                    false,
                    vec![no],
                ),
                ("not valid toml".to_owned(), false, vec![]),
                ("schema_version = 3\n".to_owned(), true, vec![]),
            ] {
                let (_directory, path) = settings_file();
                fs::write(&path, &written).unwrap();
                super::super::reset(&path, &AppSettings::default(), None, true).unwrap();
                let expected = AppSettings {
                    trust_projects_in_chats: automatic,
                    project_trust: projects.into_iter().collect(),
                    ..AppSettings::default()
                };
                assert_eq!(load(&path).unwrap(), expected, "{written}");
            }
        }

        #[test]
        fn a_reset_keeps_worktree_cleanup_when_keeping_device_settings_and_replaces_bad_values() {
            let (_directory, path) = settings_file();
            fs::write(
                &path,
                "schema_version = 3\nui_scale = 1.25\ndelete_finished_worktrees = true\n\
                 delete_finished_worktrees_after_hours = 72\nmanaged_worktree_directory = \"../wt\"\n",
            )
            .unwrap();
            super::super::reset(&path, &AppSettings::default(), None, true).unwrap();
            let kept = load(&path).unwrap();
            assert_eq!(kept.ui_scale, AppSettings::default().ui_scale);
            assert!(kept.delete_finished_worktrees);
            assert_eq!(kept.delete_finished_worktrees_after_hours, 72);
            assert_eq!(kept.managed_worktree_directory, "../wt");

            // Invalid managed_worktree_directory fails closed and is replaced on reset.
            fs::write(
                &path,
                "schema_version = 3\ndelete_finished_worktrees = true\n\
                 managed_worktree_directory = \"\"\n",
            )
            .unwrap();
            super::super::reset(&path, &AppSettings::default(), None, true).unwrap();
            let repaired = read_file(&path);
            assert!(repaired.problem.is_none(), "{repaired:?}");
            let saved = repaired.settings.unwrap();
            assert!(!saved.delete_finished_worktrees);
            assert_eq!(
                saved.managed_worktree_directory,
                AppSettings::default().managed_worktree_directory
            );
        }

        #[test]
        fn a_reset_keeps_known_projects_off_when_the_file_cannot_say() {
            let known = AppSettings {
                project_trust: [("/yes".to_owned(), true), ("/no".to_owned(), false)].into(),
                ..AppSettings::default()
            };
            for (written, off) in [
                ("not valid toml", vec!["/no"]),
                // TOML, but no settings: it doesn't say which version it is.
                (
                    "[project_trust]\n\"/no\" = true\n\"/file\" = false\n\"/other\" = true\n",
                    vec!["/no", "/file"],
                ),
                (
                    "schema_version = 3\ntrust_projects_in_chats = \"no\"\n\
                     [project_trust]\n\"/no\" = true\n\"/file\" = false\n\"/other\" = true\n",
                    vec!["/no", "/file"],
                ),
            ] {
                let (_directory, path) = settings_file();
                fs::write(&path, written).unwrap();
                super::super::reset(&path, &known, None, true).unwrap();
                let saved = load(&path).unwrap();
                assert!(!saved.trust_projects_in_chats, "{written}");
                let off: std::collections::BTreeMap<_, _> = off
                    .into_iter()
                    .map(|project| (project.to_owned(), false))
                    .collect();
                assert_eq!(saved.project_trust, off, "{written}");
            }
        }

        /// Whatever the file holds, and though the window has a yes for the
        /// project itself.
        #[test]
        fn a_reset_that_keeps_trust_never_trusts_what_was_not_trusted() {
            const PROJECT: &str = "/a";
            let window = AppSettings {
                project_trust: [(PROJECT.to_owned(), true)].into(),
                ..AppSettings::default()
            };
            let versions = [
                "",
                "schema_version = 3",
                "schema_version = 2",
                "schema_version = \"3\"",
            ];
            let automatics = ["", "= true", "= false", "= \"no\"", "= 0"];
            let answers = [
                "",
                "= true",
                "= false",
                "= \"no\"",
                "= 0",
                "= { chats = false }",
            ];
            let others = ["", "\"/b\" = true", "\"/b\" = \"yes\"", "broken"];
            for version in versions {
                for automatic in automatics {
                    for answer in answers {
                        for other in others {
                            let line = |name: &str, value: &str| match value {
                                "" => String::new(),
                                value => format!("{name} {value}"),
                            };
                            let written = format!(
                                "{version}\n{}\n[project_trust]\n{}\n{other}\n",
                                line("trust_projects_in_chats", automatic),
                                line("\"/a\"", answer),
                            );
                            let (_directory, path) = settings_file();
                            fs::write(&path, &written).unwrap();
                            let before = read_file(&path);
                            let trusted = !before
                                .problem
                                .as_ref()
                                .is_some_and(FileProblem::hides_trust)
                                && before.settings.is_some_and(|settings| {
                                    settings.trusts_project(Path::new(PROJECT)) == Some(true)
                                });

                            super::super::reset(&path, &window, None, true).unwrap();
                            let after = load(&path).unwrap().trusts_project(Path::new(PROJECT));
                            assert!(trusted || after != Some(true), "{written}");
                            if !["", "= true"].contains(&answer) && other != "broken" {
                                assert_eq!(after, Some(false), "{written}");
                            }
                            assert_eq!(read_file(&path).problem, None, "{written}");
                        }
                    }
                }
            }
        }

        /// A value that can't be used would go on hiding every other answer.
        #[test]
        fn a_reset_leaves_no_answer_about_trust_that_cannot_be_read() {
            for unreadable in [
                "trust_projects_in_chats = \"no\"\n",
                "project_trust = false\n",
                "[project_trust]\n\"/a\" = \"no\"\n",
            ] {
                let (_directory, path) = settings_file();
                let written = format!("schema_version = 3\n{unreadable}");
                fs::write(&path, &written).unwrap();
                let copy = super::super::reset(&path, &AppSettings::default(), None, false)
                    .unwrap()
                    .unwrap();
                let after = read_file(&path);
                assert_eq!(after.problem, None, "{unreadable}");
                assert_eq!(after.settings, Some(AppSettings::default()), "{unreadable}");
                assert_eq!(fs::read_to_string(copy).unwrap(), written);
            }
        }

        #[test]
        fn a_missing_file_needs_no_copy_and_a_linked_one_gets_none() {
            let (directory, path) = settings_file();
            assert_eq!(keep_copy(&path).unwrap(), None);
            let target = directory.path().join("target");
            fs::write(&target, "schema_version = 3\n").unwrap();
            symlink(&target, &path).unwrap();
            assert!(keep_copy(&path).is_err());
            assert!(super::super::reset(&path, &AppSettings::default(), None, false).is_err());
            assert!(copies(directory.path()).is_empty());
            assert_eq!(fs::read_to_string(&target).unwrap(), "schema_version = 3\n");
        }

        #[test]
        fn a_file_its_owner_cannot_read_is_still_copied() {
            let (_directory, path) = settings_file();
            fs::write(&path, "schema_version = 3\n").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
            let copy = keep_copy(&path).unwrap().unwrap();
            assert_eq!(fs::read_to_string(copy).unwrap(), "schema_version = 3\n");
        }
    }
}

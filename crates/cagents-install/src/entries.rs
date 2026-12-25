//! What the desktop starts cagents with: the application menu, the login and
//! the editor.
//!
//! A version brings its entries with bare names, `Exec=cagents ui`, which work
//! only where the desktop's search path has them. The ones the desktop gets
//! name this installation, so they cannot lie in a version, whose files are
//! signed. They start cagents through `PREFIX/start`, whichever version is
//! there.

use crate::{At, Install, Lock, Result, Tree, invalid, layout::read_bounded, start};
use cagents_os::digest::sha256_hex;
use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, MetadataExt, symlink},
    path::{Path, PathBuf},
};

const FOLDER: &str = "entries";
const LIMIT: u64 = 64 << 10;
const EDITOR_LAUNCHER: &str = ".ceditor-launcher";
/// Starts the first line of every entry. The hash of the others follows, by
/// which a change somebody made through the link is noticed. A version that
/// words it differently would take every entry for changed and leave it alone,
/// and `install.sh` knows it too.
const MARK: &str = "# Kept up to date by cagents until somebody changes it: ";

/// Where the desktop looks for entries.
#[derive(Clone, Copy, Debug)]
pub struct Desktop<'a> {
    /// `XDG_DATA_HOME`.
    pub data: &'a Path,
    /// `XDG_CONFIG_HOME`.
    pub config: &'a Path,
}

struct Entry {
    file: &'static str,
    /// In a version's `share`, and in the desktop's own folder.
    folder: &'static str,
    program: &'static str,
    before: &'static str,
    after: &'static str,
    icon: Option<&'static str>,
}

const ENTRIES: [Entry; 3] = [
    Entry {
        file: "dev.cagents.Cagents.desktop",
        folder: "applications",
        program: start::NAME,
        before: "env CAGENTS_FROM_MENU=1 ",
        after: " cagents ui",
        icon: Some("current/share/icons/hicolor/scalable/apps/dev.cagents.Cagents.svg"),
    },
    Entry {
        file: "dev.cagents.Cagents.Daemon.desktop",
        folder: AUTOSTART,
        program: start::NAME,
        before: "",
        after: " cagents daemon start",
        icon: None,
    },
    Entry {
        file: "io.github.cagents.ceditor.desktop",
        folder: "applications",
        program: EDITOR_LAUNCHER,
        before: "env CAGENTS_FROM_MENU=1 ",
        after: " %F",
        icon: None,
    },
];
const AUTOSTART: &str = "autostart";

impl Install {
    /// Writes the entries of `tree` for this installation, and points the
    /// desktop's links at them that the installer made. One that somebody
    /// removed, replaced or changed stays as it is.
    pub fn write_entries(&self, lock: &Lock, tree: &Tree, desktop: Desktop) -> Result<()> {
        self.check(lock)?;
        self.owns(tree)?;
        let folder = self.prefix().join(FOLDER);
        let existed = folder.exists();
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(&folder)
            .at(&folder)?;
        if !existed {
            self.sync()?;
        }
        // One that cannot be written is no reason to leave out the others.
        let mut done = Ok(());
        for entry in &ENTRIES {
            done = done.and(self.write_entry(tree, entry, desktop));
        }
        done
    }

    fn write_entry(&self, tree: &Tree, entry: &Entry, desktop: Desktop) -> Result<()> {
        let member = Path::new("share").join(entry.folder).join(entry.file);
        let brought = tree.root().join(&member);
        let text = match read_bounded(&brought, LIMIT) {
            Ok(bytes) => String::from_utf8(bytes)
                .map_err(|_| invalid(format!("{} is not text", brought.display())))?,
            // A computer without a screen, or a version without the editor.
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error).at(&brought),
        };
        let program = self.prefix().join(entry.program);
        if !program.exists() {
            return Ok(());
        }
        let text = marked(&entry.written(&text, text_of(&program)?, self.prefix())?);
        let name = format!("{FOLDER}/{}", entry.file);
        let own = self.prefix().join(&name);
        let changed = match read_bounded(&own, LIMIT) {
            Ok(there) => there != text.as_bytes() && is_as_written(&there),
            Err(error) if error.kind() == io::ErrorKind::NotFound => true,
            Err(error) => return Err(error).at(&own),
        };
        if changed {
            self.replace(&name, text.as_bytes(), 0o644)?;
        }
        let base = if entry.folder == AUTOSTART {
            desktop.config
        } else {
            desktop.data
        };
        let link = base.join(entry.folder).join(entry.file);
        self.link_entry(&link, &member, entry.file, changed)
    }

    /// Makes `link` lead to the entry `file` if it is the installer's. A
    /// desktop watches the folder of the link and not what it leads to, so
    /// the link is made again when the entry `changed`, also if that was
    /// before a power cut.
    fn link_entry(&self, link: &Path, member: &Path, file: &str, changed: bool) -> Result<()> {
        // None, or somebody's own file.
        let Ok(target) = fs::read_link(link) else {
            return Ok(());
        };
        // The uninstaller compares these with the folder it was given, so the
        // new link spells it like the one before.
        let entry = Path::new(FOLDER).join(file);
        let (spelled, renew) = match prefix_of(&target, &Path::new("current").join(member)) {
            Some(prefix) => (prefix, true),
            None => match prefix_of(&target, &entry) {
                Some(prefix) => (
                    prefix,
                    changed || is_older(link, &self.prefix().join(&entry)),
                ),
                None => return Ok(()),
            },
        };
        let ours = spelled.canonicalize().is_ok_and(|it| it == self.prefix());
        if !ours || !renew {
            return Ok(());
        }
        let new = link.with_file_name(format!(".{file}.new"));
        match fs::remove_file(&new) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error).at(&new),
            _ => {}
        }
        symlink(spelled.join(entry), &new).at(&new)?;
        let linked = self.rename(&new, link).and_then(|()| match link.parent() {
            Some(parent) => self.sync_at(parent),
            None => Ok(()),
        });
        if linked.is_err() {
            let _ = fs::remove_file(&new);
        }
        linked
    }
}

fn marked(text: &str) -> String {
    format!("{MARK}{}\n{text}", sha256_hex(text.as_bytes()))
}

/// Whether nobody changed the entry since a version wrote it. A tool that
/// writes the whole file again leaves out the first line.
fn is_as_written(entry: &[u8]) -> bool {
    std::str::from_utf8(entry)
        .ok()
        .and_then(|entry| entry.split_once('\n'))
        .is_some_and(|(_, text)| marked(text).as_bytes() == entry)
}

fn is_older(link: &Path, entry: &Path) -> bool {
    let changed = |path: &Path| fs::symlink_metadata(path).map(|it| (it.mtime(), it.mtime_nsec()));
    matches!((changed(link), changed(entry)), (Ok(link), Ok(entry)) if link < entry)
}

/// What comes before `rest` in `target`.
fn prefix_of(target: &Path, rest: &Path) -> Option<PathBuf> {
    if !target.is_absolute() || !target.ends_with(rest) {
        return None;
    }
    let prefix = target.ancestors().nth(rest.components().count())?;
    Some(prefix.to_owned())
}

fn text_of(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| invalid(format!("{} is not UTF-8", path.display())))
}

impl Entry {
    fn written(&self, text: &str, program: &str, prefix: &Path) -> Result<String> {
        let icon = self.icon.map(|icon| prefix.join(icon));
        let icon = icon.as_deref().map(text_of).transpose()?;
        let mut written = String::with_capacity(text.len() + 1024);
        for line in text.lines() {
            match line.split_once('=').map(|(key, _)| key.trim_end()) {
                Some("Exec") => written.push_str(&format!(
                    "Exec={}{}{}\nTryExec={}",
                    self.before,
                    command(program),
                    self.after,
                    escaped(program)
                )),
                Some("TryExec") => continue,
                Some("Icon") if icon.is_some() => {
                    written.push_str("Icon=");
                    written.push_str(&escaped(icon.unwrap_or_default()));
                }
                _ => written.push_str(line),
            }
            written.push('\n');
        }
        Ok(written)
    }
}

/// `program` as the first word of `Exec`.
fn command(program: &str) -> String {
    // GLib looks for the program before it reads %% as a percent sign, and
    // env takes a word with an equals sign for a variable.
    let shell = if program.contains(['%', '=']) {
        r#"/bin/sh -c "exec \\"\\$@\\"" cagents-desktop "#
    } else {
        ""
    };
    let mut quoted = String::with_capacity(program.len());
    for character in program.chars() {
        match character {
            '\\' | '"' | '`' | '$' => quoted.push('\\'),
            '%' => quoted.push('%'),
            _ => {}
        }
        quoted.push(character);
    }
    // A value is unescaped first and split into words afterwards.
    format!("{shell}\"{}\"", escaped(&quoted))
}

/// `text` as a value of an entry.
fn escaped(text: &str) -> String {
    let mut value = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\\' => value.push_str("\\\\"),
            '\n' => value.push_str("\\n"),
            '\r' => value.push_str("\\r"),
            '\t' => value.push_str("\\t"),
            _ => value.push(character),
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::tests::{Fixture, write_program};
    use std::{
        process::Command,
        time::{Duration, SystemTime},
    };

    const BROUGHT: [&str; 3] = [
        include_str!("../../../packaging/dev.cagents.Cagents.desktop"),
        include_str!("../../../packaging/dev.cagents.Cagents.Daemon.desktop"),
        include_str!("../../../packaging/io.github.cagents.ceditor.desktop"),
    ];

    /// The value of `key`, read as the desktop entry specification says.
    fn value(text: &str, key: &str) -> String {
        let mut values = text
            .lines()
            .filter_map(|line| line.strip_prefix(key)?.strip_prefix('='));
        let value = values.next().unwrap();
        assert_eq!(values.next(), None, "{key} is there twice");
        let mut characters = value.chars();
        let mut read = String::new();
        while let Some(character) = characters.next() {
            read.push(match character {
                '\\' => match characters.next().unwrap() {
                    's' => ' ',
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    '\\' => '\\',
                    other => panic!("\\{other}"),
                },
                other => other,
            });
        }
        read
    }

    /// The words of an `Exec` value, with `file` for `%F`.
    fn words(exec: &str, file: &str) -> Vec<String> {
        let mut words = vec![String::new()];
        let mut quoted = false;
        let mut characters = exec.chars();
        while let Some(character) = characters.next() {
            let first = words.len() == 1;
            let word = words.last_mut().unwrap();
            match character {
                // GLib looks for the program before it reads this.
                '%' if first => panic!("a percent sign in the program's name"),
                '"' => quoted = !quoted,
                ' ' if !quoted => words.push(String::new()),
                '\\' if quoted => word.push(characters.next().unwrap()),
                '%' => match characters.next().unwrap() {
                    '%' => word.push('%'),
                    'F' => word.push_str(file),
                    other => panic!("%{other}"),
                },
                '$' | '`' => panic!("{character} needs a backslash"),
                _ => word.push(character),
            }
        }
        assert!(!quoted);
        words
    }

    #[test]
    fn every_entry_starts_this_installation_wherever_it_is() {
        let folder = tempfile::tempdir().unwrap();
        for name in [
            "plain",
            "with spaces",
            "\"quotes\"",
            "back\\slash",
            "$dollar `backtick`",
            "%F %U 100%",
            "a=b",
            "tab\tand\nline",
        ] {
            let prefix = folder.path().join(name);
            for (entry, brought) in ENTRIES.iter().zip(BROUGHT) {
                let program = prefix.join(entry.program);
                write_program(
                    &program,
                    "#!/bin/sh\nprintf '%s|' \"${CAGENTS_FROM_MENU-}\" \"$@\"\n",
                );
                let text = entry
                    .written(brought, program.to_str().unwrap(), &prefix)
                    .unwrap();
                assert_eq!(Path::new(&value(&text, "TryExec")), program);
                let words = words(&value(&text, "Exec"), "a file");
                let output = Command::new(&words[0])
                    .args(&words[1..])
                    .env_remove("CAGENTS_FROM_MENU")
                    .output()
                    .unwrap();
                let expected = match entry.file {
                    "dev.cagents.Cagents.desktop" => "1|cagents|ui|",
                    "dev.cagents.Cagents.Daemon.desktop" => "|cagents|daemon|start|",
                    _ => "1|a file|",
                };
                assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
                // What does not start anything is the version's own.
                let kept = |text: &str| {
                    let lines = text.lines().map(str::to_owned);
                    lines
                        .filter(|line| {
                            !["Exec=", "TryExec=", "Icon="]
                                .iter()
                                .any(|key| line.starts_with(key))
                        })
                        .collect::<Vec<_>>()
                };
                assert_eq!(kept(&text), kept(brought));
                if let Some(icon) = entry.icon {
                    assert_eq!(Path::new(&value(&text, "Icon")), prefix.join(icon));
                }
            }
        }
    }

    #[test]
    fn only_the_installers_links_are_moved() {
        let (fixture, trees) = Fixture::new(&["0.2.20", "0.2.21"]);
        let (install, lock) = (&fixture.install, fixture.lock());
        for (entry, brought) in ENTRIES.iter().zip(BROUGHT) {
            for tree in &trees {
                let folder = tree.root().join("share").join(entry.folder);
                fs::create_dir_all(&folder).unwrap();
                fs::write(folder.join(entry.file), brought).unwrap();
            }
        }
        let home = tempfile::tempdir().unwrap();
        let (data, config) = (home.path().join("data"), home.path().join("config"));
        let desktop = Desktop {
            data: &data,
            config: &config,
        };
        let applications = data.join("applications");
        for folder in [&applications, &config.join(AUTOSTART)] {
            fs::create_dir_all(folder).unwrap();
        }
        let [menu, _, editor] = [0, 1, 2].map(|at| applications.join(ENTRIES[at].file));
        let login = config.join(AUTOSTART).join(ENTRIES[1].file);
        // The installer was told another name of the same folder.
        let spelled = home.path().join("spelled");
        symlink(install.prefix(), &spelled).unwrap();
        let shared = |at: usize| {
            let share = Path::new("current/share").join(ENTRIES[at].folder);
            share.join(ENTRIES[at].file)
        };
        let from_installer = spelled.join(shared(0));
        symlink(&from_installer, &menu).unwrap();
        symlink(install.prefix().join(shared(1)), &login).unwrap();
        // Another installation's.
        let elsewhere = home.path().join(shared(2));
        symlink(&elsewhere, &editor).unwrap();
        write_program(&install.prefix().join(EDITOR_LAUNCHER), "#!/bin/sh\n");

        // Without anything to start, nothing changes.
        install.write_entries(&lock, &trees[0], desktop).unwrap();
        assert_eq!(fs::read_link(&menu).unwrap(), from_installer);
        install.write_starter(&lock).unwrap();
        install.write_entries(&lock, &trees[0], desktop).unwrap();
        let own = spelled.join(FOLDER).join(ENTRIES[0].file);
        assert_eq!(fs::read_link(&menu).unwrap(), own);
        assert!(
            fs::read_to_string(&menu)
                .unwrap()
                .contains("Name=cagents\n")
        );
        let own_login = install.prefix().join(FOLDER).join(ENTRIES[1].file);
        assert_eq!(fs::read_link(&login).unwrap(), own_login);
        assert_eq!(fs::read_link(&editor).unwrap(), elsewhere);
        // One that somebody removed is not made again.
        fs::remove_file(&login).unwrap();

        let made = || fs::symlink_metadata(&menu).unwrap().ino();
        let before = made();
        install.write_entries(&lock, &trees[0], desktop).unwrap();
        assert_eq!(made(), before);
        assert!(fs::symlink_metadata(&login).is_err());
        // The next version calls itself something else.
        let brought = trees[1].root().join("share/applications");
        let renamed = BROUGHT[0].replace("Name=cagents\n", "Name=Cagents\n");
        fs::write(brought.join(ENTRIES[0].file), renamed).unwrap();
        install.write_entries(&lock, &trees[1], desktop).unwrap();
        assert!(
            fs::read_to_string(&menu)
                .unwrap()
                .contains("Name=Cagents\n")
        );
        let renewed = made();
        assert_ne!(renewed, before);
        // A power cut came before the link was made again.
        let later = SystemTime::now() + Duration::from_secs(60);
        let written = fs::File::options().write(true).open(&own).unwrap();
        written.set_modified(later).unwrap();
        install.write_entries(&lock, &trees[1], desktop).unwrap();
        assert_ne!(made(), renewed);

        // What somebody changes through the link is theirs.
        let hidden = fs::read_to_string(&menu).unwrap() + "Hidden=true\n";
        fs::write(&menu, &hidden).unwrap();
        install.write_entries(&lock, &trees[0], desktop).unwrap();
        assert_eq!(fs::read_to_string(&menu).unwrap(), hidden);
        fs::remove_file(&menu).unwrap();
        fs::write(&menu, "their own").unwrap();
        install.write_entries(&lock, &trees[0], desktop).unwrap();
        assert_eq!(fs::read_to_string(&menu).unwrap(), "their own");

        // One that cannot be written does not hold up the others.
        fs::remove_file(&own).unwrap();
        fs::create_dir(&own).unwrap();
        symlink(install.prefix().join(shared(1)), &login).unwrap();
        assert!(install.write_entries(&lock, &trees[0], desktop).is_err());
        assert_eq!(fs::read_link(&login).unwrap(), own_login);
    }

    #[test]
    fn writing_an_entry_syncs_the_entries_and_link_directories() {
        let (fixture, trees) = Fixture::new(&["0.2.20"]);
        let (install, lock) = (&fixture.install, fixture.lock());
        let share = trees[0].root().join("share/applications");
        fs::create_dir_all(&share).unwrap();
        fs::write(share.join(ENTRIES[0].file), BROUGHT[0]).unwrap();
        install.write_starter(&lock).unwrap();

        let home = tempfile::tempdir().unwrap();
        let (data, config) = (home.path().join("data"), home.path().join("config"));
        let applications = data.join("applications");
        fs::create_dir_all(&applications).unwrap();
        let menu = applications.join(ENTRIES[0].file);
        symlink(
            install
                .prefix()
                .join("current/share/applications")
                .join(ENTRIES[0].file),
            &menu,
        )
        .unwrap();
        let desktop = Desktop {
            data: &data,
            config: &config,
        };

        // Pre-create `entries/` so the cuts cover: 0 = entry rename,
        // 1 = entries/ dir sync, 2 = symlink rename, 3 = applications/ dir sync.
        let entries_dir = install.prefix().join(FOLDER);
        fs::create_dir(&entries_dir).unwrap();

        crate::cut::after(1);
        let err = install
            .write_entries(&lock, &trees[0], desktop)
            .unwrap_err();
        assert!(crate::cut::never());
        assert!(
            matches!(&err, crate::Error::Io { path, .. } if Path::new(path) == entries_dir),
            "expected sync of entries dir, got {err:?}"
        );
        // The entry was already renamed before the sync cut, so remove it to
        // exercise the full sequence through the desktop link directory sync.
        fs::remove_file(entries_dir.join(ENTRIES[0].file)).unwrap();

        crate::cut::after(3);
        let err = install
            .write_entries(&lock, &trees[0], desktop)
            .unwrap_err();
        assert!(crate::cut::never());
        assert!(
            matches!(&err, crate::Error::Io { path, .. } if Path::new(path) == applications),
            "expected sync of applications dir, got {err:?}"
        );
    }
}

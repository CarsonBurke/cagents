//! The folder an installation lives in, its links, and the lock around them.

use crate::{
    At, Error, FileList, LIST_NAME, Part, Result, invalid,
    list::{BASE_ONLY, Entry, plain_name, version_in},
    state::now,
};
use cagents_os::{process::current_executable, user_runtime::current_uid};
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub(crate) const VERSIONS: &str = "versions";
pub(crate) const CURRENT: &str = "current";
pub(crate) const PREVIOUS: &str = "previous";
pub(crate) const NEXT: &str = "next";
const LOCK: &str = ".stage.lock";
const INCOMING: &str = "incoming";
const TRASH: &str = "trash";
const MARKER: &str = ".cagents-install-root";
const MARKER_TEXT: &str = "cagents install root";
/// What every version has, whichever parts of it are installed.
const CORE: [&str; 2] = ["bin/cagents", "bin/cagentsd"];
/// Changes under the lock take milliseconds, so whoever waits longer than
/// this waits for something that is stuck.
const LOCK_PATIENCE: Duration = Duration::from_secs(2);
const LOCK_RETRY: Duration = Duration::from_millis(10);
const LIST_LIMIT: u64 = 16 << 20;

/// An installation made by the installer, owned by this user alone.
#[derive(Clone, Debug)]
pub struct Install {
    prefix: PathBuf,
}

/// One version's folder. Its name is not its version: ask [`Tree::version`].
#[derive(Clone, Debug)]
pub struct Tree {
    name: String,
    root: PathBuf,
    list: Option<FileList>,
    /// Why its list cannot be read, if it has one.
    damage: Option<String>,
}

/// Held while something changes the installation, for milliseconds: never
/// across a download, a question or another program's work.
#[derive(Debug)]
pub struct Lock {
    prefix: PathBuf,
    file: File,
}

impl Drop for Lock {
    /// Closing the file is not enough: a program that another thread is
    /// starting has it open as well until it runs.
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

impl Install {
    /// The installation at `prefix`.
    pub fn at(prefix: &Path) -> Result<Self> {
        let prefix = prefix.canonicalize().at(prefix)?;
        let marker = prefix.join(MARKER);
        let own = |metadata: &fs::Metadata| metadata.uid() == current_uid();
        let marked = fs::symlink_metadata(&marker)
            .is_ok_and(|metadata| metadata.is_file() && own(&metadata) && metadata.len() <= 64)
            && fs::read_to_string(&marker)
                .at(&marker)?
                .trim_end_matches('\n')
                == MARKER_TEXT;
        if !marked {
            return Err(Error::NotInstalled);
        }
        for folder in [prefix.clone(), prefix.join(VERSIONS)] {
            let metadata = fs::symlink_metadata(&folder).at(&folder)?;
            if !metadata.is_dir() || !own(&metadata) || metadata.mode() & 0o022 != 0 {
                return Err(invalid(format!(
                    "{} can be changed by others",
                    folder.display()
                )));
            }
        }
        Ok(Self { prefix })
    }

    /// The installation the running program belongs to, and its version
    /// there, which need not be the selected one.
    pub fn of_running() -> Result<(Self, Tree)> {
        let program = current_executable().at(Path::new("this program"))?;
        Self::of(&program)
    }

    /// The installation and version `program` belongs to.
    pub fn of(program: &Path) -> Result<(Self, Tree)> {
        let program = program.canonicalize().at(program)?;
        let named = |path: &Path, name: &str| path.file_name().is_some_and(|it| it == name);
        let root = program
            .parent()
            .filter(|bin| named(bin, "bin"))
            .and_then(Path::parent)
            .ok_or(Error::NotInstalled)?;
        let versions = root
            .parent()
            .filter(|versions| named(versions, VERSIONS))
            .ok_or(Error::NotInstalled)?;
        let install = Self::at(versions.parent().ok_or(Error::NotInstalled)?)?;
        let name = root.file_name().and_then(|name| name.to_str());
        let tree = install.tree(name.ok_or(Error::NotInstalled)?)?;
        Ok((install, tree))
    }

    pub fn prefix(&self) -> &Path {
        &self.prefix
    }

    /// The version that starts, which every installation has. Another one may
    /// run that has not proven itself yet, or was started by hand.
    pub fn current(&self) -> Result<Tree> {
        let name = self
            .link(CURRENT)?
            .ok_or_else(|| invalid("this installation has no selected version"))?;
        self.tree(&name)
    }

    /// The version from before [`Install::current`], if it is still there and
    /// worked here.
    pub fn previous(&self) -> Result<Option<Tree>> {
        self.linked(PREVIOUS)
    }

    /// The version to go back to from the one that runs: the selected one
    /// until `running` has proven itself, then the one before it. Never one
    /// that did not work here, nor one further back in its place while
    /// `running` is new: they were not tried out together. One that was taken
    /// back worked here, so it still is a way back.
    pub fn before(&self, running: &Tree) -> Result<Option<Tree>> {
        let before = match self.linked(CURRENT)? {
            Some(current) if current.name() == running.name() => self.previous()?,
            current => current,
        };
        let state = self.state();
        Ok(before.filter(|before| !state.has_failed(before.name())))
    }

    /// The version that is ready to run: complete, verified and tried out
    /// together with [`Install::current`].
    pub fn next(&self) -> Result<Option<Tree>> {
        self.linked(NEXT)
    }

    /// Says that `tree` is ready to run, or that nothing is.
    pub fn set_next(&self, lock: &Lock, tree: Option<&Tree>) -> Result<()> {
        self.check(lock)?;
        match tree {
            Some(tree) => {
                self.owns(tree)?;
                tree.complete()?;
                self.point(NEXT, tree)?;
            }
            None => self.remove(NEXT)?,
        }
        self.sync()
    }

    /// The version in the folder `name`, whatever it is linked as. One whose
    /// list is damaged can still run, but is not [`Tree::complete`].
    pub fn tree(&self, name: &str) -> Result<Tree> {
        Tree::read(name, self.prefix.join(VERSIONS).join(name))
    }

    /// Every version's folder.
    pub fn trees(&self) -> Result<Vec<String>> {
        let versions = self.prefix.join(VERSIONS);
        let mut names = Vec::new();
        for entry in fs::read_dir(&versions).at(&versions)? {
            let entry = entry.at(&versions)?;
            if entry.file_type().at(&versions)?.is_dir()
                && let Some(name) = entry.file_name().to_str()
                && plain_name(name)
            {
                names.push(name.to_owned());
            }
        }
        names.sort();
        Ok(names)
    }

    /// Where a version is put together before it is one, on the same disk.
    pub fn incoming(&self) -> PathBuf {
        self.prefix.join(INCOMING)
    }

    /// Where versions go that are being deleted.
    pub fn trash(&self) -> PathBuf {
        self.incoming().join(TRASH)
    }

    /// Takes in the version somebody put together in `folder`, whose files
    /// are on disk already, in place of a damaged one of the same name.
    pub fn add(&self, lock: &Lock, folder: &Path, name: &str) -> Result<Tree> {
        self.check(lock)?;
        Tree::read(name, folder.to_owned())?.complete()?;
        if self.link(CURRENT)?.as_deref() == Some(name) {
            return Err(invalid(format!("{name} is the selected version")));
        }
        let versions = self.prefix.join(VERSIONS);
        let root = versions.join(name);
        if fs::symlink_metadata(&root).is_ok() {
            // Something may still run from it, so only `collect` deletes it.
            let away = self.discarded(name)?;
            fs::rename(&root, &away).at(&root)?;
        }
        fs::rename(folder, &root).at(&root)?;
        sync_folder(&versions)?;
        self.tree(name)
    }

    /// A name in the trash for the version `name` that nothing had before:
    /// whoever is emptying the trash may be about to delete that one.
    pub(crate) fn discarded(&self, name: &str) -> Result<PathBuf> {
        let trash = self.trash();
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&trash)
            .at(&trash)?;
        (now().as_nanos()..)
            .map(|number| trash.join(format!("{name}~{number}")))
            .find(|path| fs::symlink_metadata(path).is_err())
            .ok_or_else(|| invalid("there is no end of deleted versions"))
    }

    /// Waits a moment for whoever else changes this installation.
    pub fn lock(&self) -> Result<Lock> {
        self.lock_within(LOCK_PATIENCE)
    }

    /// [`Install::lock`] for a change that can't be put off as easily.
    pub fn lock_within(&self, patience: Duration) -> Result<Lock> {
        let path = self.prefix.join(LOCK);
        let deadline = Instant::now() + patience;
        loop {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)
                .at(&path)?;
            match file.try_lock() {
                Ok(()) => {
                    // The uninstaller removes the file, and a new installation
                    // makes another.
                    let named = fs::symlink_metadata(&path);
                    let held = file.metadata().at(&path)?;
                    if named.is_ok_and(|it| (it.dev(), it.ino()) == (held.dev(), held.ino())) {
                        return Ok(Lock {
                            prefix: self.prefix.clone(),
                            file,
                        });
                    }
                }
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(error)) => return Err(error).at(&path),
            }
            if Instant::now() >= deadline {
                return Err(Error::Busy);
            }
            std::thread::sleep(LOCK_RETRY);
        }
    }

    pub(crate) fn check(&self, lock: &Lock) -> Result<()> {
        if lock.prefix == self.prefix {
            Ok(())
        } else {
            Err(invalid("the lock is another installation's"))
        }
    }

    /// Refuses a version of another installation: a link here would lead
    /// nowhere.
    pub(crate) fn owns(&self, tree: &Tree) -> Result<()> {
        if tree.root == self.prefix.join(VERSIONS).join(&tree.name) {
            Ok(())
        } else {
            Err(invalid("the version is another installation's"))
        }
    }

    /// The folder name behind a link, or `None` without one.
    pub(crate) fn link(&self, link: &str) -> Result<Option<String>> {
        let path = self.prefix.join(link);
        let target = match fs::read_link(&path) {
            Ok(target) => target,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).at(&path),
        };
        target
            .strip_prefix(VERSIONS)
            .ok()
            .and_then(Path::to_str)
            .filter(|name| plain_name(name))
            .map(|name| Some(name.to_owned()))
            .ok_or_else(|| invalid(format!("{} does not name a version", path.display())))
    }

    /// Whether `link` names `tree`. One that is damaged names nothing.
    pub(crate) fn leads_to(&self, link: &str, tree: &Tree) -> bool {
        self.link(link)
            .is_ok_and(|name| name.as_deref() == Some(tree.name()))
    }

    fn linked(&self, link: &str) -> Result<Option<Tree>> {
        let Some(name) = self.link(link)? else {
            return Ok(None);
        };
        match self.tree(&name) {
            Ok(tree) => Ok(Some(tree)),
            Err(Error::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Points `link` at `tree` in one step.
    pub(crate) fn point(&self, link: &str, tree: &Tree) -> Result<()> {
        let path = self.prefix.join(link);
        let new = temporary_in(&self.prefix, link)?;
        symlink(tree.target(), &new).at(&new)?;
        let pointed = self.rename(&new, &path);
        if pointed.is_err() {
            let _ = fs::remove_file(&new);
        }
        pointed
    }

    pub(crate) fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        #[cfg(test)]
        crate::cut::here().at(to)?;
        fs::rename(from, to).at(to)
    }

    /// The version `name` no longer waits.
    pub(crate) fn unset_next(&self, name: &str) -> Result<()> {
        if self.link(NEXT)?.as_deref() == Some(name) {
            self.remove(NEXT)?;
        }
        Ok(())
    }

    pub(crate) fn remove(&self, name: &str) -> Result<()> {
        let path = self.prefix.join(name);
        #[cfg(test)]
        crate::cut::here().at(&path)?;
        match fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error).at(&path),
            _ => Ok(()),
        }
    }

    /// Replaces a small file in one step, for good once this returns.
    pub(crate) fn replace(&self, name: &str, bytes: &[u8], mode: u32) -> Result<()> {
        let path = self.prefix.join(name);
        let parent = path.parent().unwrap_or(&self.prefix);
        let new = temporary_in(parent, name)?;
        let write = || -> io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&new)?;
            file.write_all(bytes)?;
            file.set_permissions(fs::Permissions::from_mode(mode))?;
            file.sync_all()
        };
        let written = write()
            .at(&path)
            .and_then(|()| self.rename(&new, &path))
            .and_then(|()| self.sync_at(parent));
        if written.is_err() {
            // On a full disk every byte helps.
            let _ = fs::remove_file(&new);
        }
        written
    }

    /// Makes the renames in `folder` survive a power cut.
    pub(crate) fn sync_at(&self, folder: &Path) -> Result<()> {
        #[cfg(test)]
        crate::cut::here().at(folder)?;
        sync_folder(folder)
    }

    /// Makes the renames so far survive a power cut.
    pub(crate) fn sync(&self) -> Result<()> {
        self.sync_at(&self.prefix)
    }
}

impl Tree {
    fn read(name: &str, root: PathBuf) -> Result<Self> {
        if !plain_name(name) {
            return Err(invalid(format!("{name:?} is not a version's folder")));
        }
        if !fs::symlink_metadata(&root).at(&root)?.is_dir() {
            return Err(invalid(format!("{} is not a folder", root.display())));
        }
        let path = root.join(LIST_NAME);
        let list = match read_bounded(&path, LIST_LIMIT) {
            Ok(bytes) => FileList::parse(&bytes).map(Some),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).at(&path),
        };
        let (list, damage) = match list {
            Ok(list) => (list, None),
            Err(error) => (None, Some(error.to_string())),
        };
        Ok(Self {
            name: name.to_owned(),
            root,
            list,
            damage,
        })
    }

    /// The folder's name. Two builds of one version have different ones.
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn program(&self, name: &str) -> PathBuf {
        self.root.join("bin").join(name)
    }

    pub fn version(&self) -> &str {
        self.list
            .as_ref()
            .map_or_else(|| version_in(&self.name), |list| &list.version)
    }

    /// The protocol its service speaks; versions without a list don't say.
    pub fn protocol(&self) -> Option<u32> {
        self.list.as_ref().map(|list| list.protocol)
    }

    /// The protocols its service answers; versions without a list don't say.
    pub fn protocols(&self) -> Option<std::ops::RangeInclusive<u32>> {
        self.list
            .as_ref()
            .map(|list| list.oldest_protocol.unwrap_or(list.protocol)..=list.protocol)
    }

    /// Whether its service answers a program that speaks `protocol`; not
    /// known of a version without a list.
    pub fn serves(&self, protocol: u32) -> Option<bool> {
        self.protocols().map(|served| served.contains(&protocol))
    }

    pub fn list(&self) -> Option<&FileList> {
        self.list.as_ref()
    }

    /// Whether it has only what a computer without a screen needs.
    pub fn base_only(&self) -> bool {
        (self.list.is_some() || self.damage.is_some()) && self.name.ends_with(BASE_ONLY)
    }

    /// The files that belong in this folder, none for a version without a
    /// list.
    pub fn files(&self) -> impl Iterator<Item = &Entry> {
        let base_only = self.base_only();
        self.list
            .iter()
            .flat_map(|list| &list.files)
            .filter(move |file| !base_only || file.part == Part::Base)
    }

    /// What a link to it says.
    fn target(&self) -> PathBuf {
        Path::new(VERSIONS).join(&self.name)
    }

    /// Whether every file is there with its size and permissions. Their
    /// contents were verified when they were put there.
    pub fn complete(&self) -> Result<()> {
        if let Some(damage) = &self.damage {
            return Err(invalid(damage.as_str()));
        }
        has_programs(&self.root)?;
        for file in self.files() {
            check_file(&self.root.join(&file.path), |metadata| {
                metadata.len() == file.size && metadata.mode() & 0o777 == file.mode
            })?;
        }
        Ok(())
    }
}

/// Whether the version in the folder `root` can be started at all.
pub(crate) fn has_programs(root: &Path) -> Result<()> {
    CORE.iter()
        .try_for_each(|program| check_file(&root.join(program), |it| it.mode() & 0o100 != 0))
}

fn check_file(path: &Path, matches: impl Fn(&fs::Metadata) -> bool) -> Result<()> {
    let metadata = fs::symlink_metadata(path).at(path)?;
    if metadata.is_file() && matches(&metadata) {
        Ok(())
    } else {
        Err(invalid(format!("{} is damaged", path.display())))
    }
}

/// Where the next `name` is made inside `folder`, under the lock, cleared of
/// what an earlier attempt left.
fn temporary_in(folder: &Path, name: &str) -> Result<PathBuf> {
    let file = name.rsplit('/').next().unwrap_or(name);
    let new = folder.join(format!(".{file}.new"));
    match fs::remove_file(&new) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error).at(&new),
        _ => Ok(new),
    }
}

fn sync_folder(folder: &Path) -> Result<()> {
    File::open(folder).and_then(|it| it.sync_all()).at(folder)
}

/// Reads a file that is not worth reading if it is larger than `limit`; then,
/// and if it is no file, the error is [`io::ErrorKind::InvalidData`].
pub(crate) fn read_bounded(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    use io::Read;

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not a file"));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "too large"));
    }
    Ok(bytes)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::list::tests::sample;
    use std::process::Command;
    use tempfile::TempDir;

    pub(crate) struct Fixture {
        pub(crate) install: Install,
        _folder: TempDir,
    }

    impl Fixture {
        /// An installation with one selected version for each of `versions`,
        /// the first of them selected.
        pub(crate) fn new(versions: &[&str]) -> (Self, Vec<Tree>) {
            let folder = tempfile::tempdir().unwrap();
            let prefix = folder.path().join("install");
            fs::create_dir(&prefix).unwrap();
            fs::create_dir(prefix.join(VERSIONS)).unwrap();
            for private in [prefix.clone(), prefix.join(VERSIONS)] {
                fs::set_permissions(private, fs::Permissions::from_mode(0o700)).unwrap();
            }
            fs::write(prefix.join(MARKER), format!("{MARKER_TEXT}\n")).unwrap();
            let install = Install::at(&prefix).unwrap();
            let trees: Vec<_> = versions
                .iter()
                .map(|version| add_tree(&install, version))
                .collect();
            let fixture = Self {
                install,
                _folder: folder,
            };
            if let Some(first) = trees.first() {
                fixture.install.select(&fixture.lock(), first).unwrap();
            }
            (fixture, trees)
        }

        pub(crate) fn lock(&self) -> Lock {
            self.install.lock().unwrap()
        }
    }

    /// Another program writes it, and has ended when this returns: one that a
    /// parallel test starts meanwhile would hold a file this one has open for
    /// writing, and then it could not be run.
    pub(crate) fn write_program(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let written = Command::new("/bin/sh")
            .args(["-c", r#"printf %s "$2" > "$1" && chmod 755 "$1""#, "write"])
            .arg(path)
            .arg(text)
            .status();
        assert!(written.unwrap().success());
    }

    /// A complete version whose programs print their folder's name.
    pub(crate) fn add_tree(install: &Install, version: &str) -> Tree {
        let program = format!("#!/bin/sh\necho {version} \"$@\"\n");
        let files: &[(&str, &[u8])] = &[
            ("bin/cagents", program.as_bytes()),
            ("bin/cagentsd", program.as_bytes()),
        ];
        let bytes = serde_json::to_vec(&sample(version, files)).unwrap();
        let name = FileList::parse(&bytes).unwrap().tree_name(&bytes, false);
        let root = install.prefix().join(VERSIONS).join(&name);
        for (path, _) in files {
            write_program(&root.join(path), &program);
        }
        fs::write(root.join(LIST_NAME), bytes).unwrap();
        install.tree(&name).unwrap()
    }

    #[test]
    fn a_program_finds_its_installation_and_its_version_there() {
        let (fixture, trees) = Fixture::new(&["0.2.20", "0.2.21"]);
        let (install, tree) = Install::of(&trees[1].program("cagentsd")).unwrap();
        assert_eq!(install.prefix(), fixture.install.prefix());
        assert_eq!(tree.version(), "0.2.21");
        assert_eq!(tree.protocol(), Some(332));
        assert_eq!(
            [330, 331, 332, 333].map(|protocol| tree.serves(protocol)),
            [Some(false), Some(true), Some(true), Some(false)]
        );
        assert_ne!(tree.name(), tree.version());
        // Through the link a person's shell uses, too.
        let through = fixture.install.prefix().join("current/bin/cagents");
        assert_eq!(Install::of(&through).unwrap().1.version(), "0.2.20");
        assert!(matches!(
            Install::of(Path::new("/bin/sh")),
            Err(Error::NotInstalled)
        ));
    }

    #[test]
    fn a_version_from_before_the_lists_is_named_by_its_folder() {
        let (fixture, _) = Fixture::new(&["0.2.20"]);
        let root = fixture.install.prefix().join("versions/0.2.19");
        for program in CORE {
            write_program(&root.join(program), "");
        }
        let tree = fixture.install.tree("0.2.19").unwrap();
        assert_eq!(tree.version(), "0.2.19");
        assert_eq!(tree.protocol(), None);
        assert_eq!(tree.serves(331), None);
        tree.complete().unwrap();
        fixture.install.select(&fixture.lock(), &tree).unwrap();
        assert_eq!(fixture.install.current().unwrap().name(), "0.2.19");
    }

    #[test]
    fn a_damaged_version_is_never_selected() {
        let (fixture, trees) = Fixture::new(&["0.2.20", "0.2.21"]);
        let program = trees[1].program("cagentsd");
        let whole = fs::read_to_string(&program).unwrap();
        let lock = fixture.lock();
        for damage in [
            &(|| fs::write(&program, "short").unwrap()) as &dyn Fn(),
            &|| fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap(),
            &|| fs::remove_file(&program).unwrap(),
        ] {
            damage();
            assert!(fixture.install.select(&lock, &trees[1]).is_err());
            assert!(fixture.install.set_next(&lock, Some(&trees[1])).is_err());
            write_program(&program, &whole);
        }
        assert_eq!(fixture.install.current().unwrap().version(), "0.2.20");
        fixture.install.select(&lock, &trees[1]).unwrap();
    }

    #[test]
    fn a_version_with_a_damaged_list_still_runs_and_can_be_left() {
        let (fixture, trees) = Fixture::new(&["0.2.20", "0.2.21-rc.1"]);
        let install = &fixture.install;
        install.keep(&fixture.lock(), &trees[1]).unwrap();
        let list = trees[1].root().join(LIST_NAME);
        let whole = fs::read(&list).unwrap();
        for damage in [&b"{"[..], b"", &whole[..whole.len() - 2]] {
            fs::write(&list, damage).unwrap();
            let (_, tree) = Install::of(&trees[1].program("cagentsd")).unwrap();
            assert_eq!(tree.version(), "0.2.21-rc.1");
            assert_eq!(tree.protocol(), None);
            assert!(tree.complete().is_err());
            assert!(install.set_next(&fixture.lock(), Some(&tree)).is_err());
        }
        install.keep(&fixture.lock(), &trees[0]).unwrap();
        assert_eq!(install.current().unwrap().version(), "0.2.20");
    }

    #[test]
    fn a_base_only_version_does_not_miss_its_window() {
        let (fixture, _) = Fixture::new(&["0.2.20"]);
        let mut value = sample(
            "0.2.21",
            &[("bin/cagents", b""), ("bin/cagentsd", b""), ("ui", b"")],
        );
        value["files"][2]["part"] = serde_json::json!("desktop");
        let bytes = serde_json::to_vec(&value).unwrap();
        let list = FileList::parse(&bytes).unwrap();
        for (base_only, complete) in [(true, true), (false, false)] {
            let name = list.tree_name(&bytes, base_only);
            let root = fixture.install.prefix().join(VERSIONS).join(&name);
            for program in CORE {
                write_program(&root.join(program), "");
            }
            fs::write(root.join(LIST_NAME), &bytes).unwrap();
            let tree = fixture.install.tree(&name).unwrap();
            assert_eq!(tree.version(), "0.2.21");
            assert_eq!(tree.base_only(), base_only);
            assert_eq!(tree.complete().is_ok(), complete);
        }
    }

    #[test]
    fn a_folder_others_can_change_is_not_an_installation() {
        let (fixture, _) = Fixture::new(&["0.2.20"]);
        let prefix = fixture.install.prefix();
        fs::set_permissions(prefix, fs::Permissions::from_mode(0o770)).unwrap();
        assert!(Install::at(prefix).is_err());
        fs::set_permissions(prefix, fs::Permissions::from_mode(0o700)).unwrap();
        Install::at(prefix).unwrap();
        fs::write(prefix.join(MARKER), "something else").unwrap();
        assert!(matches!(Install::at(prefix), Err(Error::NotInstalled)));
    }

    #[test]
    fn links_out_of_the_installation_are_refused() {
        let (fixture, _) = Fixture::new(&["0.2.20"]);
        let link = fixture.install.prefix().join(CURRENT);
        for target in [
            "/usr",
            "versions/../..",
            "versions",
            "versions/a/b",
            "elsewhere/0.2.20",
        ] {
            fs::remove_file(&link).unwrap();
            symlink(target, &link).unwrap();
            assert!(fixture.install.current().is_err(), "{target}");
        }
    }

    #[test]
    fn only_one_changes_an_installation_at_a_time() {
        let (fixture, _) = Fixture::new(&["0.2.20"]);
        let held = fixture.lock();
        assert!(matches!(fixture.install.lock(), Err(Error::Busy)));
        // As a program has it that is being started meanwhile.
        let _inherited = held.file.try_clone().unwrap();
        drop(held);
        let (other, _) = Fixture::new(&["0.2.20"]);
        let foreign = other.lock();
        assert!(fixture.install.set_next(&foreign, None).is_err());
        // Nor with a version that is not there.
        let tree = other.install.current().unwrap();
        let lock = fixture.lock();
        assert!(fixture.install.set_next(&lock, Some(&tree)).is_err());
        assert!(fixture.install.select(&lock, &tree).is_err());
    }

    #[test]
    fn a_link_to_a_version_that_was_deleted_is_no_link() {
        let (fixture, trees) = Fixture::new(&["0.2.20", "0.2.21"]);
        fixture
            .install
            .set_next(&fixture.lock(), Some(&trees[1]))
            .unwrap();
        assert_eq!(fixture.install.next().unwrap().unwrap().version(), "0.2.21");
        fs::remove_dir_all(trees[1].root()).unwrap();
        assert!(fixture.install.next().unwrap().is_none());
    }

    #[test]
    fn a_finished_version_takes_the_place_of_a_damaged_one() {
        let (fixture, trees) = Fixture::new(&["0.2.20", "0.2.21"]);
        let (install, name) = (&fixture.install, trees[1].name());
        let ready = install.incoming().join(name);
        fs::create_dir_all(install.incoming()).unwrap();
        fs::rename(trees[1].root(), &ready).unwrap();
        let lock = fixture.lock();
        write_program(&trees[1].program("cagents"), "damaged");
        // One that is not complete leaves everything as it was.
        let program = ready.join("bin/cagents");
        let whole = fs::read_to_string(&program).unwrap();
        fs::remove_file(&program).unwrap();
        assert!(install.add(&lock, &ready, name).is_err());
        assert!(ready.exists() && trees[1].root().exists());
        write_program(&program, &whole);
        let added = install.add(&lock, &ready, name).unwrap();
        assert_eq!(added.version(), "0.2.21");
        assert!(!ready.exists());
        // What was there may still be running.
        assert_eq!(fs::read_dir(install.trash()).unwrap().count(), 1);
        let current = trees[0].name();
        assert!(install.add(&lock, added.root(), current).is_err());
        assert!(install.add(&lock, added.root(), "../out").is_err());
        added.complete().unwrap();
        trees[0].complete().unwrap();
    }

    #[test]
    fn setting_and_clearing_next_syncs_the_prefix_directory() {
        let (fixture, trees) = Fixture::new(&["0.2.20", "0.2.21"]);
        let (install, lock) = (&fixture.install, fixture.lock());
        // Step 0 is the symlink rename; step 1 is the prefix directory sync.
        crate::cut::after(1);
        let err = install.set_next(&lock, Some(&trees[1])).unwrap_err();
        assert!(crate::cut::never());
        assert!(
            matches!(&err, Error::Io { path, .. } if Path::new(path) == install.prefix()),
            "{err:?}"
        );
        install.set_next(&lock, Some(&trees[1])).unwrap();

        // Step 0 is the unlink; step 1 is the prefix directory sync.
        crate::cut::after(1);
        let err = install.set_next(&lock, None).unwrap_err();
        assert!(crate::cut::never());
        assert!(
            matches!(&err, Error::Io { path, .. } if Path::new(path) == install.prefix()),
            "{err:?}"
        );
        install.set_next(&lock, None).unwrap();
        assert!(install.next().unwrap().is_none());
    }
}

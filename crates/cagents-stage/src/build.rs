//! Building a complete version from what is here and what has to be fetched.
//!
//! Most files of a new version are the same as in the one that runs, and
//! many of the others differ little. So each file comes from the first of
//! these that works: the same file in a version that is here, a patch for an
//! older one, the whole file.

use crate::{Error, Event, FetchError, Patience, Release, Result, Stager, failed, frame::unpack};
use cagents_install::{Digest, Entry, Install, LIST_NAME, Part, Span, Tree};
use sha2::{Digest as _, Sha256};
use std::{
    cell::Cell,
    collections::{BTreeSet, HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// Two wanted parts this close together are read in one request, since
/// asking again takes as long as reading past what lies between them.
const GAP: u64 = 256 << 10;
/// Left free for everything else on the disk.
const SPARE: u64 = 256 << 20;
/// Every round either finishes or rules out one way of making a file, and
/// there are few of those: fetch, use a whole file instead of a patch, copy
/// what is equal, replace what was copied from a damaged one.
const ROUNDS: usize = 8;
const REPORT_EVERY: Duration = Duration::from_millis(250);

pub(crate) struct Build<'a> {
    install: &'a Install,
    stager: &'a Stager<'a>,
    release: &'a Release,
    name: String,
    files: Vec<&'a Entry>,
    /// The version as far as it is finished, and compressed parts of it.
    folder: PathBuf,
    parts: PathBuf,
}

/// Compressed bytes to fetch, and what they turn into.
struct Want<'a> {
    file: &'a Entry,
    span: Span,
    /// What the file is made from, if the bytes are a patch.
    older: Option<PathBuf>,
}

impl<'a> Build<'a> {
    pub(crate) fn new(stager: &'a Stager<'a>, release: &'a Release, name: String) -> Result<Self> {
        let incoming = stager.install.incoming();
        let build = Self {
            install: stager.install,
            stager,
            release,
            files: release
                .list
                .files
                .iter()
                .filter(|file| !stager.base_only || file.part == Part::Base)
                .collect(),
            folder: incoming.join(&name),
            parts: incoming.join("parts"),
            name,
        };
        // What is on its way out is not ours to delete.
        let trash = stager.install.trash();
        clean(&incoming, &[&build.folder, &build.parts, &trash])?;
        let wanted: HashSet<String> = build
            .files
            .iter()
            .flat_map(|file| {
                let patches = file.patches.iter().map(|patch| patch.span.sha256);
                patches.chain([file.piece.sha256])
            })
            .map(|part| part.to_string())
            .collect();
        for folder in [&build.folder, &build.parts] {
            make_folder(folder)?;
        }
        let kept: Vec<_> = wanted.iter().map(|part| build.parts.join(part)).collect();
        clean(&build.parts, &kept.iter().collect::<Vec<_>>())?;
        Ok(build)
    }

    pub(crate) fn run(
        &self,
        report: &mut dyn FnMut(Event),
        patience: &mut Patience,
    ) -> Result<Tree> {
        let mut here = self.sources()?;
        let mut verified = HashSet::new();
        // Patches that did not lead to the right file.
        let mut useless = HashSet::new();
        for round in 0..ROUNDS {
            let wants = self.link(&here, &useless)?;
            if round == 0 {
                let missing = |want: &Want| want.span.size - self.received(want);
                report(Event::Found {
                    version: self.release.list.version.clone(),
                    size: wants.iter().map(missing).sum(),
                });
            }
            if !wants.is_empty() {
                self.check_space(&wants)?;
                self.fetch(&wants, report, patience, &mut |want, part| {
                    let made = self.make(want, part)?;
                    if made {
                        verified.insert(want.file.path.as_str());
                        here.insert(want.file.sha256, self.folder.join(&want.file.path));
                    } else if want.older.is_some() {
                        useless.insert(want.span.sha256);
                    }
                    Ok(made || want.older.is_some())
                })?;
                // Files that are equal to one that was just made, or need
                // another way.
                continue;
            }
            report(Event::Verifying {
                version: self.release.list.version.clone(),
            });
            let damaged = self.verify(&verified)?;
            if damaged.is_empty() {
                return self.finish();
            }
            for file in damaged {
                tracing::warn!(
                    path = file.path,
                    "a file copied from an older version is damaged"
                );
                here.remove(&file.sha256);
            }
        }
        Err(Error::Invalid(
            "the new version's files keep coming out damaged".into(),
        ))
    }

    /// Where files with known contents lie, the version that runs first.
    fn sources(&self) -> Result<HashMap<Digest, PathBuf>> {
        let mut here = HashMap::new();
        let current = self.install.current()?.name().to_owned();
        let others = self.install.trees()?;
        let others = others.into_iter().filter(|name| *name != current);
        for name in [current.clone()].into_iter().chain(others) {
            let tree = match self.install.tree(&name) {
                Ok(tree) => tree,
                Err(error) => {
                    tracing::warn!(%error, name, "skipped a version that cannot be read");
                    continue;
                }
            };
            if tree.list().is_some() {
                for file in tree.files() {
                    here.entry(file.sha256)
                        .or_insert_with(|| tree.root().join(&file.path));
                }
                continue;
            }
            // From before there were lists: look at the files that could be
            // of use.
            for file in &self.files {
                let path = tree.root().join(&file.path);
                let useful = fs::symlink_metadata(&path).is_ok_and(|metadata| {
                    metadata.is_file() && (metadata.len() == file.size || !file.patches.is_empty())
                });
                if useful && let Ok(digest) = hash(&path) {
                    here.entry(digest).or_insert(path);
                }
            }
        }
        Ok(here)
    }

    /// Puts every file in place that is here already and returns what has to
    /// be fetched, once for files with the same contents.
    fn link(
        &self,
        here: &HashMap<Digest, PathBuf>,
        useless: &HashSet<Digest>,
    ) -> Result<Vec<Want<'a>>> {
        let mut wants = Vec::new();
        let mut asked = HashSet::new();
        for &file in &self.files {
            let path = self.folder.join(&file.path);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|error| failed(parent, &error))?;
            }
            if is_whole(&path, file) {
                continue;
            }
            if file.size == 0 {
                make_empty(&path, file.mode).map_err(|error| failed(&path, &error))?;
                continue;
            }
            if let Some(source) = here.get(&file.sha256).filter(|source| **source != path) {
                match duplicate(source, &path, file.mode) {
                    Ok(()) => continue,
                    Err(error) if is_full(&error) => {
                        return Err(Error::Space { missing: file.size });
                    }
                    Err(error) => {
                        tracing::warn!(%error, source = %source.display(), "could not copy a file");
                    }
                }
            }
            if !asked.insert(file.sha256) {
                continue;
            }
            let patch = file
                .patches
                .iter()
                .filter(|patch| !useless.contains(&patch.span.sha256))
                .filter_map(|patch| Some((patch.span, here.get(&patch.from)?.clone())))
                .min_by_key(|(span, _)| span.size)
                .filter(|(span, _)| span.size < file.piece.size);
            let (span, older) = match patch {
                Some((span, older)) => (span, Some(older)),
                None => (file.piece, None),
            };
            wants.push(Want { file, span, older });
        }
        wants.sort_by_key(|want| want.span.offset);
        Ok(wants)
    }

    fn check_space(&self, wants: &[Want]) -> Result<()> {
        // Compressed parts are deleted one by one as they are used.
        let largest = wants.iter().map(|want| want.span.size).max().unwrap_or(0);
        let files: u64 = wants.iter().map(|want| want.file.size).sum();
        let needed = files + largest + SPARE;
        let free = free_space(&self.folder).map_err(|error| failed(&self.folder, &error))?;
        if free < needed {
            return Err(Error::Space {
                missing: needed - free,
            });
        }
        Ok(())
    }

    /// Fetches all `wants`, handing each one over as soon as it is complete.
    /// `done` says whether the bytes were good.
    fn fetch(
        &self,
        wants: &[Want<'a>],
        report: &mut dyn FnMut(Event),
        patience: &mut Patience,
        done: &mut dyn FnMut(&Want<'a>, &Path) -> Result<bool>,
    ) -> Result<()> {
        let version = &self.release.list.version;
        let size: u64 = wants.iter().map(|want| want.span.size).sum();
        let mut received: u64 = wants.iter().map(|want| self.received(want)).sum();
        let path = format!("download/v{version}/{}", self.release.list.pieces.name);
        let mut reported = Instant::now();
        let mut spoiled = HashSet::new();
        let mut next = 0;
        while next < wants.len() {
            let run = &wants[next..next + run_length(&wants[next..])];
            // Counted across the whole run, so that a connection which breaks
            // often but always brings something gets there.
            let progress = Cell::new(false);
            let read = self.read_run(run, &path, &mut |bytes| {
                progress.set(true);
                received += bytes;
                if reported.elapsed() >= REPORT_EVERY {
                    reported = Instant::now();
                    report(Event::Fetching {
                        version: version.clone(),
                        received,
                        size,
                    });
                }
            });
            if progress.get() {
                patience.progress();
            }
            let error = read?;
            // Whatever arrived whole is used, however the request ended.
            for want in run {
                if self.received(want) < want.span.size {
                    break;
                }
                let part = self.part(want);
                let good = hash(&part).map_err(|error| failed(&part, &error))? == want.span.sha256
                    && done(want, &part)?;
                remove_file(&part)?;
                if !good {
                    // A power cut can leave holes in it, once.
                    received -= want.span.size;
                    if !spoiled.insert(want.span.sha256) {
                        return Err(Error::Spoiled {
                            tree: self.name.clone(),
                            version: version.clone(),
                        });
                    }
                    break;
                }
                next += 1;
            }
            if let Some(error) = error {
                patience.after(error)?;
            }
        }
        Ok(())
    }

    /// Reads one stretch of the pieces into the parts it consists of, each
    /// from where it stopped the last time. Returns what ended it early.
    fn read_run(
        &self,
        run: &[Want],
        path: &str,
        arrived: &mut dyn FnMut(u64),
    ) -> Result<Option<FetchError>> {
        let Some(first) = run.iter().find(|want| self.received(want) < want.span.size) else {
            return Ok(None);
        };
        let start = first.span.offset + self.received(first);
        let end = run
            .last()
            .map_or(start, |last| last.span.offset + last.span.size);
        let mut stream = match self.stager.feed.fetch.range(path, start, end) {
            Ok(stream) => stream,
            Err(error) => return Ok(Some(error)),
        };
        let mut at = start;
        let mut buffer = vec![0; 128 << 10];
        for want in run {
            let from = want.span.offset + self.received(want);
            let to = want.span.offset + want.span.size;
            if from >= to || from < at {
                // Complete already. Its bytes, if they come again, are read
                // past below.
                continue;
            }
            let part = self.part(want);
            let mut file = OpenOptions::new()
                .append(true)
                .create(true)
                .mode(0o600)
                .open(&part)
                .map_err(|error| failed(&part, &error))?;
            while at < to {
                // First past what lies before it, then into it.
                let limit = if at < from { from - at } else { to - at };
                let most = buffer
                    .len()
                    .min(usize::try_from(limit).unwrap_or(usize::MAX));
                let read = match stream.read(&mut buffer[..most]) {
                    Ok(0) => {
                        return Ok(Some(FetchError::Offline(
                            "the connection ended early".into(),
                        )));
                    }
                    Ok(read) => read,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Ok(Some(FetchError::Offline(error.to_string()))),
                };
                if at >= from {
                    file.write_all(&buffer[..read]).map_err(|error| {
                        if is_full(&error) {
                            Error::Space { missing: to - at }
                        } else {
                            failed(&part, &error)
                        }
                    })?;
                    arrived(read as u64);
                }
                at += read as u64;
            }
        }
        Ok(None)
    }

    fn part(&self, want: &Want) -> PathBuf {
        self.parts.join(want.span.sha256.to_string())
    }

    /// How much of `want` is here. More than it should be is not it.
    fn received(&self, want: &Want) -> u64 {
        let part = self.part(want);
        let length = fs::symlink_metadata(&part).map_or(0, |metadata| metadata.len());
        if length > want.span.size {
            let _ = fs::remove_file(&part);
            return 0;
        }
        length
    }

    /// Makes the file `part` stands for. Returns whether it became the right
    /// one.
    fn make(&self, want: &Want, part: &Path) -> Result<bool> {
        let path = self.folder.join(&want.file.path);
        // A version that is here already may lack a file its list names. The
        // whole file helps then, and repairs that version's successor.
        if let Some(older) = &want.older
            && let Err(error) = File::open(older)
        {
            tracing::warn!(file = %older.display(), %error, "a version here is not complete");
            return Ok(false);
        }
        let new = self.parts.join("new");
        remove_file(&new)?;
        let made = unpack(part, want.older.as_deref(), &new, want.file.size);
        match made {
            Ok(digest) if digest == want.file.sha256 => {}
            Err(error) if is_full(&error) => {
                return Err(Error::Space {
                    missing: want.file.size,
                });
            }
            // What was fetched is not to blame for anything else.
            Err(error) if error.kind() != io::ErrorKind::InvalidData => {
                return Err(failed(&new, &error));
            }
            Ok(_) | Err(_) => {
                tracing::warn!(
                    path = want.file.path,
                    patch = want.older.is_some(),
                    error = made.err().map(tracing::field::display),
                    "what was fetched did not become the right file"
                );
                return Ok(false);
            }
        }
        fs::set_permissions(&new, fs::Permissions::from_mode(want.file.mode))
            .and_then(|()| fs::rename(&new, &path))
            .map_err(|error| failed(&path, &error))?;
        Ok(true)
    }

    /// Reads every file that was not verified when it was made, puts it on
    /// disk for good, and removes and returns the ones that are wrong.
    fn verify(&self, verified: &HashSet<&str>) -> Result<Vec<&'a Entry>> {
        let mut damaged = Vec::new();
        for &file in &self.files {
            if verified.contains(file.path.as_str()) {
                continue;
            }
            let path = self.folder.join(&file.path);
            let digest = hash(&path).map_err(|error| failed(&path, &error))?;
            if digest != file.sha256 {
                remove_file(&path)?;
                damaged.push(file);
                continue;
            }
            sync(&path)?;
        }
        Ok(damaged)
    }

    /// Moves the finished version to where versions live.
    fn finish(&self) -> Result<Tree> {
        // Nothing that is not on the list gets in.
        let expected: BTreeSet<_> = self.files.iter().map(|file| file.path.as_str()).collect();
        let mut folders = Vec::new();
        remove_others(&self.folder, &self.folder, &expected, &mut folders)?;
        let list = self.folder.join(LIST_NAME);
        remove_file(&list)?;
        let write = || -> io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o644)
                .open(&list)?;
            file.write_all(&self.release.bytes)?;
            file.sync_all()
        };
        write().map_err(|error| failed(&list, &error))?;
        for folder in &folders {
            sync(folder)?;
        }
        let lock = self.install.lock()?;
        let tree = self.install.add(&lock, &self.folder, &self.name)?;
        clean(&self.parts, &[])?;
        Ok(tree)
    }
}

/// How many of `wants`, which are in order, are read in one request.
fn run_length(wants: &[Want]) -> usize {
    1 + wants
        .windows(2)
        .take_while(|pair| {
            let end = pair[0].span.offset + pair[0].span.size;
            pair[1]
                .span
                .offset
                .checked_sub(end)
                .is_some_and(|gap| gap <= GAP)
        })
        .count()
}

/// Whether there is no more room, for everybody or for this user.
fn is_full(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
}

fn is_whole(path: &Path, file: &Entry) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| {
        metadata.is_file() && metadata.len() == file.size && metadata.mode() & 0o7777 == file.mode
    })
}

fn make_empty(path: &Path, mode: u32) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    File::create_new(path)?.set_permissions(fs::Permissions::from_mode(mode))
}

/// Makes `to` the same file as `from` in the cheapest way this disk allows.
fn duplicate(from: &Path, to: &Path, mode: u32) -> io::Result<()> {
    match fs::remove_file(to) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    if clone(from, to).is_err() {
        let _ = fs::remove_file(to);
        let source = fs::symlink_metadata(from)?;
        // Two names for one file share its permissions too.
        let same = source.mode() & 0o7777 == mode;
        if same && fs::hard_link(from, to).is_ok() {
            return Ok(());
        }
        fs::copy(from, to)?;
    }
    fs::set_permissions(to, fs::Permissions::from_mode(mode))
}

/// A copy that shares its blocks with the original until one changes.
#[cfg(target_os = "linux")]
fn clone(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    let from = File::open(from)?;
    let to = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(to)?;
    // SAFETY: both descriptors are live and the call takes no pointers.
    if unsafe { libc::ioctl(to.as_raw_fd(), libc::FICLONE, from.as_raw_fd()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn clone(from: &Path, to: &Path) -> io::Result<()> {
    // From `sys/clonefile.h`; `libc` does not have it.
    const CLONE_NOFOLLOW: u32 = 1;

    let c_path = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes());
    let (from, to) = (c_path(from)?, c_path(to)?);
    // SAFETY: both paths are NUL-terminated and outlive the call.
    if unsafe { libc::clonefile(from.as_ptr(), to.as_ptr(), CLONE_NOFOLLOW) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn free_space(folder: &Path) -> io::Result<u64> {
    let path = std::ffi::CString::new(folder.as_os_str().as_bytes())?;
    let mut answer = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the path is NUL-terminated and `answer` has room for the reply.
    if unsafe { libc::statvfs(path.as_ptr(), answer.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so it filled `answer`.
    let answer = unsafe { answer.assume_init() };
    // The types differ between systems.
    #[allow(clippy::unnecessary_cast)]
    Ok((answer.f_bavail as u64).saturating_mul(answer.f_frsize as u64))
}

fn hash(path: &Path) -> io::Result<Digest> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 1 << 20];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => return Ok(Digest::from_bytes(hasher.finalize().into())),
            Ok(read) => hasher.update(&buffer[..read]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// Deletes everything in `folder` that `files` does not name, and adds the
/// folders that remain to `folders`, inner ones first.
fn remove_others(
    root: &Path,
    folder: &Path,
    files: &BTreeSet<&str>,
    folders: &mut Vec<PathBuf>,
) -> Result<()> {
    for entry in fs::read_dir(folder).map_err(|error| failed(folder, &error))? {
        let entry = entry.map_err(|error| failed(folder, &error))?;
        let path = entry.path();
        let kind = entry.file_type().map_err(|error| failed(&path, &error))?;
        if kind.is_dir() {
            remove_others(root, &path, files, folders)?;
            // Only succeeds when nothing is left in it.
            if fs::remove_dir(&path).is_ok() {
                folders.retain(|it| *it != path);
            }
            continue;
        }
        let known = path
            .strip_prefix(root)
            .ok()
            .and_then(Path::to_str)
            .is_some_and(|path| files.contains(path));
        if !(known && kind.is_file()) {
            remove_file(&path)?;
        }
    }
    folders.push(folder.to_owned());
    Ok(())
}

/// Deletes what an earlier attempt left in `folder`, except `keep` and the
/// files this crate locks.
pub(crate) fn clean(folder: &Path, keep: &[&PathBuf]) -> Result<()> {
    for entry in fs::read_dir(folder).map_err(|error| failed(folder, &error))? {
        let path = entry.map_err(|error| failed(folder, &error))?.path();
        if keep.contains(&&path) || path.file_name().is_some_and(|name| name == ".lock") {
            continue;
        }
        let removed = if path.is_dir() && !path.is_symlink() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        removed.map_err(|error| failed(&path, &error))?;
    }
    Ok(())
}

fn make_folder(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(path)
        .map_err(|error| failed(path, &error))
}

fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(failed(path, &error)),
        _ => Ok(()),
    }
}

fn sync(path: &Path) -> Result<()> {
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|error| failed(path, &error))
}

#[cfg(test)]
#[path = "build_tests.rs"]
pub(crate) mod tests;

//! What Claude keeps beside a conversation's transcript, in a directory named
//! after it: the transcripts its subagents are resumed from, the output it
//! saved from tools and the conversation's title.

use super::{
    STAGED_PREFIX, Temporary, create_stage, open_directory, open_transcript, prepare_copy, sweep,
};
use crate::{
    account::remote::{LeftOutFile, LeftOutReason},
    fs_safety::{self, FileRevision, ResolveError},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read, Seek},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// How much of two files is compared at a time.
const COMPARED: u64 = 64 * 1024;

/// Copies of those files beside their places on the alternate account, made
/// while the conversation still runs. Dropping them unpublished removes them.
pub(super) struct Sidecar {
    source: PathBuf,
    destination: PathBuf,
    files: BTreeMap<PathBuf, Compared>,
    left_out: BTreeSet<LeftOutFile>,
}

/// A file, and the one in its place on the alternate account, as they were
/// when they were compared, which tells whether either changed since.
struct Compared {
    original: Revision,
    place: Option<Revision>,
    /// The copy to publish, unless the file already there stays.
    copy: Option<Copied>,
}

type Revision = (FileRevision, u64);

fn revision(metadata: &fs::Metadata) -> Revision {
    (FileRevision::from_metadata(metadata), metadata.len())
}

struct Copied {
    temporary: Temporary,
    modified: SystemTime,
    /// The name for the file it replaces, where that has something this one
    /// lacks.
    sets_aside: Option<OsString>,
}

impl Copied {
    fn open(&self, parent: &fs_safety::Root) -> io::Result<fs::File> {
        self.temporary.require_link(parent)?;
        fs_safety::open_beneath(parent, Path::new(self.temporary.name())).map_err(io::Error::other)
    }
}

impl Sidecar {
    /// Stages what is kept beside `transcript` for a transcript that moves to
    /// `destination`.
    pub(super) fn stage(transcript: &Path, destination: &Path) -> io::Result<Self> {
        let mut sidecar = Self {
            source: transcript.with_extension(""),
            destination: destination.with_extension(""),
            files: BTreeMap::new(),
            left_out: BTreeSet::new(),
        };
        sidecar.update()?;
        Ok(sidecar)
    }

    /// Publishes the files as the closed conversation left them. They replace
    /// older ones that an earlier stay left on that account; a transcript with
    /// something the new one lacks is kept beside it. Returns any files that
    /// were left out because they couldn't be read or were symbolic links.
    pub(super) fn publish(mut self) -> io::Result<Vec<LeftOutFile>> {
        self.update()?;
        let mut directories = BTreeSet::new();
        for (file, copied) in self.copies() {
            let parent = copied.temporary.parent()?;
            // A reopened conversation shows the subagents that worked last, and
            // the next switch tells by it what this one copied. Until now the
            // copy's own age told the sweep that it isn't abandoned.
            copied.open(&parent)?.set_modified(copied.modified)?;
            let name = file.file_name().expect("a listed file has a name");
            if let Some(aside) = &copied.sets_aside {
                set_aside(&parent, name, aside)?;
                fs_safety::sync_directory(&parent)?;
            }
            fs_safety::rename_within(&parent, copied.temporary.name(), name)
                .map_err(io::Error::other)?;
            directories.extend(
                parent
                    .path()
                    .ancestors()
                    .take_while(|directory| directory.starts_with(&self.destination))
                    .map(Path::to_owned),
            );
        }
        for directory in directories {
            // The files are in place. Without this sync only a crash of the
            // system could lose them, and the originals are still there.
            if let Err(error) = open_directory(&directory)
                .and_then(|directory| fs_safety::sync_directory(&directory))
            {
                tracing::warn!(%error, "Published subagent history could not be synced");
                break;
            }
        }
        Ok(self.left_out.into_iter().collect())
    }

    fn copies(&self) -> impl Iterator<Item = (&PathBuf, &Copied)> {
        self.files
            .iter()
            .filter_map(|(file, compared)| Some((file, compared.copy.as_ref()?)))
    }

    /// Compares each file that is new here, or changed on either account since
    /// it was compared, and copies it unless the one already there stays. A
    /// file this user may not read stays behind: the conversation goes on
    /// without it.
    fn update(&mut self) -> io::Result<()> {
        self.left_out.clear();
        let source = match open_directory(&self.source) {
            Ok(source) => source,
            Err(error) => {
                // A link leads out of the account, so what it names isn't moved.
                let meta = fs::symlink_metadata(&self.source).ok();
                let non_dir = meta.as_ref().is_some_and(|entry| !entry.is_dir());
                let reason = if let Some(entry) = meta.filter(|entry| !entry.is_dir()) {
                    Some(if entry.file_type().is_symlink() {
                        LeftOutReason::Link
                    } else {
                        LeftOutReason::Unreadable
                    })
                } else if error.kind() == io::ErrorKind::PermissionDenied {
                    Some(LeftOutReason::Unreadable)
                } else {
                    None
                };
                let error = if non_dir {
                    io::Error::new(io::ErrorKind::PermissionDenied, error)
                } else {
                    error
                };
                stay_behind(&self.source, error)?;
                if let Some(reason) = reason {
                    self.left_out.insert(LeftOutFile {
                        name: sidecar_root_name(&self.source),
                        reason,
                    });
                }
                self.files.clear();
                return Ok(());
            }
        };
        let files = files(source.path(), &mut self.left_out)?;
        self.files.retain(|file, _| files.contains(file));
        let mut copied = Vec::new();
        for file in files {
            let opened = fs_safety::open_beneath(&source, &file);
            let mut original = match opened {
                Ok(original) => original,
                Err(error) => {
                    // Claude can clean up an old file at any time.
                    if !error.is_not_found() {
                        let reason = if matches!(error, ResolveError::Escaped { .. }) {
                            Some(LeftOutReason::Link)
                        } else if error.is_write_refused() {
                            Some(LeftOutReason::Unreadable)
                        } else {
                            None
                        };
                        let kind = if reason.is_some() {
                            io::ErrorKind::PermissionDenied
                        } else {
                            io::ErrorKind::Other
                        };
                        stay_behind(&self.source.join(&file), io::Error::new(kind, error))?;
                        if let Some(reason) = reason {
                            self.left_out.insert(LeftOutFile {
                                name: file.display().to_string(),
                                reason,
                            });
                        }
                    }
                    self.files.remove(&file);
                    continue;
                }
            };
            let metadata = original.metadata()?;
            let state = revision(&metadata);
            let place = self.destination.join(&file);
            let there = placed(&place)?;
            let taken = there.as_ref().map(revision);
            if self
                .files
                .get(&file)
                .is_some_and(|compared| compared.original == state && compared.place == taken)
            {
                continue;
            }
            self.files.remove(&file);
            let sets_aside = match there {
                None => None,
                Some(there) => match judge(&place, &there, &mut original, &metadata)? {
                    Judgement::Stays => {
                        self.files.insert(
                            file,
                            Compared {
                                original: state,
                                place: taken,
                                copy: None,
                            },
                        );
                        continue;
                    }
                    Judgement::Replaced => None,
                    Judgement::SetAside => Some(aside(&place, &there)?),
                },
            };
            original.rewind()?;
            let (temporary, _, mut copy) = prepare_copy(&place, false)?;
            // On Linux this shares the blocks where the file system can.
            io::copy(&mut original, &mut copy)?;
            copied.push(file.clone());
            self.files.insert(
                file,
                Compared {
                    original: state,
                    place: taken,
                    copy: Some(Copied {
                        temporary,
                        modified: metadata.modified()?,
                        sets_aside,
                    }),
                },
            );
        }
        self.sweepable(&copied)?;
        // Once all are written: the first sync then writes most of what the
        // others would each have waited for.
        for (_, copy) in self.copies().filter(|(file, _)| copied.contains(file)) {
            copy.open(&copy.temporary.parent()?)?.sync_all()?;
        }
        Ok(())
    }

    /// Lets the sweep reach what an interrupted switch leaves of `copied`: it
    /// enters no directory that others can write to.
    fn sweepable(&self, copied: &[PathBuf]) -> io::Result<()> {
        let directories: BTreeSet<_> = copied
            .iter()
            .flat_map(|file| file.ancestors().skip(1))
            .collect();
        for directory in directories {
            sweep::exclude_other_writers(&open_directory(&self.destination.join(directory))?)?;
        }
        Ok(())
    }
}

/// Preserves the divergent file at `name` under `aside` while keeping `name`
/// in place until the atomic replacement rename succeeds.
fn set_aside(parent: &fs_safety::Root, name: &OsStr, aside: &OsStr) -> io::Result<()> {
    set_aside_with(parent, name, aside, fs_safety::link_new_within)
}

fn set_aside_with(
    parent: &fs_safety::Root,
    name: &OsStr,
    aside: &OsStr,
    link: impl FnOnce(&fs_safety::Root, &OsStr, &OsStr) -> io::Result<()>,
) -> io::Result<()> {
    match link(parent, name, aside) {
        Ok(()) => Ok(()),
        // Kept already, under a name made of when it was written.
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) if hardlink_unsupported(&error) => copy_aside(parent, name, aside),
        Err(error) => Err(error),
    }
}

fn hardlink_unsupported(error: &io::Error) -> bool {
    error.raw_os_error().is_some_and(|code| {
        [
            libc::EXDEV,
            libc::EPERM,
            libc::EOPNOTSUPP,
            libc::ENOTSUP,
            libc::ENOSYS,
            libc::EMLINK,
        ]
        .contains(&code)
    })
}

fn copy_aside(parent: &fs_safety::Root, name: &OsStr, aside: &OsStr) -> io::Result<()> {
    match fs_safety::metadata_beneath(parent, Path::new(aside)) {
        // Kept already, under a name made of when it was written.
        Ok(_) => return Ok(()),
        Err(error) if error.is_not_found() => {}
        Err(error) => return Err(io::Error::other(error)),
    }
    let mut existing =
        fs_safety::open_beneath(parent, Path::new(name)).map_err(io::Error::other)?;
    let metadata = existing.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other("Existing sidecar is not a regular file"));
    }
    let (temporary, mut backup) = create_stage(parent)?;
    io::copy(&mut existing, &mut backup)?;
    backup.set_modified(metadata.modified()?)?;
    backup.sync_all()?;
    drop(backup);
    temporary.require_link(parent)?;
    match fs_safety::rename_new_within(parent, temporary.name(), aside) {
        Ok(()) => Ok(()),
        // Kept already, under a name made of when it was written.
        Err(error) if error.is_already_exists() => Ok(()),
        Err(error) if error.lacks_exclusive_rename() => {
            match fs_safety::metadata_beneath(parent, Path::new(aside)) {
                Ok(_) => Ok(()),
                Err(lookup) if lookup.is_not_found() => {
                    fs_safety::rename_within(parent, temporary.name(), aside)
                        .map_err(io::Error::other)
                }
                Err(lookup) => Err(io::Error::other(lookup)),
            }
        }
        Err(error) => Err(io::Error::other(error)),
    }
}

/// Goes on without what is at `path` where `error` says that it is gone or
/// that this user may not read it. Any other failure may pass, so the switch
/// fails with it.
fn stay_behind(path: &Path, error: io::Error) -> io::Result<()> {
    match error.kind() {
        io::ErrorKind::NotFound => {}
        io::ErrorKind::PermissionDenied => {
            tracing::warn!(path = %path.display(), %error, "A conversation moved without history that could not be read");
        }
        _ => return Err(error),
    }
    Ok(())
}

/// The file in `place`. Whatever else is there gives way to the copy.
fn placed(place: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(place) {
        Ok(entry) => Ok(entry.is_file().then_some(entry)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// What becomes of the file already in a copy's place.
#[derive(Debug, PartialEq, Eq)]
enum Judgement {
    Stays,
    Replaced,
    SetAside,
}

/// What becomes of `there`, the file in `place`, now that `original` moves to
/// that account. A copy keeps the time its original was written, so one of the
/// same time and length is that copy. Otherwise the one that holds all of the
/// other goes on: either can be the newer one and yet hold less, because it
/// was copied or restored to its account, or because it was left there while
/// the conversation went on under the other.
fn judge(
    place: &Path,
    there: &fs::Metadata,
    original: &mut fs::File,
    metadata: &fs::Metadata,
) -> io::Result<Judgement> {
    let (written, source) = (there.modified()?, metadata.modified()?);
    if written == source && there.len() == metadata.len() {
        return Ok(Judgement::Stays);
    }
    let newer = written > source;
    // Claude only adds to a transcript. It writes other files anew, so of
    // those an older one is out of date whatever it holds.
    let transcript = place.extension() == Some(OsStr::new("jsonl"));
    if !newer && !transcript {
        return Ok(Judgement::Replaced);
    }
    let contents = match open_transcript(place) {
        Ok(mut kept) => compare(&mut kept, original)?,
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Contents::Differ,
        Err(error) => return Err(error),
    };
    Ok(match contents {
        Contents::Whole => Judgement::Stays,
        Contents::Beginning => Judgement::Replaced,
        // Each account has something the other doesn't. What Claude wrote
        // last goes on, and the older file is kept where it is.
        Contents::Differ => {
            tracing::warn!(path = %place.display(), stays = newer, "A file beside a moved conversation differs from the one already there; the newer one is used and both are kept");
            if newer {
                Judgement::Stays
            } else {
                Judgement::SetAside
            }
        }
    })
}

/// The name `there`, the file in `place`, is kept under. Claude looks for a
/// transcript by its whole name, so it doesn't take this one for another
/// subagent's.
fn aside(place: &Path, there: &fs::Metadata) -> io::Result<OsString> {
    let written = there
        .modified()?
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let mut name = place
        .file_name()
        .expect("a listed file has a name")
        .to_owned();
    name.push(format!(".replaced-{}", written.as_nanos()));
    Ok(name)
}

/// What the file already there has of the one that moves.
#[derive(Debug, PartialEq, Eq)]
enum Contents {
    /// All of it, or more.
    Whole,
    /// Only its beginning.
    Beginning,
    Differ,
}

fn compare(kept: &mut fs::File, original: &mut fs::File) -> io::Result<Contents> {
    let (mut ours, mut theirs) = (Vec::new(), Vec::new());
    loop {
        ours.clear();
        theirs.clear();
        kept.by_ref().take(COMPARED).read_to_end(&mut ours)?;
        original.by_ref().take(COMPARED).read_to_end(&mut theirs)?;
        let shared = ours.len().min(theirs.len());
        if ours[..shared] != theirs[..shared] {
            return Ok(Contents::Differ);
        }
        if ours.len() < theirs.len() {
            return Ok(Contents::Beginning);
        }
        if theirs.len() < ours.len() || theirs.is_empty() {
            return Ok(Contents::Whole);
        }
    }
}

fn sidecar_root_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "sidecar".into())
}

/// The regular files beneath `directory`, relative to it. Unreadable
/// subdirectories and symbolic links are recorded in `left_out`.
fn files(directory: &Path, left_out: &mut BTreeSet<LeftOutFile>) -> io::Result<BTreeSet<PathBuf>> {
    let mut files = BTreeSet::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        let entries = match fs::read_dir(directory.join(&relative)) {
            Ok(entries) => entries,
            Err(error) => {
                let unreadable = error.kind() == io::ErrorKind::PermissionDenied;
                stay_behind(&directory.join(&relative), error)?;
                if unreadable {
                    let name = if relative.as_os_str().is_empty() {
                        sidecar_root_name(directory)
                    } else {
                        relative.display().to_string()
                    };
                    left_out.insert(LeftOutFile {
                        name,
                        reason: LeftOutReason::Unreadable,
                    });
                }
                continue;
            }
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            if name
                .as_encoded_bytes()
                .starts_with(STAGED_PREFIX.as_bytes())
            {
                continue;
            }
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(relative.join(name));
            } else if kind.is_symlink() {
                let skipped = relative.join(name);
                tracing::warn!(
                    path = %directory.join(&skipped).display(),
                    "A conversation moved without a symbolic link beside it"
                );
                left_out.insert(LeftOutFile {
                    name: skipped.display().to_string(),
                    reason: LeftOutReason::Link,
                });
            } else if kind.is_file() {
                files.insert(relative.join(name));
            }
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::{MetadataExt, PermissionsExt, symlink},
        time::Duration,
    };

    /// A transcript on one account and its place on another.
    struct Accounts {
        _root: tempfile::TempDir,
        transcript: PathBuf,
        destination: PathBuf,
    }

    impl Accounts {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let project = Path::new("projects/-work/11111111-1111-4111-8111-111111111111.jsonl");
            let at = |home: &str| root.path().join(home).join(project);
            Self {
                transcript: at("first"),
                destination: at("second"),
                _root: root,
            }
        }

        fn write(&self, home: &Path, file: &str, bytes: &str) -> PathBuf {
            let path = home.with_extension("").join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
            path
        }

        /// As [`Self::write`], `age` ago.
        fn write_earlier(&self, home: &Path, file: &str, bytes: &str, age: Duration) -> PathBuf {
            let path = self.write(home, file, bytes);
            let written = SystemTime::now() - age;
            let opened = fs::File::options().write(true).open(&path).unwrap();
            opened.set_modified(written).unwrap();
            path
        }

        fn stage(&self) -> Sidecar {
            Sidecar::stage(&self.transcript, &self.destination).unwrap()
        }

        /// Everything beside the destination's transcript, by its path there.
        fn moved(&self) -> BTreeMap<String, String> {
            let kept = self.destination.with_extension("");
            let mut moved = BTreeMap::new();
            let mut pending = vec![kept.clone()];
            while let Some(directory) = pending.pop() {
                for entry in fs::read_dir(directory).into_iter().flatten() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        pending.push(path);
                    } else {
                        let name = path.strip_prefix(&kept).unwrap().display().to_string();
                        moved.insert(name, fs::read_to_string(path).unwrap());
                    }
                }
            }
            moved
        }
    }

    fn contents(files: &[(&str, &str)]) -> BTreeMap<String, String> {
        files
            .iter()
            .map(|(file, bytes)| ((*file).to_owned(), (*bytes).to_owned()))
            .collect()
    }

    #[test]
    fn subagents_move_as_the_closed_conversation_left_them() {
        let accounts = Accounts::new();
        let from = |file, bytes| accounts.write(&accounts.transcript, file, bytes);
        let finished = from("subagents/agent-a1.jsonl", "asked\nanswered\n");
        from("subagents/agent-a1.meta.json", "{}");
        let working = from("subagents/agent-b2.jsonl", "asked\n");
        from("subagents/workflows/run/journal.jsonl", "step\n");
        from("tool-results/output.txt", "long output");
        let cleaned = from("tool-results/old.txt", "old output");
        // Neither a link nor a copy left by an interrupted switch is history.
        symlink(&finished, finished.with_file_name("agent-link.jsonl")).unwrap();
        from(
            "subagents/.cagents-handoff-11111111-1111-4111-8111-111111111111",
            "interrupted",
        );
        let earlier = SystemTime::now() - Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(&finished)
            .unwrap()
            .set_modified(earlier)
            .unwrap();

        let staged = accounts.stage();
        assert!(
            accounts.moved().keys().all(|name| name
                .rsplit('/')
                .next()
                .unwrap()
                .starts_with(STAGED_PREFIX)),
            "nothing is in place before the conversation closes"
        );
        fs::write(&working, "asked\nstopped by the limit\n").unwrap();
        from("subagents/agent-c3.jsonl", "asked late\n");
        fs::remove_file(cleaned).unwrap();
        let left_out = staged.publish().unwrap();
        assert_eq!(
            left_out,
            vec![LeftOutFile {
                name: "subagents/agent-link.jsonl".into(),
                reason: LeftOutReason::Link,
            }]
        );

        assert_eq!(
            accounts.moved(),
            contents(&[
                ("subagents/agent-a1.jsonl", "asked\nanswered\n"),
                ("subagents/agent-a1.meta.json", "{}"),
                ("subagents/agent-b2.jsonl", "asked\nstopped by the limit\n"),
                ("subagents/agent-c3.jsonl", "asked late\n"),
                ("subagents/workflows/run/journal.jsonl", "step\n"),
                ("tool-results/output.txt", "long output"),
            ])
        );
        let moved = accounts
            .destination
            .with_extension("")
            .join("subagents/agent-a1.jsonl");
        let metadata = fs::metadata(moved).unwrap();
        assert_eq!(metadata.modified().unwrap(), earlier);
        assert_eq!(metadata.mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(finished).unwrap(), "asked\nanswered\n");
    }

    #[test]
    fn moving_back_updates_the_subagents_an_account_already_had() {
        let accounts = Accounts::new();
        accounts.write(
            &accounts.transcript,
            "subagents/agent-a1.jsonl",
            "one\ntwo\n",
        );
        accounts.write(
            &accounts.transcript,
            "subagents/agent-a1.meta.json",
            "{\"v\":2}",
        );
        let earlier = |file, bytes| {
            let age = Duration::from_secs(3600);
            accounts.write_earlier(&accounts.destination, file, bytes, age)
        };
        let older = earlier("subagents/agent-a1.jsonl", "one\n");
        earlier("subagents/agent-a1.meta.json", "{\"version\":1}");
        // Left behind when switches took only the transcript.
        accounts.write(
            &accounts.destination,
            "subagents/agent-z9.jsonl",
            "only here\n",
        );
        // Made with a umask that lets the user's group write.
        let shared = older.ancestors().skip(1).take(2);
        for directory in shared.clone() {
            fs::set_permissions(directory, fs::Permissions::from_mode(0o775)).unwrap();
        }

        accounts.stage().publish().unwrap();

        assert_eq!(
            accounts.moved(),
            contents(&[
                ("subagents/agent-a1.jsonl", "one\ntwo\n"),
                ("subagents/agent-a1.meta.json", "{\"v\":2}"),
                ("subagents/agent-z9.jsonl", "only here\n"),
            ])
        );
        for directory in shared {
            assert_eq!(fs::metadata(directory).unwrap().mode() & 0o777, 0o755);
        }

        accounts.write(&accounts.transcript, "subagents/agent-b2.jsonl", "new\n");
        let staged = accounts.stage();
        let copied: Vec<_> = staged.copies().map(|(file, _)| file).collect();
        assert_eq!(
            copied,
            [Path::new("subagents/agent-b2.jsonl")],
            "what is already there is not copied again"
        );
    }

    /// One the last switch had to leave behind has grown there since the copy
    /// that is now on its way back.
    #[test]
    fn moving_back_keeps_a_newer_file_that_stayed_behind() {
        let accounts = Accounts::new();
        let file = "subagents/agent-a1.jsonl";
        let age = Duration::from_secs(3600);
        accounts.write_earlier(&accounts.transcript, file, "one\n", age);
        accounts.write(&accounts.destination, file, "one\ntwo\n");
        accounts.stage().publish().unwrap();
        assert_eq!(accounts.moved(), contents(&[(file, "one\ntwo\n")]));
    }

    /// A copy or a restored backup can be newer than the original and hold
    /// less. It must not pass for one that was worked on since.
    #[test]
    fn a_newer_file_that_lacks_some_of_the_original_is_replaced() {
        let accounts = Accounts::new();
        let age = Duration::from_secs(3600);
        let long = "line\n".repeat(40_000);
        let cut = &long[..150_000];
        let (part, empty) = ("subagents/agent-a1.jsonl", "tool-results/output.txt");
        accounts.write_earlier(&accounts.transcript, part, &long, age);
        accounts.write_earlier(&accounts.transcript, empty, "output", age);
        accounts.write(&accounts.destination, part, cut);
        accounts.write(&accounts.destination, empty, "");
        accounts.stage().publish().unwrap();
        assert_eq!(
            accounts.moved(),
            contents(&[(part, &long), (empty, "output")])
        );
    }

    /// Both accounts went on with it. A move doesn't stop for that, and none
    /// loses either, however often the conversation changes accounts.
    #[test]
    fn a_transcript_both_accounts_went_on_with_loses_neither_there_nor_back() {
        let accounts = Accounts::new();
        let file = "subagents/agent-a1.jsonl";
        let age = Duration::from_secs(3600);
        let original = accounts.write_earlier(&accounts.transcript, file, "one\ntwo\n", age);
        accounts.write(&accounts.destination, file, "one\nother\n");
        let written = fs::metadata(&original).unwrap().modified().unwrap();
        let written = written.duration_since(UNIX_EPOCH).unwrap().as_nanos();
        accounts.stage().publish().unwrap();
        assert_eq!(accounts.moved(), contents(&[(file, "one\nother\n")]));
        assert_eq!(fs::read_to_string(&original).unwrap(), "one\ntwo\n");

        let back = Accounts {
            transcript: accounts.destination.clone(),
            destination: accounts.transcript.clone(),
            _root: accounts._root,
        };
        let aside = format!("{file}.replaced-{written}");
        let both = contents(&[(file, "one\nother\n"), (&aside, "one\ntwo\n")]);
        back.stage().publish().unwrap();
        assert_eq!(back.moved(), both);
        // The next move finds the same there and leaves it.
        assert_eq!(back.stage().copies().count(), 0);
    }

    /// A restored or cut short original is not better for being newer.
    #[test]
    fn an_older_transcript_that_holds_more_than_the_original_stays() {
        let accounts = Accounts::new();
        let file = "subagents/agent-a1.jsonl";
        let age = Duration::from_secs(3600);
        accounts.write(&accounts.transcript, file, "one\n");
        accounts.write_earlier(&accounts.destination, file, "one\ntwo\n", age);
        accounts.stage().publish().unwrap();
        assert_eq!(accounts.moved(), contents(&[(file, "one\ntwo\n")]));
    }

    /// What is there counts as it is when the copies take their places.
    #[test]
    fn a_file_that_grew_there_after_the_copy_was_made_stays() {
        let accounts = Accounts::new();
        let file = "subagents/agent-a1.jsonl";
        accounts.write(&accounts.transcript, file, "one\n");
        let staged = accounts.stage();
        accounts.write(&accounts.destination, file, "one\ntwo\n");
        assert!(staged.publish().unwrap().is_empty());
        assert_eq!(accounts.moved(), contents(&[(file, "one\ntwo\n")]));
    }

    /// Nothing says that it holds less, so it isn't given up.
    #[test]
    fn a_newer_file_that_cannot_be_read_stays() {
        let accounts = Accounts::new();
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let file = "subagents/agent-a1.jsonl";
        let age = Duration::from_secs(3600);
        accounts.write_earlier(&accounts.transcript, file, "one\n", age);
        let kept = accounts.write(&accounts.destination, file, "one\ntwo\n");
        fs::set_permissions(&kept, fs::Permissions::from_mode(0o0)).unwrap();
        accounts.stage().publish().unwrap();
        fs::set_permissions(&kept, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(accounts.moved(), contents(&[(file, "one\ntwo\n")]));
    }

    #[test]
    fn a_link_in_the_directorys_place_is_not_followed() {
        let accounts = Accounts::new();
        let elsewhere = accounts.write(&accounts.transcript, "output.txt", "output");
        let kept = accounts.transcript.with_extension("");
        let real = kept.with_file_name("real");
        fs::rename(&kept, &real).unwrap();
        symlink(&real, &kept).unwrap();
        let left_out = accounts.stage().publish().unwrap();
        assert_eq!(accounts.moved(), contents(&[]));
        assert_eq!(
            left_out,
            vec![LeftOutFile {
                name: "11111111-1111-4111-8111-111111111111".into(),
                reason: LeftOutReason::Link,
            }]
        );
        assert!(elsewhere.exists());
    }

    /// The conversation matters more than a file beside it.
    #[test]
    fn a_file_that_cannot_be_read_stays_behind() {
        let accounts = Accounts::new();
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let from = |file, bytes| accounts.write(&accounts.transcript, file, bytes);
        from("subagents/agent-a1.jsonl", "asked\n");
        for (file, unreadable) in [
            ("tool-results/output.txt", false),
            ("private/output.txt", true),
        ] {
            let file = from(file, "output");
            let refused = if unreadable {
                file.parent().unwrap()
            } else {
                &file
            };
            fs::set_permissions(refused, fs::Permissions::from_mode(0o0)).unwrap();
        }
        let left_out = accounts.stage().publish().unwrap();
        fs::set_permissions(
            accounts.transcript.with_extension("").join("private"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        assert_eq!(
            accounts.moved(),
            contents(&[("subagents/agent-a1.jsonl", "asked\n")])
        );
        assert_eq!(
            left_out,
            vec![
                LeftOutFile {
                    name: "private".into(),
                    reason: LeftOutReason::Unreadable,
                },
                LeftOutFile {
                    name: "tool-results/output.txt".into(),
                    reason: LeftOutReason::Unreadable,
                },
            ]
        );
    }

    /// The sweep judges by it how long ago an unpublished copy was made.
    #[test]
    fn a_copy_of_an_old_file_is_new_until_it_is_published() {
        let accounts = Accounts::new();
        let age = Duration::from_secs(48 * 3600);
        accounts.write_earlier(
            &accounts.transcript,
            "subagents/agent-a1.jsonl",
            "asked\n",
            age,
        );
        let staged = accounts.stage();
        let (_, copied) = staged.copies().next().unwrap();
        let copy = &copied.temporary;
        let made = fs::metadata(&copy.path).unwrap().modified().unwrap();
        assert!(made.elapsed().unwrap() < Duration::from_secs(3600));
    }

    #[test]
    fn setting_aside_a_divergent_file_keeps_it_in_place_before_replacement() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("agent-a1.jsonl");
        let backup = root.path().join("agent-a1.jsonl.replaced-1");
        fs::write(&target, "old\n").unwrap();
        let parent = open_directory(root.path()).unwrap();
        let name = OsStr::new("agent-a1.jsonl");
        let aside_name = OsStr::new("agent-a1.jsonl.replaced-1");

        set_aside(&parent, name, aside_name).unwrap();
        let target_meta = fs::symlink_metadata(&target).unwrap();
        let backup_meta = fs::symlink_metadata(&backup).unwrap();
        assert_eq!(
            (target_meta.dev(), target_meta.ino()),
            (backup_meta.dev(), backup_meta.ino()),
            "hardlink must share the original inode"
        );
        assert_eq!(target_meta.nlink(), 2);
        assert_eq!(fs::read_to_string(&target).unwrap(), "old\n");
        assert_eq!(fs::read_to_string(&backup).unwrap(), "old\n");

        // Repeating set-aside when the backup already exists succeeds idempotently.
        set_aside(&parent, name, aside_name).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "old\n");
        assert_eq!(fs::read_to_string(&backup).unwrap(), "old\n");
    }

    #[test]
    fn setting_aside_falls_back_to_an_atomic_copy_when_hardlinks_are_unsupported() {
        let earlier = SystemTime::now() - Duration::from_secs(3600);
        let codes = [
            libc::EXDEV,
            libc::EPERM,
            libc::EOPNOTSUPP,
            libc::ENOTSUP,
            libc::ENOSYS,
            libc::EMLINK,
        ];
        for (index, code) in codes.into_iter().enumerate() {
            for no_exclusive in [false, true] {
                let root = tempfile::tempdir().unwrap();
                let target = root.path().join("agent-a1.jsonl");
                let backup_name = format!("agent-a1.jsonl.replaced-{index}");
                let backup = root.path().join(&backup_name);
                fs::write(&target, "divergent\n").unwrap();
                fs::File::options()
                    .write(true)
                    .open(&target)
                    .unwrap()
                    .set_modified(earlier)
                    .unwrap();
                let original_meta = fs::symlink_metadata(&target).unwrap();
                let parent = open_directory(root.path()).unwrap();
                let name = OsStr::new("agent-a1.jsonl");
                let aside_name = OsStr::new(&backup_name);

                let _fault = no_exclusive.then(fs_safety::fixture_no_exclusive_rename);
                set_aside_with(&parent, name, aside_name, |_, _, _| {
                    Err(io::Error::from_raw_os_error(code))
                })
                .unwrap();

                let target_after = fs::symlink_metadata(&target).unwrap();
                let backup_meta = fs::symlink_metadata(&backup).unwrap();
                assert_eq!(
                    (target_after.dev(), target_after.ino()),
                    (original_meta.dev(), original_meta.ino()),
                    "original file must stay in place until replaced"
                );
                assert_ne!(backup_meta.ino(), original_meta.ino());
                assert_eq!(backup_meta.mode() & 0o777, 0o600);
                assert_eq!(
                    backup_meta.modified().unwrap(),
                    original_meta.modified().unwrap()
                );
                assert_eq!(fs::read_to_string(&target).unwrap(), "divergent\n");
                assert_eq!(fs::read_to_string(&backup).unwrap(), "divergent\n");

                // An existing backup is never overwritten on retry.
                fs::write(&backup, "kept\n").unwrap();
                set_aside_with(&parent, name, aside_name, |_, _, _| {
                    Err(io::Error::from_raw_os_error(code))
                })
                .unwrap();
                assert_eq!(fs::read_to_string(&backup).unwrap(), "kept\n");

                let stages: Vec<_> = fs::read_dir(root.path())
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .filter(|entry| {
                        entry
                            .as_encoded_bytes()
                            .starts_with(STAGED_PREFIX.as_bytes())
                    })
                    .collect();
                assert!(stages.is_empty(), "leftover stage files: {stages:?}");
            }
        }

        // Unrelated link errors are propagated rather than falling back.
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("agent-a1.jsonl");
        let backup = root.path().join("agent-a1.jsonl.replaced-err");
        fs::write(&target, "divergent\n").unwrap();
        let parent = open_directory(root.path()).unwrap();
        let error = set_aside_with(
            &parent,
            OsStr::new("agent-a1.jsonl"),
            OsStr::new("agent-a1.jsonl.replaced-err"),
            |_, _, _| Err(io::Error::from_raw_os_error(libc::EIO)),
        )
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
        assert!(!backup.exists());
        assert_eq!(fs::read_to_string(&target).unwrap(), "divergent\n");
    }

    #[test]
    fn a_refused_switch_and_a_conversation_without_subagents_leave_nothing() {
        let accounts = Accounts::new();
        let staged = accounts.stage();
        assert!(staged.publish().unwrap().is_empty());
        assert!(!accounts.destination.with_extension("").exists());

        accounts.write(&accounts.transcript, "subagents/agent-a1.jsonl", "asked\n");
        drop(accounts.stage());
        assert_eq!(accounts.moved(), contents(&[]));
    }
}

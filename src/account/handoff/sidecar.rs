//! What Claude keeps beside a conversation's transcript, in a directory named
//! after it: the transcripts its subagents are resumed from, the output it
//! saved from tools and the conversation's title.

use super::{STAGED_PREFIX, Temporary, open_directory, open_transcript, prepare_copy, sweep};
use crate::fs_safety::{self, FileRevision, ResolveError};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read, Seek},
    path::{Path, PathBuf},
    time::SystemTime,
};

/// How much of two files is compared at a time.
const COMPARED: u64 = 64 * 1024;

/// Copies of those files beside their places on the alternate account, made
/// while the conversation still runs. Dropping them unpublished removes them.
pub(super) struct Sidecar {
    source: PathBuf,
    destination: PathBuf,
    copies: BTreeMap<PathBuf, Copied>,
}

struct Copied {
    temporary: Temporary,
    /// The file when it was copied, which tells whether it changed since.
    original: (FileRevision, u64),
    modified: SystemTime,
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
            copies: BTreeMap::new(),
        };
        sidecar.update()?;
        Ok(sidecar)
    }

    /// Publishes the files as the closed conversation left them. They replace
    /// older ones that an earlier stay left on that account.
    pub(super) fn publish(mut self) -> io::Result<()> {
        self.update()?;
        let mut directories = BTreeSet::new();
        for (file, copied) in &self.copies {
            let parent = copied.temporary.parent()?;
            // A reopened conversation shows the subagents that worked last, and
            // the next switch tells by it what this one copied. Until now the
            // copy's own age told the sweep that it isn't abandoned.
            copied.open(&parent)?.set_modified(copied.modified)?;
            let name = file.file_name().expect("a listed file has a name");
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
        Ok(())
    }

    /// Copies each file that is new or has changed since it was copied, unless
    /// the alternate account has it already, or a newer one. A file this user
    /// may not read stays behind: the conversation goes on without it.
    fn update(&mut self) -> io::Result<()> {
        let source = match open_directory(&self.source) {
            Ok(source) => source,
            Err(error) => {
                // A link leads out of the account, so what it names isn't moved.
                let linked = fs::symlink_metadata(&self.source).is_ok_and(|entry| !entry.is_dir());
                let error = if linked {
                    io::Error::new(io::ErrorKind::PermissionDenied, error)
                } else {
                    error
                };
                stay_behind(&self.source, error)?;
                self.copies.clear();
                return Ok(());
            }
        };
        let files = files(source.path())?;
        self.copies.retain(|file, _| files.contains(file));
        let mut copied = Vec::new();
        for file in files {
            let opened = fs_safety::open_beneath(&source, &file);
            let mut original = match opened {
                Ok(original) => original,
                Err(error) => {
                    // Claude can clean up an old file at any time.
                    if !error.is_not_found() {
                        let refused = matches!(error, ResolveError::Escaped { .. })
                            || error.is_write_refused();
                        let kind = if refused {
                            io::ErrorKind::PermissionDenied
                        } else {
                            io::ErrorKind::Other
                        };
                        stay_behind(&self.source.join(&file), io::Error::new(kind, error))?;
                    }
                    self.copies.remove(&file);
                    continue;
                }
            };
            let metadata = original.metadata()?;
            let state = (FileRevision::from_metadata(&metadata), metadata.len());
            if self
                .copies
                .get(&file)
                .is_some_and(|copied| copied.original == state)
            {
                continue;
            }
            self.copies.remove(&file);
            let place = self.destination.join(&file);
            if is_current(&place, &mut original, &metadata)? {
                continue;
            }
            original.rewind()?;
            let (temporary, _, mut copy) = prepare_copy(&place, false)?;
            // On Linux this shares the blocks where the file system can.
            io::copy(&mut original, &mut copy)?;
            copied.push(file.clone());
            self.copies.insert(
                file,
                Copied {
                    temporary,
                    original: state,
                    modified: metadata.modified()?,
                },
            );
        }
        self.sweepable(&copied)?;
        // Once all are written: the first sync then writes most of what the
        // others would each have waited for.
        for file in copied {
            let copied = &self.copies[&file];
            copied.open(&copied.temporary.parent()?)?.sync_all()?;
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

/// Whether `place` already holds what the alternate account needs of
/// `original`. A copy keeps the time its original was written, so one of the
/// same time and length is that copy. A newer file has to hold everything the
/// original does: it is the older one where it was left here while its newer
/// version stayed on the other account.
fn is_current(place: &Path, original: &mut fs::File, metadata: &fs::Metadata) -> io::Result<bool> {
    let Ok(mut kept) = open_transcript(place) else {
        return Ok(false);
    };
    let entry = kept.metadata()?;
    if !entry.is_file() {
        return Ok(false);
    }
    let (written, source) = (entry.modified()?, metadata.modified()?);
    if written <= source {
        return Ok(written == source && entry.len() == metadata.len());
    }
    // An account's files can also be newer because they were copied or
    // restored there, and then not whole.
    Ok(match compare(&mut kept, original)? {
        Compared::Holds => true,
        Compared::Lacks => false,
        // Each account has something the other doesn't. What Claude wrote
        // last stays, and the older file is still where it was.
        Compared::Differs => {
            tracing::warn!(path = %place.display(), "A file beside a moved conversation differs from the newer one already there, which stays");
            true
        }
    })
}

/// What `kept` is to `original`.
#[derive(Debug, PartialEq, Eq)]
enum Compared {
    /// All of it, or more.
    Holds,
    /// Only its beginning.
    Lacks,
    Differs,
}

fn compare(kept: &mut fs::File, original: &mut fs::File) -> io::Result<Compared> {
    let (mut ours, mut theirs) = (Vec::new(), Vec::new());
    loop {
        ours.clear();
        theirs.clear();
        kept.by_ref().take(COMPARED).read_to_end(&mut ours)?;
        original.by_ref().take(COMPARED).read_to_end(&mut theirs)?;
        let shared = ours.len().min(theirs.len());
        if ours[..shared] != theirs[..shared] {
            return Ok(Compared::Differs);
        }
        if ours.len() < theirs.len() {
            return Ok(Compared::Lacks);
        }
        if theirs.len() < ours.len() || theirs.is_empty() {
            return Ok(Compared::Holds);
        }
    }
}

/// The regular files beneath `directory`, relative to it.
fn files(directory: &Path) -> io::Result<BTreeSet<PathBuf>> {
    let mut files = BTreeSet::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        let entries = match fs::read_dir(directory.join(&relative)) {
            Ok(entries) => entries,
            Err(error) => {
                stay_behind(&directory.join(&relative), error)?;
                continue;
            }
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(relative.join(name));
            } else if kind.is_file()
                && !name
                    .as_encoded_bytes()
                    .starts_with(STAGED_PREFIX.as_bytes())
            {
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
        staged.publish().unwrap();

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
        let copied: Vec<_> = accounts.stage().copies.into_keys().collect();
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

    /// Both accounts went on with it. The move doesn't stop for that, and
    /// loses neither.
    #[test]
    fn a_newer_file_that_differs_stays_and_the_other_is_kept() {
        let accounts = Accounts::new();
        let file = "subagents/agent-a1.jsonl";
        let age = Duration::from_secs(3600);
        let original = accounts.write_earlier(&accounts.transcript, file, "one\ntwo\n", age);
        accounts.write(&accounts.destination, file, "one\nother\n");
        accounts.stage().publish().unwrap();
        assert_eq!(accounts.moved(), contents(&[(file, "one\nother\n")]));
        assert_eq!(fs::read_to_string(original).unwrap(), "one\ntwo\n");
    }

    #[test]
    fn a_link_in_the_directorys_place_is_not_followed() {
        let accounts = Accounts::new();
        let elsewhere = accounts.write(&accounts.transcript, "output.txt", "output");
        let kept = accounts.transcript.with_extension("");
        let real = kept.with_file_name("real");
        fs::rename(&kept, &real).unwrap();
        symlink(&real, &kept).unwrap();
        accounts.stage().publish().unwrap();
        assert_eq!(accounts.moved(), contents(&[]));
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
        accounts.stage().publish().unwrap();
        fs::set_permissions(
            accounts.transcript.with_extension("").join("private"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        assert_eq!(
            accounts.moved(),
            contents(&[("subagents/agent-a1.jsonl", "asked\n")])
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
        let copy = &staged.copies[Path::new("subagents/agent-a1.jsonl")].temporary;
        let made = fs::metadata(&copy.path).unwrap().modified().unwrap();
        assert!(made.elapsed().unwrap() < Duration::from_secs(3600));
    }

    #[test]
    fn a_refused_switch_and_a_conversation_without_subagents_leave_nothing() {
        let accounts = Accounts::new();
        let staged = accounts.stage();
        staged.publish().unwrap();
        assert!(!accounts.destination.with_extension("").exists());

        accounts.write(&accounts.transcript, "subagents/agent-a1.jsonl", "asked\n");
        drop(accounts.stage());
        assert_eq!(accounts.moved(), contents(&[]));
    }
}

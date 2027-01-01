//! Copy provider transcripts between CLI homes, preserving their relative paths.
use crate::{account::remote::LeftOutFile, agent::Provider, chat::Session, fs_safety};
use std::{
    ffi::OsStr,
    fs,
    io::{self, Read, Seek},
    os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

/// How much of two histories is compared at a time.
const COMPARED: usize = 64 * 1024;
/// Names a staged copy beside its destination, which no provider reads.
const STAGED_PREFIX: &str = ".cagents-handoff-";
/// How old a staged copy is before it counts as abandoned.
const ABANDONED: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Reads a transcript that is stored in another encoding.
type Decode = for<'a> fn(&'a fs::File) -> io::Result<Box<dyn Read + 'a>>;

/// A conversation's history copied beside its place on the alternate account
/// while the original conversation still runs. Committing publishes the final
/// history, adding anything written after staging. Dropping an unpublished
/// stage removes its copy.
#[must_use = "a staged transcript is removed unless it is committed"]
pub struct Staged {
    source: PathBuf,
    /// How the source is encoded, when it isn't stored as the destination is.
    decode: Option<Decode>,
    /// Only a destination that already holds this history will do.
    verify_only: bool,
    destination: PathBuf,
    accept_extension: bool,
    /// The copy, until it is renamed into place or removed.
    temporary: Option<Temporary>,
    /// What the provider keeps beside the transcript of a live conversation.
    sidecar: Option<Sidecar>,
    /// Copies of what a branched conversation goes on from.
    bases: Vec<Staged>,
    /// Set for one of those: how much of the source the branch goes on from.
    /// Only that is copied, and a file the destination has already is never
    /// replaced.
    base_length: Option<u64>,
}

/// Stages `source`'s history for `replacement`'s account. It refuses an
/// alternate account whose copy of the conversation has diverged.
pub fn stage(source: &Session, replacement: &Session) -> Result<Staged, String> {
    stage_as(source, replacement, Staging::Active)
}

fn stage_as(source: &Session, replacement: &Session, staging: Staging) -> Result<Staged, String> {
    let provider = source.launch.provider;
    let (source, destination, bases) = locate(source, replacement)?;
    let bases = bases
        .into_iter()
        .map(stage_base)
        .collect::<io::Result<Vec<_>>>()
        .map_err(rollouts::stays)?;
    stage_transcript(source, destination, staging)
        .and_then(|mut staged| {
            staged.bases = bases;
            if provider == Provider::Claude {
                staged.sidecar = Some(Sidecar::stage(&staged.source, &staged.destination)?);
            }
            Ok(staged)
        })
        .map_err(|error| {
            format!(
                "The conversation history could not be prepared on the alternate account: {error}"
            )
        })
}

/// Prepares history from a removed, at-rest account for `replacement`.
/// In addition to everything [`stage`] copies, this handles a Codex thread
/// whose rollout was compressed (including one already copied or materialized
/// on `replacement` during an earlier account removal). A conversation that
/// went on under `replacement` since it was copied there stays as it is.
pub fn stage_removed(source: &Session, replacement: &Session) -> Result<Staged, String> {
    if let Some(compressed) = compressed_removed(source, replacement)? {
        let (source, destination) = compressed.map_err(rollouts::stays)?;
        let staged = match decode_for(&destination) {
            Some(decode) => verify_existing_transcript(source, destination, decode),
            None => stage_transcript(
                source,
                destination,
                Staging::Idle {
                    clean: false,
                    accept_extension: false,
                },
            ),
        };
        return staged.map_err(|error| {
            format!(
                "The conversation history could not be prepared on the alternate account: {error}"
            )
        });
    }
    stage_as(
        source,
        replacement,
        Staging::Idle {
            clean: true,
            accept_extension: true,
        },
    )
}

/// The compressed rollout of a removed account's Codex conversation and its
/// destination, or why that can't move. None where it has no such rollout.
fn compressed_removed(
    source: &Session,
    replacement: &Session,
) -> Result<Option<io::Result<(PathBuf, PathBuf)>>, String> {
    if source.launch.provider != Provider::Codex {
        return Ok(None);
    }
    let (id, original, target) = homes(source, replacement)?;
    Ok(rollouts::compressed_removed(&original, &target, id).transpose())
}

/// How a compressed rollout is read to compare it with its `destination`. One
/// that is compressed too has to be the same file.
fn decode_for(destination: &Path) -> Option<Decode> {
    let compressed = destination.extension().is_some_and(|ext| ext == "zst");
    (!compressed).then_some(inventory::codex::decoded as Decode)
}

enum Publication {
    Synced,
    Visible(io::Error),
}

impl Staged {
    /// Publish and sync before an account removal can proceed. Returns any
    /// sidecar files left out because they couldn't be read or were symbolic links.
    pub fn commit(self, home: &fs_safety::Root) -> Result<Vec<LeftOutFile>, String> {
        self.commit_with(home, fs_safety::sync_directory)
    }

    fn commit_with(
        mut self,
        home: &fs_safety::Root,
        sync_directory: impl FnMut(&fs_safety::Root) -> io::Result<()>,
    ) -> Result<Vec<LeftOutFile>, String> {
        require_named_home(home).map_err(commit_error)?;
        let (publication, left_out) = commit_transcript(&mut self, |parent| {
            sync_archive_directories(home, parent, sync_directory)
        })
        .map_err(commit_error)?;
        match publication {
            Publication::Synced => Ok(left_out),
            Publication::Visible(error) => Err(commit_error(error)),
        }
    }

    /// Publish the final history after the original provider has closed.
    pub fn commit_after_close(mut self) -> Result<(), String> {
        // Whoever finds a branch there finds all that it goes on from.
        for base in std::mem::take(&mut self.bases).into_iter().rev() {
            base.commit_after_close()?;
        }
        let (publication, _left_out) =
            commit_transcript(&mut self, fs_safety::sync_directory).map_err(commit_error)?;
        if let Publication::Visible(error) = publication {
            // The exact history is already visible. A sync error affects
            // crash durability; the live switch can continue.
            tracing::warn!(%error, "Published account history could not be synced");
        }
        Ok(())
    }

    /// The history to copy, as the source holds it now.
    fn history(&self) -> io::Result<History> {
        let history = History::open(&self.source, self.decode)?;
        match self.base_length {
            Some(length) => history.first(length),
            None => Ok(history),
        }
    }

    /// Publishes what is kept beside the transcript. This comes last before
    /// the transcript itself: whoever finds that on the alternate account
    /// finds its subagents too, and a transcript refused there leaves none.
    fn publish_sidecar(&mut self) -> io::Result<Vec<LeftOutFile>> {
        self.sidecar
            .take()
            .map_or_else(|| Ok(Vec::new()), Sidecar::publish)
    }
}

fn commit_error(error: io::Error) -> String {
    format!("The conversation history could not be moved to the alternate account: {error}")
}

struct Temporary {
    path: PathBuf,
    identity: (u64, u64),
}

impl Temporary {
    fn parent(&self) -> io::Result<fs_safety::Root> {
        open_parent(&self.path)
    }

    fn name(&self) -> &OsStr {
        self.path.file_name().expect("stage has a file name")
    }

    fn require_link(&self, parent: &fs_safety::Root) -> io::Result<()> {
        if still_named(parent, self.name(), self.identity) {
            Ok(())
        } else {
            Err(io::Error::other(
                "The staged history was replaced or removed",
            ))
        }
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        if let Ok(parent) = self.parent()
            && self.require_link(&parent).is_ok()
        {
            let _ = fs_safety::unlink_within(&parent, self.name());
        }
    }
}

fn identity(metadata: &fs::Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

fn still_named(parent: &fs_safety::Root, name: &OsStr, expected: (u64, u64)) -> bool {
    fs_safety::metadata_beneath(parent, Path::new(name))
        .is_ok_and(|named| named.is_file() && identity(&named) == expected)
}

/// Why the saved history of `source`, where that can be read, can't go on
/// under `replacement`'s account. That doesn't change by trying again, unlike
/// what else [`stage`] refuses for, such as a file that can't be read now.
pub fn stays(source: &Session, replacement: &Session) -> Option<String> {
    if source.launch.provider != Provider::Codex {
        return None;
    }
    let (id, original, target) = homes(source, replacement).ok()?;
    let lasting = |error: &io::Error| !rollouts::unreadable(error);
    match rollouts::lineage(&original, &target, id) {
        Ok(lineage) => lineage?
            .bases
            .iter()
            .find_map(|base| compare_base(base).err().filter(lasting)),
        Err(error) => Some(error).filter(lasting),
    }
    .map(rollouts::stays)
}

/// As [`stays`], for what [`stage_removed`] refuses.
pub fn stays_removed(source: &Session, replacement: &Session) -> Option<String> {
    match compressed_removed(source, replacement).ok()? {
        Some(Ok(_)) => None,
        Some(Err(error)) => Some(error)
            .filter(|error| !rollouts::unreadable(error))
            .map(rollouts::stays),
        None => stays(source, replacement),
    }
}

/// Whether `replacement`'s account has the conversation of `source` with other
/// messages than it has here, which [`stage`] never replaces. Reads all that
/// both have in common, so it is for after a move was refused.
pub fn diverged(source: &Session, replacement: &Session) -> bool {
    let compare = || {
        let (path, destination, _) = locate(source, replacement).map_err(io::Error::other)?;
        compare_copy(&path, &destination, None)
    };
    matches!(compare(), Ok(Overlap::Extended | Overlap::Divergent))
}

/// As [`diverged`], for what [`stage_removed`] refuses.
pub fn diverged_removed(source: &Session, replacement: &Session) -> bool {
    matches!(compare_removed(source, replacement), Ok(Overlap::Divergent))
}

/// Whether the conversation of `source`, whose account was removed, went on
/// under `replacement`'s account. [`stage_removed`] leaves that as it is.
pub fn went_on_elsewhere(source: &Session, replacement: &Session) -> bool {
    matches!(compare_removed(source, replacement), Ok(Overlap::Extended))
}

/// What `replacement`'s account holds of a removed account's conversation.
fn compare_removed(source: &Session, replacement: &Session) -> io::Result<Overlap> {
    match compressed_removed(source, replacement).map_err(io::Error::other)? {
        Some(compressed) => {
            let (path, destination) = compressed?;
            let decode = decode_for(&destination);
            let found = compare_copy(&path, &destination, decode)?;
            Ok(match (found, decode) {
                // A copy is only ever made of a whole compressed file, and one
                // that is unpacked there is only ever added to.
                (Overlap::Extended, None) | (Overlap::Start(_), Some(_)) => Overlap::Divergent,
                (found, _) => found,
            })
        }
        None => {
            let (path, destination, _) = locate(source, replacement).map_err(io::Error::other)?;
            compare_copy(&path, &destination, None)
        }
    }
}

fn compare_copy(path: &Path, destination: &Path, decode: Option<Decode>) -> io::Result<Overlap> {
    let mut copy = open_transcript(destination)?;
    require_regular(&copy)?;
    let history = History::open(path, decode)?;
    overlap(&mut copy, &mut history.read()?)
}

/// The conversation's identity and its account's home, with links resolved,
/// and the alternate account's home.
fn homes<'a>(
    source: &'a Session,
    replacement: &Session,
) -> Result<(&'a str, PathBuf, PathBuf), String> {
    let provider = source.launch.provider;
    let id = source
        .launch
        .session_id
        .as_deref()
        .ok_or("The conversation has no confirmed identity")?;
    if uuid::Uuid::parse_str(id).is_err() || id.len() != 36 {
        return Err("Automatic account switching requires an exact provider UUID".into());
    }
    let original = provider
        .session_root(&source.launch.recipe)
        .ok_or("Cannot locate the source account history")?;
    let target = provider
        .session_root(&replacement.launch.recipe)
        .ok_or("Cannot locate the alternate account history")?;
    if !original.is_absolute() || !target.is_absolute() {
        return Err("Account switching needs absolute provider home paths".into());
    }
    let original = original.canonicalize().map_err(|error| error.to_string())?;
    Ok((id, original, target))
}

/// The source transcript, its place under the alternate account's home, and
/// what else it goes on from.
fn locate(
    source: &Session,
    replacement: &Session,
) -> Result<(PathBuf, PathBuf, Vec<rollouts::Base>), String> {
    let (id, original, target) = homes(source, replacement)?;
    let mut bases = Vec::new();
    let path = match source.launch.provider {
        Provider::Claude => {
            crate::agent::claude_transcript(&original, &source.launch.recipe.working_directory, id)?
        }
        Provider::Codex => {
            let lineage = rollouts::lineage(&original, &target, id)
                .and_then(|lineage| {
                    lineage.ok_or_else(|| io::Error::other("The Codex thread's rollout is missing"))
                })
                .map_err(rollouts::stays)?;
            bases = lineage.bases;
            lineage.rollout
        }
        Provider::Omp => return Err("Omp manages its own account rotation".into()),
        Provider::Muse => return Err("Muse uses its system sign-in".into()),
        Provider::OpenCode => return Err("OpenCode uses its system sign-in".into()),
        Provider::Vibe => return Err("Mistral Vibe uses its system sign-in".into()),
        Provider::Antigravity => {
            return Err(crate::agent::antigravity::ACCOUNT_HISTORY_STAYS_HOME.into());
        }
    };
    let relative = path
        .strip_prefix(&original)
        .map_err(|_| "The transcript escapes the original account home")?;
    let destination = target.join(relative);
    Ok((path, destination, bases))
}

fn open_transcript(path: &Path) -> io::Result<fs::File> {
    crate::secure_file::reject_symlink_components(path)?;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

fn require_regular(file: &fs::File) -> io::Result<fs::Metadata> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other("Transcript is not a regular file"));
    }
    Ok(metadata)
}

/// An open transcript, up to the length it had then. A conversation can grow
/// for as long as it is used, so it is read in pieces and never held whole.
struct History {
    file: fs::File,
    length: u64,
    decode: Option<Decode>,
}

impl History {
    fn open(path: &Path, decode: Option<Decode>) -> io::Result<Self> {
        Self::of(open_transcript(path)?, decode)
    }

    fn of(file: fs::File, decode: Option<Decode>) -> io::Result<Self> {
        let length = require_regular(&file)?.len();
        Ok(Self {
            file,
            length,
            decode,
        })
    }

    /// Only its first `length` bytes, which end with a whole record.
    fn first(mut self, length: u64) -> io::Result<Self> {
        let mut last = [0];
        if (1..=self.length).contains(&length) {
            self.file.read_exact_at(&mut last, length - 1)?;
        }
        if last != *b"\n" {
            return Err(io::Error::other(
                "The history this chat was branched from doesn't reach as far as the branch",
            ));
        }
        self.length = length;
        Ok(self)
    }

    /// The stored bytes from `offset` on.
    fn stored(&self, offset: u64) -> io::Result<io::Take<&fs::File>> {
        let mut file = &self.file;
        file.seek(io::SeekFrom::Start(offset))?;
        Ok(file.take(self.length.saturating_sub(offset)))
    }

    /// The history from its start.
    fn read(&self) -> io::Result<Box<dyn Read + '_>> {
        let stored = self.stored(0)?;
        match self.decode {
            Some(decode) => decode(&self.file),
            None => Ok(Box::new(stored)),
        }
    }

    /// Makes `copy` hold exactly this history, keeping what it has of it.
    fn copy_to(&self, copy: &mut fs::File) -> io::Result<()> {
        copy.rewind()?;
        let kept = match overlap(copy, &mut self.stored(0)?)? {
            // What both held when they were compared, which is less than was
            // opened if the history has been cut short since.
            Overlap::Same => copy.stream_position()?,
            Overlap::Start(kept) => kept,
            Overlap::Extended | Overlap::Divergent => 0,
        };
        copy.set_len(kept)?;
        copy.seek(io::SeekFrom::Start(kept))?;
        // On Linux this shares the blocks where the file system can.
        if io::copy(&mut self.stored(kept)?, copy)? != self.length - kept {
            return Err(io::Error::other(
                "The conversation history changed while it was copied",
            ));
        }
        copy.sync_all()
    }
}

/// What an existing copy holds of a history.
enum Overlap {
    Same,
    /// Only the start of it, this many bytes.
    Start(u64),
    /// All of it, and more after it.
    Extended,
    Divergent,
}

fn overlap(existing: &mut impl Read, history: &mut impl Read) -> io::Result<Overlap> {
    let mut held = Vec::with_capacity(COMPARED);
    let mut wanted = Vec::with_capacity(COMPARED);
    let mut length = 0;
    loop {
        held.clear();
        wanted.clear();
        existing
            .by_ref()
            .take(COMPARED as u64)
            .read_to_end(&mut held)?;
        history
            .by_ref()
            .take(COMPARED as u64)
            .read_to_end(&mut wanted)?;
        let shared = held.len().min(wanted.len());
        if held[..shared] != wanted[..shared] {
            return Ok(Overlap::Divergent);
        }
        length += shared as u64;
        match held.len().cmp(&wanted.len()) {
            std::cmp::Ordering::Less => return Ok(Overlap::Start(length)),
            std::cmp::Ordering::Greater => return Ok(Overlap::Extended),
            // Both ended here, or neither has ended yet.
            std::cmp::Ordering::Equal if shared < COMPARED => return Ok(Overlap::Same),
            std::cmp::Ordering::Equal => {}
        }
    }
}

enum Destination {
    Missing,
    Prefix,
    Complete(fs::File),
}

fn destination_status(
    file: io::Result<fs::File>,
    history: &History,
    accept_extension: bool,
) -> io::Result<Destination> {
    match file.and_then(|file| {
        require_regular(&file)?;
        Ok(file)
    }) {
        Ok(mut file) => match overlap(&mut file, &mut history.read()?)? {
            Overlap::Same => Ok(Destination::Complete(file)),
            // An archive accepts an exact copy that the target has
            // extended.
            Overlap::Extended if accept_extension => Ok(Destination::Complete(file)),
            Overlap::Start(_) => Ok(Destination::Prefix),
            Overlap::Extended | Overlap::Divergent => Err(io::Error::other(
                "Alternate account has divergent conversation history; refusing to overwrite it",
            )),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Destination::Missing),
        Err(error) => Err(error),
    }
}

enum Staging {
    Active,
    Idle { clean: bool, accept_extension: bool },
}

fn stage_transcript(source: PathBuf, destination: PathBuf, staging: Staging) -> io::Result<Staged> {
    let history = History::open(&source, None)?;
    let accept_extension = matches!(
        staging,
        Staging::Idle {
            accept_extension: true,
            ..
        }
    );
    let complete = matches!(
        destination_status(open_transcript(&destination), &history, accept_extension)?,
        Destination::Complete(_)
    );
    let temporary = match (complete, staging) {
        (true, Staging::Idle { .. }) => None,
        // A live provider can write during shutdown. Stage a copy when
        // possible so a final append does not need space for the full history.
        // Matching history already works on a read-only destination.
        (true, Staging::Active) => write_stage(&destination, &history, false).ok(),
        (false, staging) => {
            let clean = matches!(staging, Staging::Active | Staging::Idle { clean: true, .. });
            Some(write_stage(&destination, &history, clean)?)
        }
    };
    Ok(Staged {
        source,
        decode: None,
        // A complete destination of an archive may hold newer work.
        // If it changes format before commit, never recreate an older copy.
        verify_only: complete && accept_extension,
        destination,
        accept_extension,
        temporary,
        sidecar: None,
        bases: Vec::new(),
        base_length: None,
    })
}

/// Stages a copy of what a branch goes on from, unless its destination has it.
fn stage_base(base: rollouts::Base) -> io::Result<Staged> {
    let (history, destination) = compare_base(&base)?;
    let temporary = match destination {
        Destination::Complete(_) => None,
        _ => Some(write_stage(&base.destination, &history, false)?),
    };
    Ok(Staged {
        source: base.source,
        decode: None,
        verify_only: temporary.is_none(),
        destination: base.destination,
        accept_extension: true,
        temporary,
        sidecar: None,
        bases: Vec::new(),
        base_length: Some(base.length),
    })
}

/// What `base` holds, and whether its destination has that already.
fn compare_base(base: &rollouts::Base) -> io::Result<(History, Destination)> {
    let history = History::open(&base.source, None)?.first(base.length)?;
    match destination_status(open_transcript(&base.destination), &history, true)? {
        Destination::Prefix => Err(shorter_base()),
        destination => Ok((history, destination)),
    }
}

/// That chat may be open there, so its file isn't replaced by a longer one.
fn shorter_base() -> io::Error {
    io::Error::other(
        "The other account has only an earlier part of the chat this one was branched from",
    )
}

/// Reuse an already complete target that uses a different encoding.
fn verify_existing_transcript(
    source: PathBuf,
    destination: PathBuf,
    decode: Decode,
) -> io::Result<Staged> {
    let history = History::open(&source, Some(decode))?;
    if !matches!(
        destination_status(open_transcript(&destination), &history, true)?,
        Destination::Complete(_)
    ) {
        return Err(changed_verification_target());
    }
    Ok(Staged {
        source,
        decode: Some(decode),
        verify_only: true,
        destination,
        accept_extension: true,
        temporary: None,
        sidecar: None,
        bases: Vec::new(),
        base_length: None,
    })
}

fn changed_verification_target() -> io::Error {
    io::Error::other("The target transcript changed before it could be verified")
}

fn write_stage(destination: &Path, history: &History, clean: bool) -> io::Result<Temporary> {
    let (temporary, _, mut file) = prepare_copy(destination, clean)?;
    history.copy_to(&mut file)?;
    Ok(temporary)
}

fn parent_path(destination: &Path) -> io::Result<&Path> {
    destination
        .parent()
        .ok_or_else(|| io::Error::other("Missing transcript directory"))
}

fn open_read_parent(destination: &Path) -> io::Result<fs_safety::Root> {
    open_directory(parent_path(destination)?)
}

fn open_directory(path: &Path) -> io::Result<fs_safety::Root> {
    crate::secure_file::reject_symlink_components(path)?;
    fs_safety::Root::open_local(path)
}

fn require_named_home(home: &fs_safety::Root) -> io::Result<()> {
    if identity(&open_directory(home.path())?.metadata()?) != identity(&home.metadata()?) {
        return Err(io::Error::other("The alternate account home changed"));
    }
    Ok(())
}

fn sync_archive_directories(
    home: &fs_safety::Root,
    parent: &fs_safety::Root,
    mut sync: impl FnMut(&fs_safety::Root) -> io::Result<()>,
) -> io::Result<()> {
    let relative = parent
        .path()
        .strip_prefix(home.path())
        .map_err(|_| io::Error::other("The transcript escapes the alternate account home"))?;
    let mut directories = vec![home.try_clone()?];
    for component in relative.components() {
        let child = fs_safety::open_directory_beneath(
            directories.last().unwrap(),
            Path::new(component.as_os_str()),
        )
        .map_err(io::Error::other)?;
        directories.push(child);
    }
    let changed = || io::Error::other("The alternate account history directory changed");
    if identity(&directories.last().unwrap().metadata()?) != identity(&parent.metadata()?) {
        return Err(changed());
    }
    // A directory left by an interrupted archive can already exist without
    // its entry being durable. Sync every link up to the inventoried home.
    for directory in directories.iter().rev() {
        sync(directory).map_err(|error| {
            io::Error::other(format!(
                "Could not sync {}: {error}",
                directory.path().display()
            ))
        })?;
    }
    // An open directory can still sync successfully after it has been moved.
    for (directory, child) in directories.iter().zip(directories.iter().skip(1)) {
        let name = child.path().file_name().expect("child has a name");
        let named =
            fs_safety::metadata_beneath(directory, Path::new(name)).map_err(io::Error::other)?;
        if !named.is_dir() || identity(&named) != identity(&child.metadata()?) {
            return Err(changed());
        }
    }
    require_named_home(home)
}

fn open_parent(destination: &Path) -> io::Result<fs_safety::Root> {
    let parent = open_read_parent(destination)?;
    sweep::require_owned(&parent)?;
    Ok(parent)
}

fn create_stage(parent: &fs_safety::Root) -> io::Result<(Temporary, fs::File)> {
    let name = sweep::stage_name()?;
    let raw = std::ffi::CString::new(name.as_bytes()).expect("stage name contains no NUL bytes");
    let file = fs::File::from(crate::descriptor::openat(
        parent.descriptor(),
        &raw,
        libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        0o600,
    )?);
    let temporary = Temporary {
        path: parent.path().join(name),
        identity: identity(&file.metadata()?),
    };
    Ok((temporary, file))
}

fn prepare_copy(
    destination: &Path,
    clean: bool,
) -> io::Result<(Temporary, fs_safety::Root, fs::File)> {
    let path = parent_path(destination)?;
    crate::secure_file::reject_symlink_components(path)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    let parent = open_read_parent(destination)?;
    sweep::exclude_other_writers(&parent)?;
    sweep::require_owned(&parent)?;
    if clean {
        let _ = sweep::copies_in(&parent, 0);
    }
    let (temporary, file) = create_stage(&parent)?;
    Ok((temporary, parent, file))
}

fn commit_transcript(
    staged: &mut Staged,
    sync_directory: impl FnOnce(&fs_safety::Root) -> io::Result<()>,
) -> io::Result<(Publication, Vec<LeftOutFile>)> {
    let history = staged.history()?;
    match destination_status(
        open_transcript(&staged.destination),
        &history,
        staged.accept_extension,
    )? {
        Destination::Complete(file) => {
            let left_out = staged.publish_sidecar()?;
            let parent = open_read_parent(&staged.destination)?;
            return sync_existing(file, &parent, &staged.destination, sync_directory)
                .map(|publication| (publication, left_out));
        }
        Destination::Prefix if staged.base_length.is_some() => return Err(shorter_base()),
        Destination::Prefix | Destination::Missing => {}
    }
    if staged.verify_only {
        return Err(changed_verification_target());
    }
    // If identical history could not be staged, a final append needs a
    // fresh copy. An unchanged identical destination returned above.
    let (parent, mut file) = match &staged.temporary {
        Some(temporary) => {
            let parent = temporary.parent()?;
            temporary.require_link(&parent)?;
            let file = fs_safety::open_beneath_writable(&parent, Path::new(temporary.name()))
                .map_err(io::Error::other)?
                .ok_or_else(|| io::Error::other("The staged history is no longer writable"))?;
            let metadata = file.metadata()?;
            if !metadata.is_file()
                || identity(&metadata) != temporary.identity
                || metadata.nlink() != 1
            {
                return Err(io::Error::other(
                    "The staged history is no longer a regular file",
                ));
            }
            (parent, file)
        }
        None => {
            let (temporary, parent, file) = prepare_copy(&staged.destination, false)?;
            staged.temporary = Some(temporary);
            (parent, file)
        }
    };
    // Reuse a matching prefix on the held descriptor. A shortened or rewritten
    // source replaces the staged bytes on that same descriptor.
    history.copy_to(&mut file)?;
    if staged.base_length.is_some() {
        // Saved chats are listed by when their file last changed, and the copy
        // isn't newer than the chat it is of.
        file.set_modified(history.file.metadata()?.modified()?)?;
    }
    let left_out = staged.publish_sidecar()?;
    let publication = publish(
        staged.temporary.as_ref().unwrap(),
        &parent,
        &staged.destination,
        staged.accept_extension,
        staged.base_length.is_some(),
        sync_directory,
    )?;
    staged.temporary = None;
    Ok((publication, left_out))
}

fn publish(
    temporary: &Temporary,
    parent: &fs_safety::Root,
    destination: &Path,
    accept_extension: bool,
    base: bool,
    sync_directory: impl FnOnce(&fs_safety::Root) -> io::Result<()>,
) -> io::Result<Publication> {
    let name = destination
        .file_name()
        .ok_or_else(|| io::Error::other("Missing transcript name"))?;
    let staged = fs_safety::open_beneath(parent, Path::new(temporary.name()))
        .map_err(io::Error::other)
        .and_then(|file| History::of(file, None))?;
    // Check the destination through the same directory as the rename. A
    // concurrent writer may have changed it while the staged copy was synced.
    let existing = fs_safety::open_beneath(parent, Path::new(name)).map_err(|error| {
        if error.is_not_found() {
            io::Error::new(io::ErrorKind::NotFound, error)
        } else {
            io::Error::other(error)
        }
    });
    let rename = match destination_status(existing, &staged, accept_extension)? {
        Destination::Complete(file) => {
            return sync_existing(file, parent, destination, sync_directory);
        }
        Destination::Prefix if base => return Err(shorter_base()),
        Destination::Missing => fs_safety::rename_new_within,
        Destination::Prefix => fs_safety::rename_within,
    };
    if identity(&parent.metadata()?) != identity(&open_parent(destination)?.metadata()?) {
        return Err(io::Error::other(
            "The alternate account history directory changed",
        ));
    }
    temporary.require_link(parent)?;
    rename(parent, temporary.name(), name).map_err(io::Error::other)?;
    let result = sync_directory(parent);
    verify_publication(parent, destination, temporary.identity, result)
}

fn sync_existing(
    file: fs::File,
    parent: &fs_safety::Root,
    destination: &Path,
    sync_directory: impl FnOnce(&fs_safety::Root) -> io::Result<()>,
) -> io::Result<Publication> {
    // A previous attempt may have published these bytes just before its
    // directory sync failed. Sync the file we compared and its link.
    let matched = identity(&file.metadata()?);
    let result = file.sync_all().and_then(|()| sync_directory(parent));
    verify_publication(parent, destination, matched, result)
}

fn verify_publication(
    parent: &fs_safety::Root,
    destination: &Path,
    matched: (u64, u64),
    sync_result: io::Result<()>,
) -> io::Result<Publication> {
    if !destination
        .file_name()
        .is_some_and(|name| still_named(parent, name, matched))
        || identity(&parent.metadata()?) != identity(&open_read_parent(destination)?.metadata()?)
    {
        return Err(io::Error::other(
            "The alternate account history changed while syncing",
        ));
    }
    Ok(match sync_result {
        Ok(()) => Publication::Synced,
        Err(error) => Publication::Visible(error),
    })
}

mod rollouts;
mod sidecar;
use sidecar::Sidecar;
mod sweep;
pub use sweep::sweep_interrupted;

mod inventory;
pub use inventory::Inventory;
pub use inventory::codex::{histories as codex_histories, history as codex_history};

#[cfg(test)]
mod tests {
    use super::*;

    fn stage_at(source: &Path, destination: &Path) -> io::Result<Staged> {
        stage_transcript(source.to_owned(), destination.to_owned(), Staging::Active)
    }

    fn history(bytes: &[u8]) -> History {
        let mut file = tempfile::tempfile().unwrap();
        io::Write::write_all(&mut file, bytes).unwrap();
        History::of(file, None).unwrap()
    }

    fn copy_transcript(source: &Path, destination: &Path) -> io::Result<()> {
        stage_at(source, destination)?
            .commit(&open_read_parent(source)?)
            .map(|_| ())
            .map_err(io::Error::other)
    }
    #[test]
    fn copies_only_history_and_refuses_divergence_and_symlinks() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.jsonl");
        let target = directory.path().join("account/sessions/target.jsonl");
        fs::write(&source, b"one\ntwo\n").unwrap();
        copy_transcript(&source, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"one\ntwo\n");
        fs::write(&source, b"one\ntwo\nthree\n").unwrap();
        copy_transcript(&source, &target).unwrap();
        fs::write(&source, b"other\n").unwrap();
        assert!(copy_transcript(&source, &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"one\ntwo\nthree\n");
        fs::remove_file(&target).unwrap();
        std::os::unix::fs::symlink(&source, &target).unwrap();
        assert!(copy_transcript(&source, &target).is_err());
    }

    #[test]
    fn a_codex_conversation_in_several_files_is_not_copied_in_part() {
        let id = uuid::Uuid::new_v4();
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        let sessions = home.join("sessions");
        fs::create_dir(&sessions).unwrap();
        let target = home.join("alternate");
        let lineage = || {
            rollouts::lineage(&home, &target, &id.to_string()).map_err(|error| error.to_string())
        };
        let meta = |id: uuid::Uuid, base: serde_json::Value| {
            let payload = serde_json::json!({
                "id": id, "history_mode": "paginated", "history_base": base
            });
            let meta = serde_json::json!({"type": "session_meta", "payload": payload});
            format!("{meta}\n")
        };
        let rollout = sessions.join(format!("rollout-2026-11-27T10-00-00-{id}.jsonl"));
        fs::write(&rollout, meta(id, serde_json::Value::Null)).unwrap();
        assert!(lineage().unwrap().unwrap().bases.is_empty());
        // Codex began this one when the person went back to an earlier message.
        let own = uuid::Uuid::new_v4();
        let later = rollout.with_file_name(format!("rollout-2026-11-27T11-00-00-{id}_{own}.jsonl"));
        fs::write(&later, "").unwrap();
        let refused = lineage().err().unwrap();
        assert!(refused.contains("more than one file"), "{refused}");
        fs::remove_file(&later).unwrap();
        // A fork has a name like any other, and says what it continues. That
        // goes along once it is there.
        let first = meta(own, serde_json::Value::Null);
        let base = serde_json::json!({
            "thread_id": own, "end_ordinal_exclusive": 1, "end_byte_offset": first.len()
        });
        fs::write(&rollout, meta(id, base)).unwrap();
        let refused = lineage().err().unwrap();
        assert!(refused.contains("isn't saved on this account"), "{refused}");
        let original = sessions.join(format!("rollout-2026-11-27T09-00-00-{own}.jsonl"));
        fs::write(&original, &first).unwrap();
        let bases = lineage().unwrap().unwrap().bases;
        assert_eq!(bases.len(), 1);
        assert_eq!(bases[0].source, original);
        assert_eq!(bases[0].length, first.len() as u64);
    }

    #[test]
    fn long_matching_history_extends_exactly_and_identical_copy_preserves_the_entry() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.jsonl");
        let target = directory.path().join("account/sessions/target.jsonl");
        let bytes: Vec<u8> = (0..160 * 1024)
            .map(|offset| ((offset / 997) ^ offset) as u8)
            .collect();
        fs::write(&source, &bytes).unwrap();
        drop(stage_at(&source, &target).unwrap());
        assert!(!target.exists(), "an uncommitted stage publishes nothing");
        assert_eq!(
            fs::read_dir(target.parent().unwrap()).unwrap().count(),
            0,
            "an uncommitted stage leaves no copy behind"
        );

        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, &bytes[..96 * 1024]).unwrap();
        drop(stage_at(&source, &target).unwrap());
        assert_eq!(fs::read(&target).unwrap(), bytes[..96 * 1024]);
        copy_transcript(&source, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), bytes);
        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o600);

        fs::set_permissions(&target, fs::Permissions::from_mode(0o400)).unwrap();
        let parent = target.parent().unwrap();
        fs::set_permissions(parent, fs::Permissions::from_mode(0o550)).unwrap();
        let before = fs::metadata(&target).unwrap();
        let staged = stage_at(&source, &target).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            assert!(staged.temporary.is_none());
        }
        staged
            .commit(&open_directory(directory.path()).unwrap())
            .unwrap();
        let after = fs::metadata(&target).unwrap();
        assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
        assert_eq!(after.mode(), before.mode());
        assert_eq!(fs::read(&target).unwrap(), bytes);
        assert_eq!(fs::read_dir(parent).unwrap().count(), 1);
        assert_eq!(fs::metadata(parent).unwrap().mode() & 0o777, 0o550);
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn late_history_divergence_and_a_longer_destination_preserve_existing_bytes() {
        use std::os::unix::fs::MetadataExt;

        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.jsonl");
        let target = directory.path().join("target.jsonl");
        let bytes = vec![b'x'; 192 * 1024];
        let mut divergent = bytes.clone();
        *divergent.last_mut().unwrap() = b'y';
        fs::write(&source, &bytes).unwrap();
        for previous in [divergent, [bytes.as_slice(), b"extra"].concat()] {
            fs::write(&target, &previous).unwrap();
            let before = fs::metadata(&target).unwrap();
            for commit in [false, true] {
                let error = if commit {
                    copy_transcript(&source, &target).unwrap_err()
                } else {
                    stage_at(&source, &target).map(drop).unwrap_err()
                };
                assert!(error.to_string().contains("divergent conversation history"));
                assert_eq!(fs::read(&target).unwrap(), previous);
                assert_eq!(fs::metadata(&target).unwrap().ino(), before.ino());
                assert_eq!(fs::read(&source).unwrap(), bytes);
                assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
            }
        }
    }

    #[test]
    fn existing_history_comparison_refuses_a_fifo_and_a_directory() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.jsonl");
        let target = directory.path().join("target.jsonl");
        let fifo = directory.path().join("fifo.jsonl");
        fs::write(&source, b"source\n").unwrap();
        fs::write(&target, b"retained\n").unwrap();
        let name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        for rejected in [fifo.as_path(), directory.path()] {
            assert!(stage_at(&source, rejected).is_err());
            assert!(stage_at(rejected, &target).is_err());
        }
        assert_eq!(fs::read(&target).unwrap(), b"retained\n");
        assert_eq!(fs::read(&source).unwrap(), b"source\n");
    }

    #[test]
    fn an_unwritable_destination_fails_while_staging() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.jsonl");
        let account = directory.path().join("account");
        fs::write(&source, b"history\n").unwrap();
        fs::create_dir_all(&account).unwrap();
        // The destination's directory cannot be created, as on a full or
        // read-only file system.
        fs::set_permissions(&account, fs::Permissions::from_mode(0o500)).unwrap();
        let refused = stage_at(&source, &account.join("sessions/target.jsonl"));
        let created = account.join("sessions").exists();
        fs::set_permissions(&account, fs::Permissions::from_mode(0o700)).unwrap();
        // Root writes through the missing permission, as no daemon user can.
        if unsafe { libc::geteuid() } != 0 {
            assert!(
                refused.is_err(),
                "staging must prove the destination writable"
            );
            assert!(!created);
        }
    }

    #[test]
    fn commit_publishes_what_the_conversation_wrote_after_staging() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.jsonl");
        let target = directory.path().join("account/sessions/target.jsonl");
        fs::write(&source, b"one\n").unwrap();
        let mut staged = stage_at(&source, &target).unwrap();
        assert!(!target.exists(), "staging publishes nothing");
        fs::write(&source, b"one\ntwo\n").unwrap();
        commit_transcript(&mut staged, fs_safety::sync_directory).unwrap();
        drop(staged);
        assert_eq!(fs::read(&target).unwrap(), b"one\ntwo\n");
        assert_eq!(fs::read_dir(target.parent().unwrap()).unwrap().count(), 1);

        // A source that rewrote its staged history is copied again in full.
        let rewritten = directory.path().join("account/sessions/rewritten.jsonl");
        let mut staged = stage_at(&source, &rewritten).unwrap();
        fs::write(&source, b"other\n").unwrap();
        commit_transcript(&mut staged, fs_safety::sync_directory).unwrap();
        assert_eq!(fs::read(&rewritten).unwrap(), b"other\n");

        // A writable identical destination is pre-staged in case shutdown
        // appends to the source history.
        let mut staged = stage_at(&source, &rewritten).unwrap();
        assert!(staged.temporary.is_some());
        fs::write(&source, b"other\nmore\n").unwrap();
        commit_transcript(&mut staged, fs_safety::sync_directory).unwrap();
        drop(staged);
        assert_eq!(fs::read(&rewritten).unwrap(), b"other\nmore\n");
        assert_eq!(fs::read_dir(target.parent().unwrap()).unwrap().count(), 2);

        // History that diverged on the alternate account since staging stays.
        fs::write(&source, b"one\ntwo\nthree\n").unwrap();
        let mut staged = stage_at(&source, &target).unwrap();
        fs::write(&target, b"elsewhere\n").unwrap();
        let Err(error) = commit_transcript(&mut staged, fs_safety::sync_directory) else {
            panic!("Divergent destination was accepted");
        };
        assert!(error.to_string().contains("divergent conversation history"));
        drop(staged);
        assert_eq!(fs::read(&target).unwrap(), b"elsewhere\n");
        assert_eq!(fs::read_dir(target.parent().unwrap()).unwrap().count(), 2);
    }

    #[test]
    fn commit_truncates_a_staged_copy_to_the_shortened_source() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.jsonl");
        let target = directory.path().join("target.jsonl");
        fs::write(&source, b"one\ntwo\n").unwrap();
        let staged = stage_at(&source, &target).unwrap();
        fs::write(&source, b"one\n").unwrap();

        staged
            .commit(&open_directory(directory.path()).unwrap())
            .unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"one\n");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
    }

    #[test]
    fn overlap_compares_across_and_exactly_at_the_ends_of_pieces() {
        let long: Vec<u8> = (0..3 * COMPARED).map(|at| (at / 251) as u8).collect();
        for length in [0, 1, COMPARED - 1, COMPARED, COMPARED + 1, 2 * COMPARED] {
            let start = &long[..length];
            assert!(matches!(
                overlap(&mut &*start, &mut &*start).unwrap(),
                Overlap::Same
            ));
            assert!(matches!(
                overlap(&mut &*start, &mut &*long).unwrap(),
                Overlap::Start(held) if held == length as u64
            ));
            assert!(matches!(
                overlap(&mut &*long, &mut &*start).unwrap(),
                Overlap::Extended
            ));
        }
        let mut other = long.clone();
        *other.last_mut().unwrap() ^= 1;
        assert!(matches!(
            overlap(&mut &*other, &mut &*long).unwrap(),
            Overlap::Divergent
        ));
    }

    #[test]
    fn a_history_cut_short_while_it_is_copied_is_refused() {
        for left in [0, 3] {
            let source = history(b"history\n");
            source.file.set_len(left).unwrap();
            let mut copy = tempfile::tempfile().unwrap();
            io::Write::write_all(&mut copy, &b"history\n"[..left as usize]).unwrap();
            assert!(source.copy_to(&mut copy).is_err());
            assert_eq!(copy.metadata().unwrap().len(), left);
        }
    }

    #[test]
    fn commit_refuses_a_fifo_substituted_for_the_staged_copy() {
        use std::os::unix::ffi::OsStrExt;

        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.jsonl");
        let target = directory.path().join("target.jsonl");
        fs::write(&source, b"history\n").unwrap();
        let staged = stage_at(&source, &target).unwrap();
        let temporary = staged.temporary.as_ref().unwrap().path.clone();
        let original = temporary.with_extension("saved");
        // Keep the original inode allocated to rule out immediate inode reuse.
        fs::rename(&temporary, &original).unwrap();
        let name = std::ffi::CString::new(temporary.as_os_str().as_bytes()).unwrap();
        // SAFETY: the NUL-terminated pathname outlives this call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);

        assert!(
            staged
                .commit(&open_directory(directory.path()).unwrap())
                .unwrap_err()
                .contains("replaced or removed")
        );
        assert!(!target.exists());
        assert_eq!(fs::read(original).unwrap(), b"history\n");
        assert!(temporary.exists());
    }

    #[test]
    fn publication_rechecks_the_destination_after_the_copy_is_written() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target.jsonl");
        let bytes = b"original history\n";
        assert!(matches!(
            destination_status(open_transcript(&target), &history(bytes), false).unwrap(),
            Destination::Missing
        ));
        let temporary = write_stage(&target, &history(bytes), false).unwrap();
        let parent = temporary.parent().unwrap();

        fs::write(&target, b"another writer\n").unwrap();
        let Err(error) = publish(
            &temporary,
            &parent,
            &target,
            true,
            false,
            fs_safety::sync_directory,
        ) else {
            panic!("Divergent destination was published");
        };
        assert!(error.to_string().contains("divergent conversation history"));
        assert_eq!(fs::read(&target).unwrap(), b"another writer\n");

        // What a branch goes on from never replaces a shorter copy.
        fs::write(&target, b"original").unwrap();
        let Err(error) = publish(
            &temporary,
            &parent,
            &target,
            true,
            true,
            fs_safety::sync_directory,
        ) else {
            panic!("A shorter base was replaced");
        };
        assert!(error.to_string().contains("only an earlier part"));
        assert_eq!(fs::read(&target).unwrap(), b"original");

        let extension = b"original history\na later event\n";
        fs::write(&target, extension).unwrap();
        let unchanged = identity(&fs::metadata(&target).unwrap());
        assert!(matches!(
            publish(
                &temporary,
                &parent,
                &target,
                true,
                false,
                fs_safety::sync_directory,
            )
            .unwrap(),
            Publication::Synced
        ));
        assert_eq!(identity(&fs::metadata(&target).unwrap()), unchanged);
        assert_eq!(fs::read(target).unwrap(), extension);
    }

    #[test]
    fn strict_retry_must_sync_a_previously_published_history() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.jsonl");
        let account = directory.path().join("account");
        let target = account.join("sessions/2026/11/27/target.jsonl");
        let bytes = b"history\n";
        fs::write(&source, bytes).unwrap();
        fs::create_dir_all(account.join("sessions/2026")).unwrap();
        let home = open_directory(&account).unwrap();
        let expected = [
            account.join("sessions/2026/11/27"),
            account.join("sessions/2026/11"),
            account.join("sessions/2026"),
            account.join("sessions"),
            account.clone(),
        ];
        let stage_for_archive = || {
            stage_transcript(
                source.clone(),
                target.clone(),
                Staging::Idle {
                    clean: true,
                    accept_extension: false,
                },
            )
            .unwrap()
        };
        let fail_at_year = |staged: Staged| {
            let mut synced = Vec::new();
            let error = staged
                .commit_with(&home, |directory| {
                    assert_eq!(fs::read(&target).unwrap(), bytes);
                    synced.push(directory.path().to_owned());
                    if directory.path() == expected[2] {
                        return Err(io::Error::other("injected directory sync failure"));
                    }
                    fs_safety::sync_directory(directory)
                })
                .unwrap_err();
            assert!(error.contains("injected directory sync failure"));
            assert_eq!(synced, expected[..3]);
        };

        let first = stage_for_archive();
        assert!(first.temporary.is_some());
        fail_at_year(first);
        let published = identity(&fs::metadata(&target).unwrap());
        let retry = stage_for_archive();
        assert!(retry.temporary.is_none());
        fail_at_year(retry);

        let mut synced = Vec::new();
        stage_for_archive()
            .commit_with(&home, |directory| {
                synced.push(directory.path().to_owned());
                fs_safety::sync_directory(directory)
            })
            .unwrap();
        assert_eq!(synced, expected);
        assert_eq!(identity(&fs::metadata(&target).unwrap()), published);
        assert_eq!(fs::read(&source).unwrap(), bytes);
        assert_eq!(fs::read_dir(target.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn strict_commit_refuses_an_ancestor_replaced_during_sync() {
        let directory = tempfile::tempdir().unwrap();
        let home = open_directory(directory.path()).unwrap();
        let source = home.path().join("source.jsonl");
        let sessions = home.path().join("sessions");
        let leaf = sessions.join("day");
        let target = leaf.join("target.jsonl");
        fs::write(&source, b"history\n").unwrap();

        let error = stage_at(&source, &target)
            .unwrap()
            .commit_with(&home, |directory| {
                fs_safety::sync_directory(directory)?;
                if directory.path() == home.path() {
                    let old = sessions.with_extension("old");
                    fs::rename(&sessions, &old)?;
                    fs::create_dir(&sessions)?;
                    fs::rename(old.join("day"), &leaf)?;
                }
                Ok(())
            })
            .unwrap_err();
        assert!(error.contains("history directory changed"));
        assert_eq!(fs::read(&target).unwrap(), b"history\n");
        assert_eq!(fs::read(&source).unwrap(), b"history\n");
    }

    #[test]
    fn strict_commit_refuses_a_new_transcript_removed_during_ancestor_sync() {
        let directory = tempfile::tempdir().unwrap();
        let home = open_directory(directory.path()).unwrap();
        let source = home.path().join("source.jsonl");
        let target = home.path().join("sessions/target.jsonl");
        fs::write(&source, b"history\n").unwrap();

        let error = stage_at(&source, &target)
            .unwrap()
            .commit_with(&home, |directory| {
                fs_safety::sync_directory(directory)?;
                if directory.path() == home.path() {
                    fs::remove_file(&target)?;
                }
                Ok(())
            })
            .unwrap_err();
        assert!(error.contains("history changed while syncing"));
        assert!(!target.exists());
        assert_eq!(fs::read(&source).unwrap(), b"history\n");
    }

    #[test]
    fn publication_syncs_an_identical_destination_that_appeared_after_staging() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target.jsonl");
        let bytes = b"history\n";
        let temporary = write_stage(&target, &history(bytes), false).unwrap();
        let parent = temporary.parent().unwrap();
        fs::write(&target, bytes).unwrap();
        let published = identity(&fs::metadata(&target).unwrap());

        let outcome = publish(&temporary, &parent, &target, false, false, |_| {
            Err(io::Error::other("injected directory sync failure"))
        })
        .unwrap();
        let Publication::Visible(error) = outcome else {
            panic!("An identical destination still needs a successful sync");
        };
        assert_eq!(error.to_string(), "injected directory sync failure");
        assert_eq!(identity(&fs::metadata(&target).unwrap()), published);
        assert_eq!(fs::read(&target).unwrap(), bytes);
        drop(temporary);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}

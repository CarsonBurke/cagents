#[cfg(feature = "host")]
use std::time::{Duration, Instant};
#[cfg(target_os = "linux")]
use std::{collections::HashMap, os::unix::ffi::OsStrExt};
use std::{
    collections::{BTreeSet, HashSet},
    ffi::OsStr,
    fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
};

#[cfg(any(target_os = "linux", test, feature = "host"))]
use std::os::unix::fs::MetadataExt;

use super::holder_registry::{Process, exited_as_absent};

const PREFIX: &str = "cagents-codex-";
const RANDOM_BYTES: usize = 6;
pub const TEMP_ENV_KEYS: [&str; 3] = ["TMPDIR", "TMP", "TEMP"];
const PROC: &str = "/proc";

/// How soon the daemon looks again at directories that were still in use,
/// such as by an agent's development server, while no other has been left.
#[cfg(feature = "host")]
const IN_USE_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// What providers of this process left when they ended. The daemon goes on for
/// long, so its own end cannot say when its directories are to go.
static LEFT: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

fn left() -> MutexGuard<'static, BTreeSet<PathBuf>> {
    LEFT.lock().unwrap_or_else(PoisonError::into_inner)
}

// Only the daemon sweeps, and only Linux can tell who uses a directory.
#[cfg_attr(not(all(target_os = "linux", feature = "host")), allow(dead_code))]
struct Owner {
    namespace: u64,
    process: Process,
    /// When the directory was made, on the clock that dates processes.
    created: u64,
}

pub struct PrivateDir {
    directory: Option<tempfile::TempDir>,
    launched: bool,
}

impl PrivateDir {
    /// Relative temporary directories are resolved from the provider's held
    /// launch directory. An absolute path needs no working-directory lookup.
    #[cfg(feature = "host")]
    pub fn create_for_launch(
        inherited: Option<&OsStr>,
        directory: Option<&fs::File>,
        fallback: &Path,
    ) -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        let cwd = directory.map(crate::descriptor::path_of).transpose()?;
        #[cfg(target_os = "macos")]
        let cwd = if inherited.is_some_and(|path| !path.is_empty() && Path::new(path).is_relative())
            || std::env::temp_dir().is_relative()
        {
            directory.map(crate::fs_safety::reaching_path).transpose()?
        } else {
            None
        };
        Self::create(inherited, Some(cwd.as_deref().unwrap_or(fallback)))
    }

    /// Codex makes TMPDIR a writable sandbox root. Keep its synthetic files
    /// private while inheriting the filesystem selected for temporary files.
    pub fn create(inherited: Option<&OsStr>, cwd: Option<&Path>) -> io::Result<Self> {
        let base = base(inherited, cwd)?;
        let namespace = pid_namespace()?;
        let owner = Process::read(std::process::id() as i32)?;
        // PID and start time are published atomically with mkdir, so a
        // daemon's sweep cannot mistake a new directory for an orphan.
        let created = crate::process::clock::start_ticks_now()?;
        let prefix = format!(
            "{PREFIX}{namespace:x}-{:x}-{:x}-{created:x}-",
            owner.pid, owner.start
        );
        Ok(Self {
            directory: Some(
                tempfile::Builder::new()
                    .prefix(&prefix)
                    .rand_bytes(RANDOM_BYTES)
                    .permissions(fs::Permissions::from_mode(0o700))
                    .tempdir_in(base)?,
            ),
            launched: false,
        })
    }

    pub fn path(&self) -> &Path {
        self.directory.as_ref().unwrap().path()
    }

    /// Call immediately after spawn, even if later launch setup can fail.
    pub fn launched(&mut self) {
        self.launched = true;
    }

    /// Gives the directory up once its provider has ended.
    #[cfg(feature = "host")]
    pub fn close(mut self) -> io::Result<()> {
        leave(self.directory.take().unwrap().keep())
    }

    /// Reclaims the directory on a thread of its own once its provider has
    /// ended, so callers do not wait for a look at other processes.
    ///
    /// A directory inside a base the daemon sweeps (`/tmp`, `/var/tmp`) runs
    /// detached and returns `None`: if the caller exits before the scan
    /// finishes, the daemon's sweep removes the orphaned directory. A
    /// directory outside those bases returns its thread handle so a holder can
    /// finish removing it on exit rather than leaving a path nobody else
    /// sweeps.
    #[cfg(feature = "host")]
    pub fn reclaim_in_background(mut self) -> Option<std::thread::JoinHandle<()>> {
        let directory = self.directory.take()?;
        if !self.launched {
            return None;
        }
        let path = directory.keep();
        #[cfg(target_os = "macos")]
        {
            let _ = path;
            None
        }
        #[cfg(target_os = "linux")]
        {
            let swept = is_swept(&path);
            let target = path.clone();
            match std::thread::Builder::new()
                .name("cagents-codex-temp".into())
                .spawn(move || {
                    let _ = reclaim(target);
                }) {
                Ok(handle) => (!swept).then_some(handle),
                Err(_) if swept => None,
                Err(_) => {
                    let _ = reclaim(path);
                    None
                }
            }
        }
    }

    /// Gives the directory up after a provider that ran no commands, so nobody
    /// uses what it left empty.
    pub(crate) fn close_after_check(mut self) {
        let path = self.directory.take().unwrap().keep();
        if fs::remove_dir(&path).is_err() {
            left().insert(path);
        }
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let Some(directory) = self.directory.take() else {
            return;
        };
        if self.launched {
            let _ = leave(directory.keep());
        }
    }
}

fn base(inherited: Option<&OsStr>, cwd: Option<&Path>) -> io::Result<PathBuf> {
    // On Linux temp_dir() reads our own TMPDIR, which can be the same
    // missing directory the launch inherited.
    let fallback = std::env::temp_dir();
    let cwd = cwd.unwrap_or_else(|| Path::new("."));
    for path in inherited.into_iter().chain([fallback.as_os_str()]) {
        if !path.is_empty() {
            match existing_base(&cwd.join(path)) {
                Ok(base) => return Ok(base),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) => {}
                Err(error) => return Err(error),
            }
        }
    }
    existing_base(Path::new("/tmp"))
}

fn existing_base(path: &Path) -> io::Result<PathBuf> {
    // A cagents command run from inside Codex must not tie its new provider
    // to the lifetime of the outer provider's temporary directory.
    let path = fs::canonicalize(path).or_else(|error| {
        // A saved launch may name a private directory that just went away.
        managed_base(path).ok_or(error)?.canonicalize()
    })?;
    let base = managed_base(&path).unwrap_or(&path);
    if !fs::metadata(base)?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    Ok(base.to_path_buf())
}

pub(crate) fn managed_base(path: &Path) -> Option<&Path> {
    path.ancestors()
        .filter(|part| owner(part).is_some())
        .last()?
        .parent()
}

#[cfg(target_os = "linux")]
fn pid_namespace() -> io::Result<u64> {
    Ok(fs::metadata("/proc/self/ns/pid")?.ino())
}

/// Darwin has no PID namespaces: every process shares one PID space, so every
/// directory name carries the same namespace.
#[cfg(target_os = "macos")]
#[allow(clippy::unnecessary_wraps)]
fn pid_namespace() -> io::Result<u64> {
    Ok(0)
}

fn owner(path: &Path) -> Option<Owner> {
    let (namespace, rest) = path
        .file_name()?
        .to_str()?
        .strip_prefix(PREFIX)?
        .split_once('-')?;
    let (pid, rest) = rest.split_once('-')?;
    let (start, rest) = rest.split_once('-')?;
    let (created, suffix) = rest.split_once('-')?;
    if suffix.len() != RANDOM_BYTES || !suffix.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return None;
    }
    let pid = i32::from_str_radix(pid, 16).ok()?;
    if pid <= 0 {
        return None;
    }
    Some(Owner {
        namespace: u64::from_str_radix(namespace, 16).ok()?,
        process: Process {
            pid,
            start: u64::from_str_radix(start, 16).ok()?,
        },
        created: u64::from_str_radix(created, 16).ok()?,
    })
}

fn is_swept(path: &Path) -> bool {
    swept_bases().is_ok_and(|bases| {
        bases
            .iter()
            .any(|base| path.parent() == Some(base.as_path()))
    })
}

/// Reaping a provider does not rule out tools which left its group and still
/// use its directory. Only a look at every process of the user does, which
/// takes seconds on a busy machine. Somebody waits for the provider's end, an
/// update most of all, so the daemon looks later, and once for all of them.
fn leave(path: PathBuf) -> io::Result<()> {
    if !is_swept(&path) {
        // A launch can name another temporary directory, and nobody else
        // would come by there.
        return reclaim(path);
    }
    left().insert(path);
    Ok(())
}

/// Where the daemon looks for directories of providers that have ended.
/// Holders inherit its environment, so they name the same ones.
fn swept_bases() -> io::Result<Vec<PathBuf>> {
    let own = base(std::env::var_os("TMPDIR").as_deref(), None)?;
    // A provider's TMPDIR is usually ours, or the system's other one.
    let system = [PathBuf::from("/tmp"), PathBuf::from("/var/tmp")];
    Ok(if system.contains(&own) {
        system.to_vec()
    } else {
        vec![own]
    })
}

/// The daemon's repeated removal of directories that nobody uses any more.
#[cfg(feature = "host")]
#[derive(Default)]
pub struct Sweep {
    /// What the last look at the processes kept, and when that was.
    in_use: Option<(Instant, HashSet<PathBuf>)>,
}

#[cfg(feature = "host")]
impl Sweep {
    /// Returns how many directories it removed.
    pub fn run(&mut self) -> io::Result<usize> {
        let namespace = pid_namespace()?;
        let mut ended: HashSet<PathBuf> = {
            let mut left = left();
            left.retain(|path| path.is_dir());
            left.iter().cloned().collect()
        };
        let mut listed = Ok(());
        for base in swept_bases()? {
            match orphans(&base, namespace) {
                Ok(orphans) => ended.extend(orphans),
                // One that cannot be read must not keep the others.
                Err(error) => listed = Err(error),
            }
        }
        let removed = self.remove_unused(Path::new(PROC), ended, Instant::now())?;
        listed.map(|()| removed)
    }

    fn remove_unused(
        &mut self,
        proc: &Path,
        ended: HashSet<PathBuf>,
        now: Instant,
    ) -> io::Result<usize> {
        if let Some((looked, in_use)) = &self.in_use
            && now.duration_since(*looked) < IN_USE_INTERVAL
            && ended.is_subset(in_use)
        {
            return Ok(0);
        }
        let mut in_use = ended;
        let mut removed = 0;
        let mut result = Ok(());
        for path in unused(proc, &in_use)? {
            match remove(&path) {
                Ok(()) => {
                    in_use.remove(&path);
                    removed += 1;
                }
                // One that cannot be removed must not keep the others.
                Err(error) => result = Err(error),
            }
        }
        self.in_use = Some((now, in_use));
        result.map(|()| removed)
    }
}

/// The directories in `base` whose owner has ended.
#[cfg(feature = "host")]
fn orphans(base: &Path, namespace: u64) -> io::Result<HashSet<PathBuf>> {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let mut orphans = HashSet::new();
    for entry in fs::read_dir(base)? {
        let entry = entry?;
        let path = entry.path();
        let Some(owner) = owner(&path) else {
            continue;
        };
        if owner.namespace != namespace {
            continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o777 != 0o700 {
            continue;
        }
        let dead = match Process::read(owner.process.pid) {
            Ok(current) => current != owner.process,
            Err(error) => error.kind() == io::ErrorKind::NotFound,
        };
        if dead {
            orphans.insert(path);
        }
    }
    Ok(orphans)
}

fn reclaim(path: PathBuf) -> io::Result<()> {
    let proc = Path::new(PROC);
    #[cfg(all(
        any(test, feature = "test-support"),
        target_os = "linux",
        feature = "host"
    ))]
    let fixture = cleanup_fixture::census_root()?;
    #[cfg(all(
        any(test, feature = "test-support"),
        target_os = "linux",
        feature = "host"
    ))]
    let proc = fixture.as_deref().unwrap_or(proc);
    for path in unused(proc, &HashSet::from([path]))? {
        remove(&path)?;
    }
    Ok(())
}

fn remove(path: &Path) -> io::Result<()> {
    proc_entry(fs::remove_dir_all(path)).map(|_| ())
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct ProcessCensus {
    identities: HashMap<(i32, u64), bool>,
    vanished_during_read: bool,
}

#[cfg(target_os = "linux")]
fn process_census(proc: &Path) -> io::Result<ProcessCensus> {
    let mut census = ProcessCensus::default();
    for entry in fs::read_dir(proc)? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        let Some(stat) = proc_entry(fs::read(entry.path().join("stat")))? else {
            census.vanished_during_read = true;
            continue;
        };
        let (start, live) = process_identity_and_liveness(&stat)
            .ok_or_else(|| io::Error::other("invalid process stat record"))?;
        census.identities.insert((pid, start), live);
    }
    Ok(census)
}

#[cfg(target_os = "linux")]
fn process_identity_and_liveness(stat: &[u8]) -> Option<(u64, bool)> {
    let mut fields = crate::model::agent_recovery::process_stat_fields(stat)?;
    let state = fields.next()?;
    // Skip from field 3 (state) to 20 (num_threads), then to 22 (starttime).
    let threads: u32 = fields.nth(16)?.parse().ok()?;
    let start = fields.nth(1)?.parse().ok()?;
    // A zombie leader can still have live siblings using the directory.
    Some((start, state != "Z" || threads != 1))
}

/// Reaping a group that had already exited cannot transfer a reference.
/// A newly observed group could have passed a reference to an inspected
/// process before becoming a zombie, so it still invalidates the scan.
#[cfg(target_os = "linux")]
fn census_is_stable(before: &ProcessCensus, after: &ProcessCensus) -> bool {
    // A PID that disappeared between readdir and stat may also have been new.
    !after.vanished_during_read
        && after
            .identities
            .iter()
            .all(|(identity, live)| before.identities.get(identity) == Some(live))
        && before
            .identities
            .iter()
            .filter(|&(_, live)| *live)
            .all(|(identity, _)| after.identities.contains_key(identity))
}

#[cfg(target_os = "linux")]
fn unused(proc: &Path, candidates: &HashSet<PathBuf>) -> io::Result<HashSet<PathBuf>> {
    unused_with_census(proc, candidates, || process_census(proc))
}

/// How often every process is inspected while others come and go.
#[cfg(target_os = "linux")]
const FULL_SCANS: usize = 2;
/// How often the processes that started since are, which takes a moment each.
#[cfg(target_os = "linux")]
const CATCH_UP_SCANS: usize = 16;

#[cfg(target_os = "linux")]
fn unused_with_census(
    proc: &Path,
    candidates: &HashSet<PathBuf>,
    mut census: impl FnMut() -> io::Result<ProcessCensus>,
) -> io::Result<HashSet<PathBuf>> {
    if candidates.is_empty() {
        return Ok(HashSet::new());
    }
    let mut unused = candidates.clone();
    let mut processes = census()?;
    let mut inspected = HashSet::new();
    for scan in 1..=FULL_SCANS + CATCH_UP_SCANS {
        for (&(pid, started), _) in processes.identities.iter().filter(|&(_, live)| *live) {
            if !inspected.insert((pid, started)) && scan > FULL_SCANS {
                continue;
            }
            let process = proc.join(pid.to_string());
            match inspect_process(&process, &mut unused) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                    // Every login has some, such as `(sd-pam)`. One started
                    // before a directory was made cannot have inherited it.
                    let may_use = |path: &PathBuf| {
                        owner(path).is_none_or(|directory| started >= directory.created)
                    };
                    if unused.iter().any(may_use)
                        && unreadable_process_may_hold_references(proc, &process)?
                    {
                        let before = unused.len();
                        unused.retain(|path| !may_use(path));
                        tracing::debug!(
                            pid,
                            kept = before - unused.len(),
                            "Keeping Codex temporary directories an unreadable process may use"
                        );
                    }
                }
                Err(error) => return Err(error),
            }
            if unused.is_empty() {
                return Ok(unused);
            }
        }
        let after = census()?;
        // Processes come and go throughout a scan on a busy machine, so waiting
        // for a quiet one would keep every directory. After the full scans only
        // a process that started since can have inherited a reference. What
        // stays unseen is one handed over, during the last scans, by a process
        // that then ended at once, and a child whose PID wrapped around to below
        // where the listing had got.
        let caught_up = scan >= FULL_SCANS
            && !after.vanished_during_read
            && after
                .identities
                .iter()
                .all(|(identity, live)| !live || inspected.contains(identity));
        if caught_up || census_is_stable(&processes, &after) {
            return Ok(unused);
        }
        processes = after;
    }
    tracing::debug!("Deferring Codex temporary cleanup after changes among possible users");
    Ok(HashSet::new())
}

/// Darwin has no procfs, and no other census here can prove that nothing
/// still uses a directory: a tool that left its provider's group may hold it
/// as its cwd, an open file or its TMPDIR. A directory that might be in use
/// must survive, so nothing is reclaimed: each launch leaves its private
/// (0700) directory behind until a Darwin process census can vouch for it.
#[cfg(target_os = "macos")]
#[allow(clippy::unnecessary_wraps)]
fn unused(_proc: &Path, _candidates: &HashSet<PathBuf>) -> io::Result<HashSet<PathBuf>> {
    Ok(HashSet::new())
}

fn proc_entry<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result.map_err(exited_as_absent) {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(target_os = "linux")]
fn protect_path(unused: &mut HashSet<PathBuf>, path: &[u8]) {
    for part in Path::new(OsStr::from_bytes(path)).ancestors() {
        unused.remove(part);
        if unused.is_empty() {
            return;
        }
        // A directory can appear under another spelling of its root, such as
        // `/tmp` and `/var/tmp` when they are the same folder. Its name carries
        // the owner's namespace, PID, start ticks, creation time and random
        // suffix, so the name alone identifies the candidate.
        if let Some(name) = part.file_name()
            && name.as_bytes().starts_with(PREFIX.as_bytes())
            && owner(part).is_some()
        {
            unused.retain(|candidate| candidate.file_name() != Some(name));
            if unused.is_empty() {
                return;
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn without_deleted_suffix(path: &[u8]) -> &[u8] {
    path.strip_suffix(b" (deleted)").unwrap_or(path)
}

#[cfg(target_os = "linux")]
fn mapped_path(mut line: &[u8]) -> Option<&[u8]> {
    for _ in 0..5 {
        line = line.trim_ascii_start();
        line = &line[line.iter().position(u8::is_ascii_whitespace)?..];
    }
    let path = line.trim_ascii_start();
    path.starts_with(b"/").then_some(path)
}

#[cfg(target_os = "linux")]
fn inspect_link(link: &Path, unused: &mut HashSet<PathBuf>) -> io::Result<()> {
    if let Some(path) = proc_entry(fs::read_link(link))? {
        let bytes = path.as_os_str().as_bytes();
        protect_path(unused, without_deleted_suffix(bytes));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn inspect_fds(path: &Path, unused: &mut HashSet<PathBuf>) -> io::Result<()> {
    if let Some(fds) = proc_entry(fs::read_dir(path))? {
        for fd in fds {
            inspect_link(&fd?.path(), unused)?;
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn inspect_maps(path: &Path, unused: &mut HashSet<PathBuf>) -> io::Result<bool> {
    let Some(maps) = proc_entry(fs::read(path))?.filter(|maps| !maps.is_empty()) else {
        return Ok(false);
    };
    for path in maps.split(|byte| *byte == b'\n').filter_map(mapped_path) {
        let path = without_deleted_suffix(path);
        protect_path(unused, path);
        // procfs escapes newlines in mapped filenames. Compare that spelling
        // too, since the escape can also appear literally in a filename.
        if path.windows(4).any(|part| part == b"\\012") {
            unused.retain(|candidate| {
                let escaped: Vec<_> = candidate
                    .as_os_str()
                    .as_bytes()
                    .iter()
                    .flat_map(|byte| {
                        if *byte == b'\n' {
                            b"\\012"
                        } else {
                            std::slice::from_ref(byte)
                        }
                    })
                    .copied()
                    .collect();
                !Path::new(OsStr::from_bytes(path))
                    .starts_with(Path::new(OsStr::from_bytes(&escaped)))
            });
        }
    }
    Ok(true)
}

#[cfg(target_os = "linux")]
fn inspect_process(process: &Path, unused: &mut HashSet<PathBuf>) -> io::Result<()> {
    if let Some(environment) = proc_entry(fs::read(process.join("environ")))? {
        for entry in environment.split(|byte| *byte == 0) {
            for key in TEMP_ENV_KEYS {
                if let Some(value) = entry
                    .strip_prefix(key.as_bytes())
                    .and_then(|rest| rest.strip_prefix(b"="))
                {
                    protect_path(unused, value);
                }
            }
        }
    }
    inspect_fds(&process.join("fd"), unused)?;
    let mut has_maps = inspect_maps(&process.join("maps"), unused)?;
    // Threads can unshare their cwd and file table. When the leader exits
    // the shared mappings can also become visible only through a live thread.
    if let Some(tasks) = proc_entry(fs::read_dir(process.join("task")))? {
        for task in tasks {
            let task = task?;
            let path = task.path();
            inspect_link(&path.join("cwd"), unused)?;
            if Some(task.file_name().as_os_str()) != process.file_name() {
                inspect_fds(&path.join("fd"), unused)?;
                if !has_maps {
                    has_maps = inspect_maps(&path.join("maps"), unused)?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn status_value<'a>(status: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    status
        .split(|byte| *byte == b'\n')
        .find_map(|line| line.strip_prefix(key))
        .map(<[u8]>::trim_ascii)
}

#[cfg(target_os = "linux")]
fn is_exited(status: &[u8]) -> bool {
    // The kernel releases a zombie's resources before its parent reaps it.
    // A zombie leader can still have live siblings using the directory.
    status_value(status, b"State:").is_some_and(|state| state.starts_with(b"Z "))
        && status_value(status, b"Threads:") == Some(b"1")
}

#[cfg(target_os = "linux")]
fn may_share_uid(status: &[u8]) -> bool {
    // A non-dumpable process can have a root-owned proc directory even when
    // it runs as us. Compare credentials instead of proc directory ownership.
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    status_value(status, b"Uid:")
        .and_then(|line| std::str::from_utf8(line).ok())
        .is_none_or(|line| {
            line.split_ascii_whitespace()
                .any(|value| value.parse() == Ok(uid))
        })
}

#[cfg(target_os = "linux")]
fn unreadable_process_may_hold_references(proc: &Path, process: &Path) -> io::Result<bool> {
    let Some(status) = proc_entry(fs::read(process.join("status")))? else {
        // An unreadable resource can race with process exit, but a missing
        // status alone does not establish that its process is gone.
        return process.try_exists();
    };
    if is_exited(&status) {
        return Ok(false);
    }
    let Some(mut parent) = parent(&status) else {
        return Ok(true);
    };
    // Init adopts what outlives its parent. There a tool's `sudo` looks like a
    // system service, but for the login it was started in.
    if parent <= 1 {
        return Ok(may_share_uid(&status) || started_in_our_login(process)?);
    }
    // A tool's `sudo` and what that starts have an ancestor that runs as us,
    // and sshd's process for a connection has none, though it can be ours.
    while parent > 1 {
        let Some(status) = proc_entry(fs::read(proc.join(parent.to_string()).join("status")))?
        else {
            return Ok(true);
        };
        if may_share_uid(&status) {
            return Ok(true);
        }
        let Some(next) = self::parent(&status) else {
            return Ok(true);
        };
        parent = next;
    }
    Ok(false)
}

/// By its control group, which systemd names for the user who logged in, and
/// which `sudo` keeps.
#[cfg(target_os = "linux")]
fn started_in_our_login(process: &Path) -> io::Result<bool> {
    // SAFETY: geteuid has no preconditions.
    let slice = format!("user-{}.slice", unsafe { libc::geteuid() });
    Ok(
        proc_entry(fs::read(process.join("cgroup")))?.is_some_and(|groups| {
            groups
                .split(|byte| matches!(byte, b'/' | b'\n'))
                .any(|part| part == slice.as_bytes())
        }),
    )
}

#[cfg(target_os = "linux")]
fn parent(status: &[u8]) -> Option<i32> {
    std::str::from_utf8(status_value(status, b"PPid:")?)
        .ok()?
        .parse()
        .ok()
}

#[cfg(all(
    any(test, feature = "test-support"),
    target_os = "linux",
    feature = "host"
))]
#[doc(hidden)]
pub mod cleanup_fixture {
    use std::{
        fs, io,
        os::unix::fs::symlink,
        path::{Path, PathBuf},
        process::Command,
    };

    pub const PROC_ROOT: &str = "CAGENTS_TEST_CODEX_TEMP_PROC";

    fn proc_root() -> Option<PathBuf> {
        std::env::var_os(PROC_ROOT).map(PathBuf::from)
    }

    /// The census a test's fixture substitutes for procfs. A product built
    /// with test support, such as the daemon integration tests run, keeps
    /// the real one.
    pub(super) fn census_root() -> io::Result<Option<PathBuf>> {
        if !crate::test_binary::is_test_binary() {
            return Ok(None);
        }
        let Some(proc) = proc_root() else {
            return Ok(None);
        };
        // The synthetic census is a directory of links to real PID entries.
        // Remove links whose PID entry disappeared before the scan starts.
        for entry in fs::read_dir(&proc)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_symlink() && !path.try_exists()? {
                fs::remove_file(path)?;
            }
        }
        Ok(Some(proc))
    }

    /// Run the caller with a procfs census containing only its own provider.
    /// The terminal holder reexecs this test binary and inherits the root.
    /// An unreadable or unstable production census can retain an unused path.
    pub fn run() -> bool {
        if proc_root().is_some() {
            return false;
        }
        let proc = tempfile::tempdir().unwrap();
        let thread = std::thread::current();
        let test = thread.name().expect("named libtest fixture");
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test])
            .env(PROC_ROOT, proc.path())
            .status()
            .unwrap();
        assert!(status.success(), "Codex cleanup fixture failed: {status}");
        true
    }

    pub fn include_provider(pid: i32) {
        let pid = pid.to_string();
        symlink(
            Path::new(super::PROC).join(&pid),
            proc_root().unwrap().join(&pid),
        )
        .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::os::unix::fs::symlink;
    use std::process::Command;
    #[cfg(all(target_os = "linux", feature = "host"))]
    use std::process::Stdio;

    #[cfg(target_os = "linux")]
    fn fake_process(proc: &Path, pid: i32) -> PathBuf {
        let process = proc.join(pid.to_string());
        fs::create_dir_all(&process).unwrap();
        write_process_stat(&process, "S", 1, 1);
        process
    }

    #[cfg(target_os = "linux")]
    fn write_process_stat(process: &Path, state: &str, threads: u32, start: u64) {
        let skipped = "0 ".repeat(16);
        let mut stat = b"1 (fixture) \xff) ".to_vec();
        stat.extend_from_slice(format!("{state} {skipped}{threads} 0 {start}\n").as_bytes());
        fs::write(process.join("stat"), stat).unwrap();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn unreaped_zombies_do_not_defer_cleanup_as_their_pids_disappear() {
        let fixture = tempfile::tempdir().unwrap();
        let proc = fixture.path().join("proc");
        fs::create_dir(&proc).unwrap();
        fake_process(&proc, 1);
        for pid in 2..=7 {
            let zombie = fake_process(&proc, pid);
            write_process_stat(&zombie, "Z", 1, 1);
        }
        let candidate = fixture.path().join("unused");
        let candidates = HashSet::from([candidate]);
        let mut pid = 1;
        let unused = unused_with_census(&proc, &candidates, || {
            if pid > 1 {
                fs::remove_dir_all(proc.join(pid.to_string()))?;
            }
            pid += 1;
            process_census(&proc)
        })
        .unwrap();

        assert_eq!(unused, candidates);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_new_process_can_inherit_a_reference_after_the_first_census() {
        let fixture = tempfile::tempdir().unwrap();
        let proc = fixture.path();
        let parent = fake_process(proc, 1);
        let candidate = PathBuf::from("/base/inherited");
        let mut first = true;
        let candidates = HashSet::from([candidate.clone()]);
        let unused = unused_with_census(proc, &candidates, || {
            if !std::mem::replace(&mut first, false) {
                fs::remove_dir_all(&parent)?;
                let child = fake_process(proc, 2);
                fs::create_dir(child.join("fd"))?;
                symlink(candidate.join("file"), child.join("fd/3"))?;
            }
            process_census(proc)
        })
        .unwrap();

        assert!(unused.is_empty());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_surviving_peer_can_receive_a_reference_from_a_departing_process() {
        let fixture = tempfile::tempdir().unwrap();
        let proc = fixture.path();
        let donor = fake_process(proc, 1);
        let recipient = fake_process(proc, 2);
        let candidate = PathBuf::from("/base/received");
        let candidates = HashSet::from([candidate.clone()]);
        let mut first = true;
        let unused = unused_with_census(proc, &candidates, || {
            if !std::mem::replace(&mut first, false) {
                fs::remove_dir_all(&donor)?;
                fs::create_dir(recipient.join("fd"))?;
                symlink(candidate.join("file"), recipient.join("fd/3"))?;
            }
            process_census(proc)
        })
        .unwrap();

        assert!(unused.is_empty());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_new_zombie_can_have_transferred_a_reference_during_the_scan() {
        let fixture = tempfile::tempdir().unwrap();
        let proc = fixture.path();
        let recipient = fake_process(proc, 1);
        let candidate = PathBuf::from("/base/received");
        let candidates = HashSet::from([candidate.clone()]);
        let mut reads = 0;
        let unused = unused_with_census(proc, &candidates, || {
            reads += 1;
            if reads == 2 {
                let donor = fake_process(proc, 2);
                write_process_stat(&donor, "Z", 1, 1);
                fs::create_dir(recipient.join("fd"))?;
                symlink(candidate.join("file"), recipient.join("fd/3"))?;
            }
            process_census(proc)
        })
        .unwrap();

        assert!(unused.is_empty());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_pid_reaped_before_stat_can_have_transferred_a_reference() {
        let fixture = tempfile::tempdir().unwrap();
        let proc = fixture.path();
        let recipient = fake_process(proc, 1);
        let candidate = PathBuf::from("/base/received");
        let candidates = HashSet::from([candidate.clone()]);
        let mut reads = 0;
        let unused = unused_with_census(proc, &candidates, || {
            reads += 1;
            if reads == 2 {
                fs::create_dir(proc.join("2"))?;
                fs::create_dir(recipient.join("fd"))?;
                symlink(candidate.join("file"), recipient.join("fd/3"))?;
            } else if reads == 3 {
                fs::remove_dir(proc.join("2"))?;
            }
            process_census(proc)
        })
        .unwrap();

        assert!(unused.is_empty());
        assert_eq!(reads, 2);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn processes_that_keep_starting_do_not_defer_cleanup_or_hide_a_reference() {
        for (holder, kept) in [(None, false), (Some(5), true)] {
            let fixture = tempfile::tempdir().unwrap();
            let proc = fixture.path();
            fake_process(proc, 1);
            let candidate = PathBuf::from("/base/candidate");
            let candidates = HashSet::from([candidate.clone()]);
            let mut pid = 1;
            let unused = unused_with_census(proc, &candidates, || {
                // Each census finds the last newcomer gone and another there,
                // until the machine is quiet for a moment.
                if pid > 1 {
                    fs::remove_dir_all(proc.join(pid.to_string())).ok();
                }
                pid += 1;
                if pid < 7 {
                    let process = fake_process(proc, pid);
                    if holder == Some(pid) {
                        fs::create_dir(process.join("fd"))?;
                        symlink(candidate.join("file"), process.join("fd/3"))?;
                    }
                }
                process_census(proc)
            })
            .unwrap();
            assert_eq!(unused.is_empty(), kept, "{holder:?}");
        }
    }

    #[test]
    fn relative_tmpdir_uses_launch_cwd_and_managed_paths_do_not_nest() {
        let fixture = tempfile::tempdir().unwrap();
        let base = fixture.path().join("temp");
        fs::create_dir(&base).unwrap();
        let outer = PrivateDir::create(Some(OsStr::new("temp")), Some(fixture.path())).unwrap();
        let inner = PrivateDir::create(Some(outer.path().as_os_str()), None).unwrap();
        let nested = outer.path().join("nested");
        fs::create_dir(&nested).unwrap();
        let nested = PrivateDir::create(Some(nested.as_os_str()), None).unwrap();

        let base = base.canonicalize().unwrap();
        assert_eq!(outer.path().parent(), Some(base.as_path()));
        assert_eq!(inner.path().parent(), Some(base.as_path()));
        assert_eq!(nested.path().parent(), Some(base.as_path()));
        assert_ne!(outer.path(), inner.path());
        assert_eq!(fs::metadata(inner.path()).unwrap().mode() & 0o777, 0o700);
    }

    #[test]
    fn missing_tmpdir_uses_the_system_fallback() {
        const MISSING: &str = "CAGENTS_TEST_MISSING_TMPDIR";
        if let Some(missing) = std::env::var_os(MISSING) {
            assert_eq!(std::env::temp_dir(), Path::new(&missing));
            assert_eq!(
                base(Some(&missing), None).unwrap(),
                Path::new("/tmp").canonicalize().unwrap()
            );
            return;
        }

        let fixture = tempfile::tempdir().unwrap();
        let missing = fixture.path().join("missing");
        assert_eq!(
            base(Some(missing.as_os_str()), None).unwrap(),
            base(None, None).unwrap()
        );
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon::codex_temp::tests::missing_tmpdir_uses_the_system_fallback",
            ])
            .env(MISSING, &missing)
            .env("TMPDIR", &missing)
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    #[cfg(target_os = "linux")] // A procfs census.
    fn open_fds_and_mappings_keep_directories_without_environment_or_cwd_references() {
        let fixture = tempfile::tempdir().unwrap();
        let proc = fixture.path();
        fs::create_dir(fake_process(proc, 1).join("fd")).unwrap();
        let open = PathBuf::from("/base/open");
        let mapped = PathBuf::from("/base/mapped with space\nand newline");
        let unrelated = PathBuf::from("/base/mapped with space");
        symlink(open.join("file"), proc.join("1/fd/8")).unwrap();
        fs::write(proc.join("1/maps"), b"7fa-7fb r--p 00000000 08:07 12345  /base/mapped with space\\012and newline/deleted file (deleted)\n").unwrap();

        let candidates = HashSet::from([open, mapped, unrelated.clone()]);
        assert_eq!(
            unused(proc, &candidates).unwrap(),
            HashSet::from([unrelated])
        );
    }

    #[test]
    #[cfg(target_os = "linux")] // A procfs census.
    fn another_spelling_of_the_same_temp_root_still_protects_a_candidate() {
        let fixture = tempfile::tempdir().unwrap();
        let proc = fixture.path();
        let process = fake_process(proc, 1);
        fs::create_dir(process.join("fd")).unwrap();
        fs::create_dir_all(process.join("task/1")).unwrap();

        let name = |suffix: &str| format!("{PREFIX}1-2-3-4-{suffix}");
        let by_fd = PathBuf::from("/tmp").join(name("Fd1234"));
        let by_fd_alias = PathBuf::from("/var/tmp").join(name("Fd1234"));
        let by_env = PathBuf::from("/tmp").join(name("Env567"));
        let by_cwd = PathBuf::from("/tmp").join(name("Cwd890"));
        let by_map = PathBuf::from("/tmp").join(name("Map123"));
        let unused_codex = PathBuf::from("/tmp").join(name("Free99"));
        let unused_plain = PathBuf::from("/tmp/plain");

        // The process refers to every live directory through `/var/tmp`,
        // including descendant files, deleted mappings, and trailing slashes.
        symlink(by_fd_alias.join("nested/file"), process.join("fd/3")).unwrap();
        symlink(
            Path::new("/var/tmp").join(name("Cwd890")),
            process.join("task/1/cwd"),
        )
        .unwrap();
        symlink(
            Path::new("/var/tmp").join(format!("{}-extra/file", name("Free99"))),
            process.join("fd/4"),
        )
        .unwrap();
        symlink("/var/tmp/plain/file", process.join("fd/5")).unwrap();
        fs::write(
            process.join("environ"),
            format!("TMPDIR=/var/tmp/{}/\0", name("Env567")),
        )
        .unwrap();
        fs::write(
            process.join("maps"),
            format!(
                "7fa-7fb r--p 00000000 08:07 12345  /var/tmp/{}/blob (deleted)\n",
                name("Map123")
            ),
        )
        .unwrap();

        let candidates = HashSet::from([
            by_fd,
            by_fd_alias,
            by_env,
            by_cwd,
            by_map,
            unused_codex.clone(),
            unused_plain.clone(),
        ]);
        assert_eq!(
            unused(proc, &candidates).unwrap(),
            HashSet::from([unused_codex, unused_plain])
        );
    }

    #[test]
    #[cfg(target_os = "linux")] // A procfs census.
    fn a_non_leader_threads_working_directory_is_a_live_reference() {
        let fixture = tempfile::tempdir().unwrap();
        let proc = fixture.path();
        let candidate = PathBuf::from("/base/in-use");
        let leader = fake_process(proc, 1);
        write_process_stat(&leader, "Z", 2, 1);
        fs::create_dir_all(leader.join("task/2")).unwrap();
        symlink(candidate.join("working"), proc.join("1/task/2/cwd")).unwrap();
        assert!(
            unused(proc, &HashSet::from([candidate]))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    #[cfg(target_os = "linux")] // A procfs census.
    fn an_unreadable_same_user_process_keeps_the_directory() {
        let fixture = tempfile::tempdir().unwrap();
        let proc = fixture.path();
        let process = fake_process(proc, 1);
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        fs::write(
            process.join("status"),
            format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
        )
        .unwrap();
        let environ = process.join("environ");
        fs::write(&environ, b"").unwrap();
        fs::set_permissions(&environ, fs::Permissions::from_mode(0o000)).unwrap();
        let candidate = PathBuf::from("/base/might-be-in-use");
        let candidates = HashSet::from([candidate]);
        match fs::read(environ) {
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                assert!(unused(proc, &candidates).unwrap().is_empty());
            }
            // A privileged test process can bypass the mode bits. An
            // unexpected procfs error must also prevent any cleanup.
            Ok(_) => {
                fs::write(process.join("fd"), b"").unwrap();
                assert_eq!(
                    unused(proc, &candidates).unwrap_err().kind(),
                    io::ErrorKind::NotADirectory
                );
            }
            Err(error) => panic!("{error}"),
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn an_unreadable_process_keeps_only_what_it_can_have_inherited() {
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        if uid == 0 {
            return; // Nothing is unreadable to root.
        }
        let directory =
            |created: u64| PathBuf::from(format!("/base/{PREFIX}1-1-1-{created:x}-AbCd12"));
        let newer = directory(101);
        let candidates = HashSet::from([directory(99), directory(100), newer.clone()]);
        let not_inherited = HashSet::from([newer]);
        let ours = [
            (2, 1, uid),     // Our shell.
            (3, 2, uid + 1), // Its `sudo`.
            (4, 1, uid + 1), // sshd, and its process for a connection.
            (5, 4, uid + 1),
        ];
        for (name, parent, runs_as, expected) in [
            ("our orphan", 1, uid, &not_inherited),
            ("our tool", 2, uid, &not_inherited),
            ("sudo", 2, uid + 1, &not_inherited),
            ("what sudo starts", 3, uid + 1, &not_inherited),
            ("what sudo starts as us", 3, uid, &not_inherited),
            ("our ssh connection", 5, uid, &candidates),
            ("sudo from our login, orphaned", 1, uid + 1, &not_inherited),
            ("a system service", 1, uid + 1, &candidates),
        ] {
            let fixture = tempfile::tempdir().unwrap();
            let proc = fixture.path();
            for (pid, parent, uid) in ours.into_iter().chain([(9, parent, runs_as)]) {
                let process = fake_process(proc, pid);
                write_process_stat(&process, "S", 1, 100);
                fs::write(
                    process.join("status"),
                    format!("PPid:\t{parent}\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
                )
                .unwrap();
            }
            let group = if name.contains("login") {
                format!("user.slice/user-{uid}.slice/session-5.scope")
            } else {
                "system.slice/a.service".into()
            };
            fs::write(proc.join("9/cgroup"), format!("0::/{group}\n")).unwrap();
            let environ = proc.join("9/environ");
            fs::write(&environ, b"").unwrap();
            fs::set_permissions(&environ, fs::Permissions::from_mode(0o000)).unwrap();
            assert_eq!(&unused(proc, &candidates).unwrap(), expected, "{name}");
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn an_unreadable_zombie_can_only_keep_references_through_live_threads() {
        let fixture = tempfile::tempdir().unwrap();
        let process = fixture.path();
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        for (threads, can_hold_references) in [(1, false), (2, true)] {
            fs::write(
                process.join("status"),
                format!(
                    "State:\tZ (zombie)\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\nThreads:\t{threads}\n"
                ),
            )
            .unwrap();
            assert_eq!(
                unreadable_process_may_hold_references(fixture.path(), process).unwrap(),
                can_hold_references
            );
        }
    }

    #[test]
    fn an_ended_provider_waits_for_no_look_at_the_processes() {
        // Where a launch without a TMPDIR of its own puts it.
        let mut temp = PrivateDir::create(None, None).unwrap();
        temp.launched();
        let path = temp.path().to_owned();
        drop(temp);
        assert!(path.is_dir());
        assert!(left().remove(&path));
        fs::remove_dir(path).unwrap();
    }

    #[test]
    fn a_check_leaves_only_a_directory_with_something_in_it() {
        let fixture = tempfile::tempdir().unwrap();
        for filled in [false, true] {
            let mut temp = PrivateDir::create(Some(fixture.path().as_os_str()), None).unwrap();
            temp.launched();
            let path = temp.path().to_owned();
            if filled {
                fs::write(path.join("file"), b"").unwrap();
            }
            temp.close_after_check();
            assert_eq!(path.is_dir(), filled);
            assert_eq!(left().remove(&path), filled);
        }
    }

    #[test]
    #[cfg(all(target_os = "linux", feature = "host"))]
    fn a_sweep_looks_again_only_for_a_new_directory_or_after_a_while() {
        let fixture = tempfile::tempdir().unwrap();
        let base = fixture.path().canonicalize().unwrap();
        let proc = base.join("proc");
        let holder = fake_process(&proc, 1);
        fs::create_dir(holder.join("fd")).unwrap();
        let [used, idle, later] = ["used", "idle", "later"].map(|name| {
            let path = base.join(name);
            fs::create_dir(&path).unwrap();
            path
        });
        let link = holder.join("fd/3");
        symlink(used.join("file"), &link).unwrap();

        let mut sweep = Sweep::default();
        let start = Instant::now();
        let mut run = |ended: &[&PathBuf], after: Duration| {
            sweep
                .remove_unused(
                    &proc,
                    ended.iter().copied().cloned().collect(),
                    start + after,
                )
                .unwrap()
        };
        assert_eq!(run(&[&used, &idle], Duration::ZERO), 1);
        assert!(used.is_dir() && !idle.exists());

        fs::remove_file(&link).unwrap();
        assert_eq!(run(&[&used], IN_USE_INTERVAL / 2), 0);
        assert!(used.is_dir(), "nothing new was left");
        assert_eq!(run(&[&used, &later], IN_USE_INTERVAL / 2), 2);
        assert!(!used.exists() && !later.exists());

        fs::create_dir(&used).unwrap();
        symlink(used.join("file"), &link).unwrap();
        assert_eq!(run(&[&used], IN_USE_INTERVAL), 0);
        fs::remove_file(&link).unwrap();
        assert_eq!(run(&[&used], IN_USE_INTERVAL * 2), 1);
    }

    #[test]
    #[cfg(all(target_os = "linux", feature = "host"))] // A procfs census.
    fn sweep_reclaims_dead_owners_after_their_last_user_exits() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let namespace = pid_namespace().unwrap();
        let owner = Process::read(std::process::id() as i32).unwrap();
        let active = PrivateDir::create(Some(root.as_os_str()), None).unwrap();
        // A recycled PID must not keep a dead owner's directory alive.
        let orphan = root.join(format!(
            "{PREFIX}{namespace:x}-{:x}-{:x}-{:x}-AbCd12",
            owner.pid,
            owner.start + 1,
            crate::process::clock::start_ticks_now().unwrap()
        ));
        fs::create_dir(&orphan).unwrap();
        fs::set_permissions(&orphan, fs::Permissions::from_mode(0o700)).unwrap();
        let unrelated = root.join("codex-unrelated");
        fs::create_dir(&unrelated).unwrap();
        let proc = root.join("proc");
        fs::create_dir(&proc).unwrap();
        let mut child = Command::new("/bin/cat")
            .env_remove("TMPDIR")
            .current_dir(&orphan)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let child_entry = proc.join(child.id().to_string());
        symlink(format!("/proc/{}", child.id()), &child_entry).unwrap();

        let sweep = || {
            let orphans = orphans(&root, namespace).unwrap();
            assert_eq!(orphans, HashSet::from([orphan.clone()]));
            Sweep::default()
                .remove_unused(&proc, orphans, Instant::now())
                .unwrap()
        };
        assert_eq!(sweep(), 0);
        assert!(active.path().is_dir());
        assert!(orphan.is_dir());
        assert!(unrelated.is_dir());

        assert!(child.wait().unwrap().success());
        // The fixture's link persists after the kernel removes the PID entry.
        fs::remove_file(child_entry).unwrap();
        assert_eq!(sweep(), 1);
        assert!(!orphan.exists());
        assert!(active.path().is_dir());
        assert!(unrelated.is_dir());
    }
}

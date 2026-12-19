//! Cross-process disk cache for `gh repo view` repository resolutions.
//!
//! Shared across `cagentsd` (Work board) and every `cagents-ui` window via
//! `polling::shared_root()` so multiple processes polling the same checkouts
//! do not repeat identical GraphQL repository-resolution queries.
use super::{
    GitHubRepoKey, PullRequest, PullRequestCheck, PullRequestKey, SidebarListing, numbered::Issue,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{OpenOptionsExt as _, PermissionsExt},
        },
    },
    path::{Path, PathBuf},
};

const CACHE_FILE: &str = "repo-resolutions.json";
const LOCK_FILE: &str = "repo-resolutions.lock";
const LISTING_CACHE_FILE: &str = "sidebar-listings.json";
const LISTING_LOCK_FILE: &str = "sidebar-listings.lock";
const BRANCH_HEADS_CACHE_FILE: &str = "branch-heads.json";
const BRANCH_HEADS_LOCK_FILE: &str = "branch-heads.lock";
const CHECKS_CACHE_FILE: &str = "pr-checks.json";
const CHECKS_LOCK_FILE: &str = "pr-checks.lock";
const NUMBERED_CACHE_FILE: &str = "numbered-items.json";
const NUMBERED_LOCK_FILE: &str = "numbered-items.lock";
const FORMAT_VERSION: u32 = 1;
const MAX_ENTRIES: usize = 256;
const MAX_CACHE_BYTES: u64 = 128 * 1024;
const MAX_LISTING_ENTRIES: usize = 64;
const MAX_LISTING_CACHE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_BRANCH_HEAD_ENTRIES: usize = 512;
const MAX_BRANCH_HEAD_CACHE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_CHECKS_ENTRIES: usize = 256;
const MAX_CHECKS_CACHE_BYTES: u64 = 1024 * 1024;
const MAX_NUMBERED_ENTRIES: usize = 1024;
const MAX_NUMBERED_CACHE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct DiskCache {
    version: u32,
    entries: BTreeMap<String, CachedResolution>,
}

#[derive(Serialize, Deserialize)]
struct ListingDiskCache {
    version: u32,
    entries: BTreeMap<String, CachedSidebarListing>,
}

#[derive(Serialize, Deserialize)]
struct BranchHeadsDiskCache {
    version: u32,
    entries: BTreeMap<String, CachedBranchHead>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct CachedBranchHead {
    pub(super) recorded_at: u64,
    pub(super) expires_at: u64,
    pub(super) pull_request: Option<PullRequest>,
}

#[derive(Serialize, Deserialize)]
struct ChecksDiskCache {
    version: u32,
    entries: BTreeMap<String, CachedPrChecks>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct CachedPrChecks {
    pub(super) recorded_at: u64,
    pub(super) expires_at: u64,
    #[serde(default)]
    pub(super) pull_request_key: Option<String>,
    pub(super) checks: Vec<PullRequestCheck>,
}

#[derive(Serialize, Deserialize)]
struct NumberedDiskCache {
    version: u32,
    entries: BTreeMap<String, CachedNumbered>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) enum CachedNumberedValue {
    PullRequest(Box<PullRequest>),
    Issue(Box<Issue>),
    Missing,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct CachedNumbered {
    pub(super) recorded_at: u64,
    pub(super) expires_at: u64,
    pub(super) value: CachedNumberedValue,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct CachedSidebarListing {
    pub(super) listed_at: u64,
    pub(super) etag: Option<String>,
    pub(super) settling: bool,
    pub(super) listed: SidebarListing,
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedResolution {
    key: GitHubRepoKey,
    expires_at: u64,
}

struct CacheLock(File);

impl CacheLock {
    fn acquire(root: &Path, lock_file: &str, operation: libc::c_int) -> io::Result<Self> {
        crate::github_status::private_directory(root)?;
        let lock_path = root.join(lock_file);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&lock_path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Repository cache lock is not a regular file",
            ));
        }
        loop {
            // SAFETY: `file` owns a live descriptor for the duration of `flock`.
            let rc = unsafe { libc::flock(file.as_raw_fd(), operation) };
            if rc == 0 {
                return Ok(Self(file));
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

impl Drop for CacheLock {
    fn drop(&mut self) {
        // SAFETY: `self.0` owns a live descriptor locked by this guard.
        let _ = unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn update_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn update_opt_str(hasher: &mut Sha256, value: Option<&str>) {
    match value {
        Some(text) => {
            hasher.update([1]);
            update_bytes(hasher, text.as_bytes());
        }
        None => hasher.update([0]),
    }
}

fn update_opt_os(hasher: &mut Sha256, value: Option<&OsStr>) {
    match value {
        Some(text) => {
            hasher.update([1]);
            update_bytes(hasher, text.as_bytes());
        }
        None => hasher.update([0]),
    }
}

/// Computes an opaque SHA-256 cache key over all inputs that determine what
/// `gh repo view` resolves for a checkout, avoiding writing raw paths or
/// credentials into disk keys.
#[allow(clippy::too_many_arguments)]
pub(super) fn fingerprint(
    repository: &Path,
    review: bool,
    remotes: &[crate::git::RemoteRecord],
    ssh_hosts: &BTreeMap<String, String>,
    gh: &Path,
    credentials: &str,
    host: Option<&OsStr>,
    repo_override: Option<&OsStr>,
) -> String {
    let mut hasher = Sha256::new();
    update_bytes(&mut hasher, b"cagents-repo-resolution-v1");
    update_bytes(&mut hasher, repository.as_os_str().as_bytes());
    hasher.update([u8::from(review)]);
    hasher.update((remotes.len() as u64).to_le_bytes());
    for remote in remotes {
        update_bytes(&mut hasher, remote.name.as_bytes());
        update_opt_str(&mut hasher, remote.fetch_url.as_deref());
        update_opt_str(&mut hasher, remote.push_url.as_deref());
        update_opt_str(&mut hasher, remote.gh_resolved.as_deref());
    }
    hasher.update((ssh_hosts.len() as u64).to_le_bytes());
    for (alias, resolved) in ssh_hosts {
        update_bytes(&mut hasher, alias.as_bytes());
        update_bytes(&mut hasher, resolved.as_bytes());
    }
    update_bytes(&mut hasher, gh.as_os_str().as_bytes());
    update_bytes(&mut hasher, credentials.as_bytes());
    update_opt_os(&mut hasher, host);
    update_opt_os(&mut hasher, repo_override);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn read_disk_cache(path: &Path) -> Option<DiskCache> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_CACHE_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_CACHE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_CACHE_BYTES {
        return None;
    }
    let cache = serde_json::from_slice::<DiskCache>(&bytes).ok()?;
    (cache.version == FORMAT_VERSION).then_some(cache)
}

/// Looks up a fresh cached repository resolution in `root`.
pub(super) fn lookup(root: &Path, key: &str, now_unix: u64) -> Option<(GitHubRepoKey, u64)> {
    let path = root.join(CACHE_FILE);
    if !path.exists() {
        return None;
    }
    let _lock = CacheLock::acquire(root, LOCK_FILE, libc::LOCK_SH).ok()?;
    let cache = read_disk_cache(&path)?;
    let entry = cache.entries.get(key)?;
    (entry.expires_at > now_unix).then(|| (entry.key.clone(), entry.expires_at))
}

/// Persists a fresh repository resolution into `root`, pruning expired entries
/// and keeping the cache bounded to [`MAX_ENTRIES`].
pub(super) fn record(
    root: &Path,
    key: String,
    repository: &GitHubRepoKey,
    now_unix: u64,
    expires_at: u64,
) -> io::Result<()> {
    let _lock = CacheLock::acquire(root, LOCK_FILE, libc::LOCK_EX)?;
    let path = root.join(CACHE_FILE);
    let mut entries = read_disk_cache(&path)
        .map(|cache| cache.entries)
        .unwrap_or_default();
    entries.retain(|_, entry| entry.expires_at > now_unix);
    entries.insert(
        key,
        CachedResolution {
            key: repository.clone(),
            expires_at,
        },
    );
    while entries.len() > MAX_ENTRIES {
        let Some(oldest) = entries
            .iter()
            .min_by_key(|(_, entry)| entry.expires_at)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        entries.remove(&oldest);
    }
    let payload = serde_json::to_vec(&DiskCache {
        version: FORMAT_VERSION,
        entries,
    })
    .map_err(io::Error::other)?;
    if payload.len() as u64 > MAX_CACHE_BYTES {
        return Ok(());
    }
    let mut temp = tempfile::Builder::new()
        .prefix(".repo-resolutions.")
        .tempfile_in(root)?;
    temp.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    temp.write_all(&payload)?;
    temp.flush()?;
    temp.persist(&path).map_err(|error| error.error)?;
    Ok(())
}
/// Computes an opaque SHA-256 key over credential fingerprint and repository
/// identity for sharing sidebar ETag + PR listings across windows.
pub(super) fn listing_fingerprint(credential: &str, repository: &GitHubRepoKey) -> String {
    let mut hasher = Sha256::new();
    update_bytes(&mut hasher, b"cagents-sidebar-listing-v1");
    update_bytes(&mut hasher, credential.as_bytes());
    update_bytes(&mut hasher, repository.host.as_bytes());
    update_opt_str(
        &mut hasher,
        repository.port.map(|p| p.to_string()).as_deref(),
    );
    update_bytes(&mut hasher, repository.owner.as_bytes());
    update_bytes(&mut hasher, repository.name.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn read_listing_disk_cache(path: &Path) -> Option<ListingDiskCache> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_LISTING_CACHE_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_LISTING_CACHE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_LISTING_CACHE_BYTES {
        return None;
    }
    let cache = serde_json::from_slice::<ListingDiskCache>(&bytes).ok()?;
    (cache.version == FORMAT_VERSION).then_some(cache)
}

/// Looks up a shared sidebar ETag + listing written by another window or
/// earlier run, if younger than `max_age_secs`.
pub(super) fn lookup_listing(
    root: &Path,
    key: &str,
    now_unix: u64,
    max_age_secs: u64,
) -> Option<CachedSidebarListing> {
    let path = root.join(LISTING_CACHE_FILE);
    if !path.exists() {
        return None;
    }
    let _lock = CacheLock::acquire(root, LISTING_LOCK_FILE, libc::LOCK_SH).ok()?;
    let cache = read_listing_disk_cache(&path)?;
    let entry = cache.entries.get(key)?;
    (now_unix.saturating_sub(entry.listed_at) < max_age_secs).then(|| entry.clone())
}

/// Persists a sidebar ETag + listing into `root`, pruning stale entries and
/// keeping the shared cache bounded to [`MAX_LISTING_ENTRIES`] and
/// [`MAX_LISTING_CACHE_BYTES`].
pub(super) fn record_listing(
    root: &Path,
    key: String,
    entry: CachedSidebarListing,
    now_unix: u64,
    max_age_secs: u64,
) -> io::Result<()> {
    let _lock = CacheLock::acquire(root, LISTING_LOCK_FILE, libc::LOCK_EX)?;
    let path = root.join(LISTING_CACHE_FILE);
    let mut entries = read_listing_disk_cache(&path)
        .map(|cache| cache.entries)
        .unwrap_or_default();
    entries.retain(|_, existing| now_unix.saturating_sub(existing.listed_at) < max_age_secs);
    // Keep newer concurrent writes intact if another window finished later.
    let keep_existing = entries
        .get(&key)
        .is_some_and(|existing| existing.listed_at > entry.listed_at);
    if !keep_existing {
        entries.insert(key, entry);
    }
    let evict_oldest = |map: &mut BTreeMap<String, CachedSidebarListing>| -> bool {
        let Some(oldest) = map
            .iter()
            .min_by_key(|(_, item)| item.listed_at)
            .map(|(k, _)| k.clone())
        else {
            return false;
        };
        map.remove(&oldest);
        true
    };
    while entries.len() > MAX_LISTING_ENTRIES {
        if !evict_oldest(&mut entries) {
            break;
        }
    }
    let payload = loop {
        let bytes = serde_json::to_vec(&ListingDiskCache {
            version: FORMAT_VERSION,
            entries: entries.clone(),
        })
        .map_err(io::Error::other)?;
        if bytes.len() as u64 <= MAX_LISTING_CACHE_BYTES || entries.len() <= 1 {
            break bytes;
        }
        if !evict_oldest(&mut entries) {
            break bytes;
        }
    };
    if payload.len() as u64 > MAX_LISTING_CACHE_BYTES {
        return Ok(());
    }
    let mut temp = tempfile::Builder::new()
        .prefix(".sidebar-listings.")
        .tempfile_in(root)?;
    temp.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    temp.write_all(&payload)?;
    temp.flush()?;
    temp.persist(&path).map_err(|error| error.error)?;
    Ok(())
}

fn hash_repo(hasher: &mut Sha256, repository: &GitHubRepoKey) {
    update_bytes(hasher, repository.host.as_bytes());
    update_opt_str(hasher, repository.port.map(|p| p.to_string()).as_deref());
    update_bytes(hasher, repository.owner.as_bytes());
    update_bytes(hasher, repository.name.as_bytes());
}

fn finish_hex(hasher: Sha256) -> String {
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Computes an opaque SHA-256 key over credential fingerprint, target
/// repository, head repository, branch name, and head commit OID so `cagentsd`
/// and every `cagents-ui` window share checked-out branch PR resolutions.
pub(super) fn branch_head_fingerprint(
    credential: &str,
    repository: &GitHubRepoKey,
    head_repository: &GitHubRepoKey,
    branch: &str,
    head_oid: &str,
) -> String {
    let mut hasher = Sha256::new();
    update_bytes(&mut hasher, b"cagents-branch-head-v1");
    update_bytes(&mut hasher, credential.as_bytes());
    hash_repo(&mut hasher, repository);
    hash_repo(&mut hasher, head_repository);
    update_bytes(&mut hasher, branch.as_bytes());
    update_bytes(&mut hasher, head_oid.as_bytes());
    finish_hex(hasher)
}

fn read_branch_heads_cache(path: &Path) -> Option<BranchHeadsDiskCache> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_BRANCH_HEAD_CACHE_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_BRANCH_HEAD_CACHE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_BRANCH_HEAD_CACHE_BYTES {
        return None;
    }
    let cache = serde_json::from_slice::<BranchHeadsDiskCache>(&bytes).ok()?;
    (cache.version == FORMAT_VERSION).then_some(cache)
}

/// Looks up a batch of shared branch-head PR resolutions in one shared-locked
/// read, returning `Some(CachedBranchHead)` for each fresh hit.
pub(super) fn lookup_branch_heads(
    root: &Path,
    keys: &[String],
    now_unix: u64,
) -> Vec<Option<CachedBranchHead>> {
    let path = root.join(BRANCH_HEADS_CACHE_FILE);
    if keys.is_empty() || !path.exists() {
        return vec![None; keys.len()];
    }
    let Ok(_lock) = CacheLock::acquire(root, BRANCH_HEADS_LOCK_FILE, libc::LOCK_SH) else {
        return vec![None; keys.len()];
    };
    let Some(cache) = read_branch_heads_cache(&path) else {
        return vec![None; keys.len()];
    };
    keys.iter()
        .map(|key| {
            cache
                .entries
                .get(key)
                .filter(|entry| entry.expires_at > now_unix)
                .cloned()
        })
        .collect()
}

/// Persists a batch of resolved branch-head PR entries into `root`, keeping
/// newer concurrent writes intact and bounding cache size.
pub(super) fn record_branch_heads(
    root: &Path,
    updates: Vec<(String, CachedBranchHead)>,
    now_unix: u64,
) -> io::Result<()> {
    if updates.is_empty() {
        return Ok(());
    }
    let _lock = CacheLock::acquire(root, BRANCH_HEADS_LOCK_FILE, libc::LOCK_EX)?;
    let path = root.join(BRANCH_HEADS_CACHE_FILE);
    let mut entries = read_branch_heads_cache(&path)
        .map(|cache| cache.entries)
        .unwrap_or_default();
    entries.retain(|_, existing| existing.expires_at > now_unix);
    for (key, entry) in updates {
        let keep_existing = entries
            .get(&key)
            .is_some_and(|existing| existing.recorded_at > entry.recorded_at);
        if !keep_existing {
            entries.insert(key, entry);
        }
    }
    let evict_oldest = |map: &mut BTreeMap<String, CachedBranchHead>| -> bool {
        let Some(oldest) = map
            .iter()
            .min_by_key(|(_, item)| (item.recorded_at, item.expires_at))
            .map(|(k, _)| k.clone())
        else {
            return false;
        };
        map.remove(&oldest);
        true
    };
    while entries.len() > MAX_BRANCH_HEAD_ENTRIES {
        if !evict_oldest(&mut entries) {
            break;
        }
    }
    let payload = loop {
        let bytes = serde_json::to_vec(&BranchHeadsDiskCache {
            version: FORMAT_VERSION,
            entries: entries.clone(),
        })
        .map_err(io::Error::other)?;
        if bytes.len() as u64 <= MAX_BRANCH_HEAD_CACHE_BYTES || entries.len() <= 1 {
            break bytes;
        }
        if !evict_oldest(&mut entries) {
            break bytes;
        }
    };
    if payload.len() as u64 > MAX_BRANCH_HEAD_CACHE_BYTES {
        return Ok(());
    }
    let mut temp = tempfile::Builder::new()
        .prefix(".branch-heads.")
        .tempfile_in(root)?;
    temp.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    temp.write_all(&payload)?;
    temp.flush()?;
    temp.persist(&path).map_err(|error| error.error)?;
    Ok(())
}

fn write_atomic_private(root: &Path, prefix: &str, path: &Path, payload: &[u8]) -> io::Result<()> {
    let mut temp = tempfile::Builder::new().prefix(prefix).tempfile_in(root)?;
    temp.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    temp.write_all(payload)?;
    temp.flush()?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

/// Computes an opaque SHA-256 identity key for `(repository, number)` used to
/// invalidate cached check runs for a pull request without writing cleartext
/// repository names to disk.
pub(super) fn pull_request_identity_fingerprint(repository: &GitHubRepoKey, number: u64) -> String {
    let mut hasher = Sha256::new();
    update_bytes(&mut hasher, b"cagents-pr-identity-v1");
    hash_repo(&mut hasher, repository);
    update_bytes(&mut hasher, &number.to_le_bytes());
    finish_hex(hasher)
}

/// Computes an opaque SHA-256 key over credential fingerprint, pull request
/// identity, `updatedAt`, and `headRefOid` so `cagentsd`, `cagents-ui`,
/// `ceditor`, and `cagents-cli` share PR check results across processes.
pub(super) fn checks_fingerprint(
    credential: &str,
    pull_request: &PullRequestKey,
    updated_at: &str,
    head_oid: &str,
) -> String {
    let mut hasher = Sha256::new();
    update_bytes(&mut hasher, b"cagents-pr-checks-v1");
    update_bytes(&mut hasher, credential.as_bytes());
    hash_repo(&mut hasher, &pull_request.repository);
    update_bytes(&mut hasher, &pull_request.number.to_le_bytes());
    update_bytes(&mut hasher, updated_at.as_bytes());
    update_bytes(&mut hasher, head_oid.as_bytes());
    finish_hex(hasher)
}

fn read_checks_cache(path: &Path) -> Option<ChecksDiskCache> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_CHECKS_CACHE_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_CHECKS_CACHE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_CHECKS_CACHE_BYTES {
        return None;
    }
    let cache = serde_json::from_slice::<ChecksDiskCache>(&bytes).ok()?;
    (cache.version == FORMAT_VERSION).then_some(cache)
}

/// Looks up a shared PR check-run entry written by another process if still
/// fresh at `now_unix`.
pub(super) fn lookup_checks(root: &Path, key: &str, now_unix: u64) -> Option<CachedPrChecks> {
    let path = root.join(CHECKS_CACHE_FILE);
    if !path.exists() {
        return None;
    }
    let _lock = CacheLock::acquire(root, CHECKS_LOCK_FILE, libc::LOCK_SH).ok()?;
    let cache = read_checks_cache(&path)?;
    cache
        .entries
        .get(key)
        .filter(|entry| entry.expires_at > now_unix)
        .cloned()
}

/// Persists a PR check-run entry into `root`, pruning expired entries and
/// keeping newer concurrent writes intact.
pub(super) fn record_checks(
    root: &Path,
    key: String,
    entry: CachedPrChecks,
    now_unix: u64,
) -> io::Result<()> {
    let _lock = CacheLock::acquire(root, CHECKS_LOCK_FILE, libc::LOCK_EX)?;
    let path = root.join(CHECKS_CACHE_FILE);
    let mut entries = read_checks_cache(&path)
        .map(|cache| cache.entries)
        .unwrap_or_default();
    entries.retain(|_, existing| existing.expires_at > now_unix);
    let keep_existing = entries
        .get(&key)
        .is_some_and(|existing| existing.recorded_at > entry.recorded_at);
    if !keep_existing {
        entries.insert(key, entry);
    }
    let evict_oldest = |map: &mut BTreeMap<String, CachedPrChecks>| -> bool {
        let Some(oldest) = map
            .iter()
            .min_by_key(|(_, item)| (item.recorded_at, item.expires_at))
            .map(|(k, _)| k.clone())
        else {
            return false;
        };
        map.remove(&oldest);
        true
    };
    while entries.len() > MAX_CHECKS_ENTRIES {
        if !evict_oldest(&mut entries) {
            break;
        }
    }
    let payload = loop {
        let bytes = serde_json::to_vec(&ChecksDiskCache {
            version: FORMAT_VERSION,
            entries: entries.clone(),
        })
        .map_err(io::Error::other)?;
        if bytes.len() as u64 <= MAX_CHECKS_CACHE_BYTES || entries.len() <= 1 {
            break bytes;
        }
        if !evict_oldest(&mut entries) {
            break bytes;
        }
    };
    if payload.len() as u64 > MAX_CHECKS_CACHE_BYTES {
        return Ok(());
    }
    write_atomic_private(root, ".pr-checks.", &path, &payload)
}

/// Evicts every shared check-run cache entry belonging to `(repository, number)`
/// (plus any expired or legacy untagged entries) so manual refreshes and retries
/// across processes observe fresh CI status immediately.
pub(super) fn invalidate_checks(
    root: &Path,
    repository: &GitHubRepoKey,
    number: u64,
    now_unix: u64,
) -> io::Result<()> {
    let path = root.join(CHECKS_CACHE_FILE);
    if !path.exists() {
        return Ok(());
    }
    let _lock = CacheLock::acquire(root, CHECKS_LOCK_FILE, libc::LOCK_EX)?;
    let Some(mut cache) = read_checks_cache(&path) else {
        return Ok(());
    };
    let target = pull_request_identity_fingerprint(repository, number);
    let before = cache.entries.len();
    cache.entries.retain(|_, entry| {
        entry.expires_at > now_unix
            && entry
                .pull_request_key
                .as_deref()
                .is_some_and(|key| key != target)
    });
    if cache.entries.len() == before {
        return Ok(());
    }
    let payload = serde_json::to_vec(&cache).map_err(io::Error::other)?;
    if payload.len() as u64 > MAX_CHECKS_CACHE_BYTES {
        return Ok(());
    }
    write_atomic_private(root, ".pr-checks.", &path, &payload)
}

/// Computes an opaque SHA-256 key over credential fingerprint, repository
/// identity, and item number so `cagentsd`, `cagents-ui`, `ceditor`, and
/// `cagents-cli` share `#N` PR/issue lookups across processes.
pub(super) fn numbered_fingerprint(
    credential: &str,
    repository: &GitHubRepoKey,
    number: u64,
) -> String {
    let mut hasher = Sha256::new();
    update_bytes(&mut hasher, b"cagents-numbered-item-v1");
    update_bytes(&mut hasher, credential.as_bytes());
    hash_repo(&mut hasher, repository);
    update_bytes(&mut hasher, &number.to_le_bytes());
    finish_hex(hasher)
}

fn read_numbered_cache(path: &Path) -> Option<NumberedDiskCache> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_NUMBERED_CACHE_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_NUMBERED_CACHE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_NUMBERED_CACHE_BYTES {
        return None;
    }
    let cache = serde_json::from_slice::<NumberedDiskCache>(&bytes).ok()?;
    (cache.version == FORMAT_VERSION).then_some(cache)
}

/// Looks up a batch of numbered PR/issue entries under a single shared lock.
pub(super) fn lookup_numbered_batch(
    root: &Path,
    keys: &[String],
    now_unix: u64,
) -> Vec<Option<CachedNumbered>> {
    if keys.is_empty() {
        return Vec::new();
    }
    let path = root.join(NUMBERED_CACHE_FILE);
    if !path.exists() {
        return vec![None; keys.len()];
    }
    let Ok(_lock) = CacheLock::acquire(root, NUMBERED_LOCK_FILE, libc::LOCK_SH) else {
        return vec![None; keys.len()];
    };
    let Some(cache) = read_numbered_cache(&path) else {
        return vec![None; keys.len()];
    };
    keys.iter()
        .map(|key| {
            cache
                .entries
                .get(key)
                .filter(|entry| entry.expires_at > now_unix)
                .cloned()
        })
        .collect()
}

/// Persists a batch of numbered PR/issue entries into `root`, pruning expired
/// entries and keeping newer concurrent writes intact.
pub(super) fn record_numbered_batch(
    root: &Path,
    updates: Vec<(String, CachedNumbered)>,
    now_unix: u64,
) -> io::Result<()> {
    if updates.is_empty() {
        return Ok(());
    }
    let _lock = CacheLock::acquire(root, NUMBERED_LOCK_FILE, libc::LOCK_EX)?;
    let path = root.join(NUMBERED_CACHE_FILE);
    let mut entries = read_numbered_cache(&path)
        .map(|cache| cache.entries)
        .unwrap_or_default();
    entries.retain(|_, existing| existing.expires_at > now_unix);
    for (key, entry) in updates {
        let keep_existing = entries
            .get(&key)
            .is_some_and(|existing| existing.recorded_at > entry.recorded_at);
        if !keep_existing {
            entries.insert(key, entry);
        }
    }
    let evict_oldest = |map: &mut BTreeMap<String, CachedNumbered>| -> bool {
        let Some(oldest) = map
            .iter()
            .min_by_key(|(_, item)| (item.recorded_at, item.expires_at))
            .map(|(k, _)| k.clone())
        else {
            return false;
        };
        map.remove(&oldest);
        true
    };
    while entries.len() > MAX_NUMBERED_ENTRIES {
        if !evict_oldest(&mut entries) {
            break;
        }
    }
    let payload = loop {
        let bytes = serde_json::to_vec(&NumberedDiskCache {
            version: FORMAT_VERSION,
            entries: entries.clone(),
        })
        .map_err(io::Error::other)?;
        if bytes.len() as u64 <= MAX_NUMBERED_CACHE_BYTES || entries.len() <= 1 {
            break bytes;
        }
        if !evict_oldest(&mut entries) {
            break bytes;
        }
    };
    if payload.len() as u64 > MAX_NUMBERED_CACHE_BYTES {
        return Ok(());
    }
    let mut temp = tempfile::Builder::new()
        .prefix(".numbered-items.")
        .tempfile_in(root)?;
    temp.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    temp.write_all(&payload)?;
    temp.flush()?;
    temp.persist(&path).map_err(|error| error.error)?;
    Ok(())
}

/// Computes a lightweight stat stamp over standard SSH config locations so
/// repeated `ssh -G` host checks can be skipped while SSH config is unchanged.
pub(super) fn ssh_config_stamp() -> Vec<(PathBuf, Option<(u64, u64, i64, i64)>)> {
    let mut paths = vec![PathBuf::from("/etc/ssh/ssh_config")];
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        let ssh = PathBuf::from(home).join(".ssh");
        paths.push(ssh.join("config"));
        paths.push(ssh.join("config.d"));
    }
    paths
        .into_iter()
        .map(|path| {
            let stamp = std::fs::metadata(&path).ok().map(|meta| {
                use std::os::unix::fs::MetadataExt;
                (meta.ino(), meta.len(), meta.mtime(), meta.mtime_nsec())
            });
            (path, stamp)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_repo_resolution_cache_round_trips_and_expires() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("gh-cache");
        let key = GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap();
        let fp = fingerprint(
            Path::new("/work/repo"),
            false,
            &[],
            &BTreeMap::new(),
            Path::new("gh"),
            "cred-a",
            None,
            None,
        );
        record(&root, fp.clone(), &key, 100, 3_700).unwrap();
        assert_eq!(
            std::fs::metadata(root.join(CACHE_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(lookup(&root, &fp, 500), Some((key.clone(), 3_700)));
        assert_eq!(lookup(&root, &fp, 3_700), None);
    }

    #[test]
    fn shared_repo_resolution_cache_merges_concurrent_entries_and_bounds_size() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("gh-cache");
        let a = GitHubRepoKey::new("github.com", None, "owner", "a").unwrap();
        let b = GitHubRepoKey::new("github.com", None, "owner", "b").unwrap();
        record(&root, "fp-a".into(), &a, 100, 1_000).unwrap();
        record(&root, "fp-b".into(), &b, 100, 2_000).unwrap();
        assert_eq!(lookup(&root, "fp-a", 150), Some((a, 1_000)));
        assert_eq!(lookup(&root, "fp-b", 150), Some((b, 2_000)));
    }

    #[test]
    fn shared_sidebar_listing_cache_round_trips_expires_and_keeps_newer_writes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("gh-cache");
        let repo = GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap();
        let fp = listing_fingerprint("cred-a", &repo);
        let newer = CachedSidebarListing {
            listed_at: 200,
            etag: Some("W/\"2\"".into()),
            settling: false,
            listed: SidebarListing {
                pull_requests: Vec::new(),
                read: None,
            },
        };
        let stale = CachedSidebarListing {
            listed_at: 150,
            etag: Some("W/\"1\"".into()),
            settling: false,
            listed: SidebarListing {
                pull_requests: Vec::new(),
                read: None,
            },
        };
        record_listing(&root, fp.clone(), newer, 200, 3_600).unwrap();
        record_listing(&root, fp.clone(), stale, 210, 3_600).unwrap();
        assert_eq!(
            std::fs::metadata(root.join(LISTING_CACHE_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let loaded = lookup_listing(&root, &fp, 300, 3_600).unwrap();
        assert_eq!(loaded.etag.as_deref(), Some("W/\"2\""));
        assert_eq!(loaded.listed_at, 200);
        // Expired once max_age_secs elapses.
        assert!(lookup_listing(&root, &fp, 3_800, 3_600).is_none());
    }

    #[test]
    fn shared_branch_head_and_checks_caches_round_trip_and_expire() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("gh-cache");
        let repo = GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap();
        let bh_key = branch_head_fingerprint("cred-a", &repo, &repo, "feat/x", "abc123");
        record_branch_heads(
            &root,
            vec![(
                bh_key.clone(),
                CachedBranchHead {
                    recorded_at: 100,
                    expires_at: 400,
                    pull_request: None,
                },
            )],
            100,
        )
        .unwrap();
        assert_eq!(
            std::fs::metadata(root.join(BRANCH_HEADS_CACHE_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let hits = lookup_branch_heads(&root, std::slice::from_ref(&bh_key), 200);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].as_ref().unwrap().recorded_at, 100);
        assert!(lookup_branch_heads(&root, &[bh_key], 400)[0].is_none());

        let pr_key = PullRequestKey {
            repository: repo.clone(),
            number: 42,
        };
        let ck_key = checks_fingerprint("cred-a", &pr_key, "2026-12-18T00:00:00Z", "abc123");
        record_checks(
            &root,
            ck_key.clone(),
            CachedPrChecks {
                recorded_at: 100,
                expires_at: 130,
                pull_request_key: Some(pull_request_identity_fingerprint(&repo, 42)),
                checks: Vec::new(),
            },
            100,
        )
        .unwrap();
        assert_eq!(
            std::fs::metadata(root.join(CHECKS_CACHE_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert!(lookup_checks(&root, &ck_key, 120).is_some());
        assert!(lookup_checks(&root, &ck_key, 130).is_none());

        // Cross-process invalidation evicts matching PR entries without disturbing other PRs.
        let other_pr = PullRequestKey {
            repository: repo.clone(),
            number: 99,
        };
        let other_ck = checks_fingerprint("cred-a", &other_pr, "2026-12-18T00:00:00Z", "def456");
        record_checks(
            &root,
            ck_key.clone(),
            CachedPrChecks {
                recorded_at: 200,
                expires_at: 500,
                pull_request_key: Some(pull_request_identity_fingerprint(&repo, 42)),
                checks: Vec::new(),
            },
            200,
        )
        .unwrap();
        record_checks(
            &root,
            other_ck.clone(),
            CachedPrChecks {
                recorded_at: 200,
                expires_at: 500,
                pull_request_key: Some(pull_request_identity_fingerprint(&repo, 99)),
                checks: Vec::new(),
            },
            200,
        )
        .unwrap();
        invalidate_checks(&root, &repo, 42, 210).unwrap();
        assert!(lookup_checks(&root, &ck_key, 210).is_none());
        assert!(lookup_checks(&root, &other_ck, 210).is_some());
    }
}

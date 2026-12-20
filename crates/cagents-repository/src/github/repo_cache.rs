//! Cross-process disk caches for GitHub forge reads (`gh repo view`, sidebar
//! listings, branch-head resolutions, PR checks, and numbered PR/issue lookups).
//!
//! Shared across `cagentsd`, `cagents-ui`, `ceditor`, and `cagents-cli` via
//! `polling::shared_root()` so multiple processes polling the same checkouts
//! do not repeat identical GraphQL/REST queries.
use super::{
    GitHubRepoKey, PullRequest, PullRequestCheck, PullRequestKey, SidebarListing, numbered::Issue,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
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

const FORMAT_VERSION: u32 = 1;

struct CacheSpec {
    cache_file: &'static str,
    lock_file: &'static str,
    temp_prefix: &'static str,
    max_entries: usize,
    max_bytes: u64,
}

const REPO_RESOLUTIONS: CacheSpec = CacheSpec {
    cache_file: "repo-resolutions.json",
    lock_file: "repo-resolutions.lock",
    temp_prefix: ".repo-resolutions.",
    max_entries: 256,
    max_bytes: 128 * 1024,
};

const SIDEBAR_LISTINGS: CacheSpec = CacheSpec {
    cache_file: "sidebar-listings.json",
    lock_file: "sidebar-listings.lock",
    temp_prefix: ".sidebar-listings.",
    max_entries: 64,
    max_bytes: 2 * 1024 * 1024,
};

const BRANCH_HEADS: CacheSpec = CacheSpec {
    cache_file: "branch-heads.json",
    lock_file: "branch-heads.lock",
    temp_prefix: ".branch-heads.",
    max_entries: 512,
    max_bytes: 2 * 1024 * 1024,
};

const PR_CHECKS: CacheSpec = CacheSpec {
    cache_file: "pr-checks.json",
    lock_file: "pr-checks.lock",
    temp_prefix: ".pr-checks.",
    max_entries: 256,
    max_bytes: 1024 * 1024,
};

const NUMBERED_ITEMS: CacheSpec = CacheSpec {
    cache_file: "numbered-items.json",
    lock_file: "numbered-items.lock",
    temp_prefix: ".numbered-items.",
    max_entries: 1024,
    max_bytes: 2 * 1024 * 1024,
};

#[derive(Serialize, Deserialize)]
struct VersionedDiskCache<T> {
    version: u32,
    entries: BTreeMap<String, T>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct CachedBranchHead {
    pub(super) recorded_at: u64,
    pub(super) expires_at: u64,
    pub(super) pull_request: Option<PullRequest>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct CachedPrChecks {
    pub(super) recorded_at: u64,
    pub(super) expires_at: u64,
    #[serde(default)]
    pub(super) pull_request_key: Option<String>,
    pub(super) checks: Vec<PullRequestCheck>,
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

fn read_versioned_cache<T: DeserializeOwned>(
    path: &Path,
    max_bytes: u64,
) -> Option<VersionedDiskCache<T>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > max_bytes {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > max_bytes {
        return None;
    }
    let cache = serde_json::from_slice::<VersionedDiskCache<T>>(&bytes).ok()?;
    (cache.version == FORMAT_VERSION).then_some(cache)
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

fn lookup_entry<T: Clone + DeserializeOwned>(
    root: &Path,
    spec: &CacheSpec,
    key: &str,
    is_fresh: impl Fn(&T) -> bool,
) -> Option<T> {
    let path = root.join(spec.cache_file);
    if !path.exists() {
        return None;
    }
    let _lock = CacheLock::acquire(root, spec.lock_file, libc::LOCK_SH).ok()?;
    let cache = read_versioned_cache::<T>(&path, spec.max_bytes)?;
    cache
        .entries
        .get(key)
        .filter(|entry| is_fresh(entry))
        .cloned()
}

fn lookup_batch<T: Clone + DeserializeOwned>(
    root: &Path,
    spec: &CacheSpec,
    keys: &[String],
    is_fresh: impl Fn(&T) -> bool,
) -> Vec<Option<T>> {
    if keys.is_empty() {
        return Vec::new();
    }
    let path = root.join(spec.cache_file);
    if !path.exists() {
        return vec![None; keys.len()];
    }
    let Ok(_lock) = CacheLock::acquire(root, spec.lock_file, libc::LOCK_SH) else {
        return vec![None; keys.len()];
    };
    let Some(cache) = read_versioned_cache::<T>(&path, spec.max_bytes) else {
        return vec![None; keys.len()];
    };
    keys.iter()
        .map(|key| {
            cache
                .entries
                .get(key)
                .filter(|entry| is_fresh(entry))
                .cloned()
        })
        .collect()
}

fn update_bounded_cache<T, K>(
    root: &Path,
    spec: &CacheSpec,
    updates: Vec<(String, T)>,
    is_fresh: impl Fn(&T) -> bool,
    keep_existing: impl Fn(&T, &T) -> bool,
    eviction_key: impl Fn(&T) -> K,
) -> io::Result<()>
where
    T: Clone + Serialize + DeserializeOwned,
    K: Ord,
{
    if updates.is_empty() {
        return Ok(());
    }
    let _lock = CacheLock::acquire(root, spec.lock_file, libc::LOCK_EX)?;
    let path = root.join(spec.cache_file);
    let mut entries = read_versioned_cache::<T>(&path, spec.max_bytes)
        .map(|cache| cache.entries)
        .unwrap_or_default();
    entries.retain(|_, existing| is_fresh(existing));
    for (key, entry) in updates {
        let keep = entries
            .get(&key)
            .is_some_and(|existing| keep_existing(existing, &entry));
        if !keep {
            entries.insert(key, entry);
        }
    }
    let evict_oldest = |map: &mut BTreeMap<String, T>| -> bool {
        let Some(oldest) = map
            .iter()
            .min_by_key(|(_, item)| eviction_key(item))
            .map(|(k, _)| k.clone())
        else {
            return false;
        };
        map.remove(&oldest);
        true
    };
    while entries.len() > spec.max_entries {
        if !evict_oldest(&mut entries) {
            break;
        }
    }
    let payload = loop {
        let bytes = serde_json::to_vec(&VersionedDiskCache {
            version: FORMAT_VERSION,
            entries: entries.clone(),
        })
        .map_err(io::Error::other)?;
        if bytes.len() as u64 <= spec.max_bytes || entries.len() <= 1 {
            break bytes;
        }
        if !evict_oldest(&mut entries) {
            break bytes;
        }
    };
    if payload.len() as u64 > spec.max_bytes {
        return Ok(());
    }
    write_atomic_private(root, spec.temp_prefix, &path, &payload)
}

fn prune_cache<T: Serialize + DeserializeOwned>(
    root: &Path,
    spec: &CacheSpec,
    retain: impl Fn(&T) -> bool,
) -> io::Result<()> {
    let path = root.join(spec.cache_file);
    if !path.exists() {
        return Ok(());
    }
    let _lock = CacheLock::acquire(root, spec.lock_file, libc::LOCK_EX)?;
    let Some(mut cache) = read_versioned_cache::<T>(&path, spec.max_bytes) else {
        return Ok(());
    };
    let before = cache.entries.len();
    cache.entries.retain(|_, entry| retain(entry));
    if cache.entries.len() == before {
        return Ok(());
    }
    let payload = serde_json::to_vec(&cache).map_err(io::Error::other)?;
    if payload.len() as u64 > spec.max_bytes {
        return Ok(());
    }
    write_atomic_private(root, spec.temp_prefix, &path, &payload)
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
    finish_hex(hasher)
}

/// Looks up a fresh cached repository resolution in `root`.
pub(super) fn lookup(root: &Path, key: &str, now_unix: u64) -> Option<(GitHubRepoKey, u64)> {
    lookup_entry::<CachedResolution>(root, &REPO_RESOLUTIONS, key, |entry| {
        entry.expires_at > now_unix
    })
    .map(|entry| (entry.key, entry.expires_at))
}

/// Persists a fresh repository resolution into `root`, pruning expired entries
/// and keeping the cache bounded to [`REPO_RESOLUTIONS`].
pub(super) fn record(
    root: &Path,
    key: String,
    repository: &GitHubRepoKey,
    now_unix: u64,
    expires_at: u64,
) -> io::Result<()> {
    update_bounded_cache(
        root,
        &REPO_RESOLUTIONS,
        vec![(
            key,
            CachedResolution {
                key: repository.clone(),
                expires_at,
            },
        )],
        |entry| entry.expires_at > now_unix,
        |_, _| false,
        |entry| entry.expires_at,
    )
}

/// Computes an opaque SHA-256 key over credential fingerprint and repository
/// identity for sharing sidebar ETag + PR listings across windows.
pub(super) fn listing_fingerprint(credential: &str, repository: &GitHubRepoKey) -> String {
    let mut hasher = Sha256::new();
    update_bytes(&mut hasher, b"cagents-sidebar-listing-v1");
    update_bytes(&mut hasher, credential.as_bytes());
    hash_repo(&mut hasher, repository);
    finish_hex(hasher)
}

/// Looks up a shared sidebar ETag + listing written by another window or
/// earlier run, if younger than `max_age_secs`.
pub(super) fn lookup_listing(
    root: &Path,
    key: &str,
    now_unix: u64,
    max_age_secs: u64,
) -> Option<CachedSidebarListing> {
    lookup_entry(
        root,
        &SIDEBAR_LISTINGS,
        key,
        |entry: &CachedSidebarListing| now_unix.saturating_sub(entry.listed_at) < max_age_secs,
    )
}

/// Persists a sidebar ETag + listing into `root`, pruning stale entries and
/// keeping the shared cache bounded.
pub(super) fn record_listing(
    root: &Path,
    key: String,
    entry: CachedSidebarListing,
    now_unix: u64,
    max_age_secs: u64,
) -> io::Result<()> {
    update_bounded_cache(
        root,
        &SIDEBAR_LISTINGS,
        vec![(key, entry)],
        |existing| now_unix.saturating_sub(existing.listed_at) < max_age_secs,
        |existing, incoming| existing.listed_at > incoming.listed_at,
        |item| item.listed_at,
    )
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

/// Looks up a batch of shared branch-head PR resolutions in one shared-locked
/// read, returning `Some(CachedBranchHead)` for each fresh hit.
pub(super) fn lookup_branch_heads(
    root: &Path,
    keys: &[String],
    now_unix: u64,
) -> Vec<Option<CachedBranchHead>> {
    lookup_batch(root, &BRANCH_HEADS, keys, |entry: &CachedBranchHead| {
        entry.expires_at > now_unix
    })
}

/// Whether `existing` carries check-rollup detail for the exact same pull
/// request revision that a sparse `incoming` listing omitted.
fn keeps_richer_pull_request(existing: &PullRequest, incoming: &PullRequest) -> bool {
    existing.number == incoming.number
        && existing.state == incoming.state
        && existing.updated_at == incoming.updated_at
        && existing.head_ref_oid == incoming.head_ref_oid
        && existing.status_check_rollup.is_some()
        && incoming.status_check_rollup.is_none()
        && (existing.changed_files.is_some() || incoming.changed_files.is_none())
}

/// Persists a batch of resolved branch-head PR entries into `root`, keeping
/// newer concurrent writes (and fresh check-rollup detail for the same PR
/// revision) intact and bounding cache size.
pub(super) fn record_branch_heads(
    root: &Path,
    updates: Vec<(String, CachedBranchHead)>,
    now_unix: u64,
) -> io::Result<()> {
    update_bounded_cache(
        root,
        &BRANCH_HEADS,
        updates,
        |existing| existing.expires_at > now_unix,
        |existing, incoming| {
            existing.recorded_at > incoming.recorded_at
                || matches!(
                    (&existing.pull_request, &incoming.pull_request),
                    (Some(existing_pr), Some(incoming_pr))
                        if keeps_richer_pull_request(existing_pr, incoming_pr)
                )
        },
        |item| (item.recorded_at, item.expires_at),
    )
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

/// Looks up a shared PR check-run entry written by another process if still
/// fresh at `now_unix`.
pub(super) fn lookup_checks(root: &Path, key: &str, now_unix: u64) -> Option<CachedPrChecks> {
    lookup_entry(root, &PR_CHECKS, key, |entry: &CachedPrChecks| {
        entry.expires_at > now_unix
    })
}

/// Persists a PR check-run entry into `root`, pruning expired entries and
/// keeping newer concurrent writes intact.
pub(super) fn record_checks(
    root: &Path,
    key: String,
    entry: CachedPrChecks,
    now_unix: u64,
) -> io::Result<()> {
    update_bounded_cache(
        root,
        &PR_CHECKS,
        vec![(key, entry)],
        |existing| existing.expires_at > now_unix,
        |existing, incoming| existing.recorded_at > incoming.recorded_at,
        |item| (item.recorded_at, item.expires_at),
    )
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
    let target = pull_request_identity_fingerprint(repository, number);
    prune_cache::<CachedPrChecks>(root, &PR_CHECKS, |entry| {
        entry.expires_at > now_unix
            && entry
                .pull_request_key
                .as_deref()
                .is_some_and(|key| key != target)
    })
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

/// Looks up a batch of numbered PR/issue entries under a single shared lock.
pub(super) fn lookup_numbered_batch(
    root: &Path,
    keys: &[String],
    now_unix: u64,
) -> Vec<Option<CachedNumbered>> {
    lookup_batch(root, &NUMBERED_ITEMS, keys, |entry: &CachedNumbered| {
        entry.expires_at > now_unix
    })
}

/// Persists a batch of numbered PR/issue entries into `root`, pruning expired
/// entries and keeping newer concurrent writes (and fresh check-rollup detail
/// for the same PR revision) intact.
pub(super) fn record_numbered_batch(
    root: &Path,
    updates: Vec<(String, CachedNumbered)>,
    now_unix: u64,
) -> io::Result<()> {
    update_bounded_cache(
        root,
        &NUMBERED_ITEMS,
        updates,
        |existing| existing.expires_at > now_unix,
        |existing, incoming| {
            existing.recorded_at > incoming.recorded_at
                || matches!(
                    (&existing.value, &incoming.value),
                    (
                        CachedNumberedValue::PullRequest(existing_pr),
                        CachedNumberedValue::PullRequest(incoming_pr),
                    ) if keeps_richer_pull_request(existing_pr, incoming_pr)
                )
        },
        |item| (item.recorded_at, item.expires_at),
    )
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
            std::fs::metadata(root.join(REPO_RESOLUTIONS.cache_file))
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
            std::fs::metadata(root.join(SIDEBAR_LISTINGS.cache_file))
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
            std::fs::metadata(root.join(BRANCH_HEADS.cache_file))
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
            std::fs::metadata(root.join(PR_CHECKS.cache_file))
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

    #[test]
    fn bounded_cache_evicts_oldest_entries_when_byte_budget_is_exceeded() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("gh-cache");
        let spec = CacheSpec {
            cache_file: "tiny.json",
            lock_file: "tiny.lock",
            temp_prefix: ".tiny.",
            max_entries: 16,
            max_bytes: 160,
        };
        update_bounded_cache(
            &root,
            &spec,
            vec![
                ("oldest".into(), (10u64, "a".repeat(32))),
                ("middle".into(), (20u64, "b".repeat(32))),
                ("newest".into(), (30u64, "c".repeat(32))),
            ],
            |_| true,
            |existing, incoming| existing.0 > incoming.0,
            |entry| entry.0,
        )
        .unwrap();
        assert!(lookup_entry::<(u64, String)>(&root, &spec, "oldest", |_| true).is_none());
        assert_eq!(
            lookup_entry::<(u64, String)>(&root, &spec, "newest", |_| true).map(|entry| entry.0),
            Some(30)
        );
    }

    #[test]
    fn sparse_incoming_pr_does_not_clobber_fresh_detailed_cache_entries() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("gh-cache");
        let repo = GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap();
        let oid = "a".repeat(40);
        let detailed: PullRequest = serde_json::from_value(serde_json::json!({
            "number": 42,
            "title": "Detailed PR",
            "state": "OPEN",
            "isDraft": false,
            "headRefName": "feature",
            "headRefOid": oid,
            "baseRefName": "main",
            "updatedAt": "2026-12-01T00:00:00Z",
            "url": "https://github.com/owner/repo/pull/42",
            "statusCheckRollup": [{
                "__typename": "CheckRun",
                "name": "ci",
                "status": "COMPLETED",
                "conclusion": "SUCCESS"
            }]
        }))
        .unwrap();
        let mut sparse_same_rev = detailed.clone();
        sparse_same_rev.status_check_rollup = None;

        let mut sparse_newer_rev = sparse_same_rev.clone();
        sparse_newer_rev.updated_at = "2026-12-01T00:05:00Z".into();

        let bh_key = branch_head_fingerprint("cred", &repo, &repo, "feature", &oid);
        let num_key = numbered_fingerprint("cred", &repo, 42);

        record_branch_heads(
            &root,
            vec![(
                bh_key.clone(),
                CachedBranchHead {
                    recorded_at: 100,
                    expires_at: 400,
                    pull_request: Some(detailed.clone()),
                },
            )],
            100,
        )
        .unwrap();
        record_numbered_batch(
            &root,
            vec![(
                num_key.clone(),
                CachedNumbered {
                    recorded_at: 100,
                    expires_at: 400,
                    value: CachedNumberedValue::PullRequest(Box::new(detailed.clone())),
                },
            )],
            100,
        )
        .unwrap();

        // A later sparse read of the exact same revision must keep the detailed rollup.
        record_branch_heads(
            &root,
            vec![(
                bh_key.clone(),
                CachedBranchHead {
                    recorded_at: 110,
                    expires_at: 410,
                    pull_request: Some(sparse_same_rev.clone()),
                },
            )],
            110,
        )
        .unwrap();
        record_numbered_batch(
            &root,
            vec![(
                num_key.clone(),
                CachedNumbered {
                    recorded_at: 110,
                    expires_at: 410,
                    value: CachedNumberedValue::PullRequest(Box::new(sparse_same_rev)),
                },
            )],
            110,
        )
        .unwrap();

        let bh = lookup_branch_heads(&root, std::slice::from_ref(&bh_key), 120)
            .pop()
            .flatten()
            .and_then(|entry| entry.pull_request)
            .unwrap();
        assert!(bh.status_check_rollup.is_some());
        let num = lookup_numbered_batch(&root, std::slice::from_ref(&num_key), 120)
            .pop()
            .flatten()
            .unwrap();
        assert!(matches!(
            num.value,
            CachedNumberedValue::PullRequest(pr) if pr.status_check_rollup.is_some()
        ));

        // A newer PR revision replaces the older entry even when sparse.
        record_branch_heads(
            &root,
            vec![(
                bh_key.clone(),
                CachedBranchHead {
                    recorded_at: 130,
                    expires_at: 430,
                    pull_request: Some(sparse_newer_rev.clone()),
                },
            )],
            130,
        )
        .unwrap();
        let bh_updated = lookup_branch_heads(&root, std::slice::from_ref(&bh_key), 135)
            .pop()
            .flatten()
            .and_then(|entry| entry.pull_request)
            .unwrap();
        assert_eq!(bh_updated.updated_at, "2026-12-01T00:05:00Z");
        assert!(bh_updated.status_check_rollup.is_none());
    }
}

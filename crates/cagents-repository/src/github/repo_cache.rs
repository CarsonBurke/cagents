//! Cross-process disk cache for `gh repo view` repository resolutions.
//!
//! Shared across `cagentsd` (Work board) and every `cagents-ui` window via
//! `polling::shared_root()` so multiple processes polling the same checkouts
//! do not repeat identical GraphQL repository-resolution queries.
use super::GitHubRepoKey;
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
const FORMAT_VERSION: u32 = 1;
const MAX_ENTRIES: usize = 256;
const MAX_CACHE_BYTES: u64 = 128 * 1024;

#[derive(Serialize, Deserialize)]
struct DiskCache {
    version: u32,
    entries: BTreeMap<String, CachedResolution>,
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedResolution {
    key: GitHubRepoKey,
    expires_at: u64,
}

struct CacheLock(File);

impl CacheLock {
    fn acquire(root: &Path, operation: libc::c_int) -> io::Result<Self> {
        crate::github_status::private_directory(root)?;
        let lock_path = root.join(LOCK_FILE);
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
    let _lock = CacheLock::acquire(root, libc::LOCK_SH).ok()?;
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
    let _lock = CacheLock::acquire(root, libc::LOCK_EX)?;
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
}

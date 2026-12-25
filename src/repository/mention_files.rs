//! The files a conversation's composer suggests for an `@` mention: what
//! `git ls-files --cached --others --exclude-standard` lists in its checkout.
//!
//! A window on this computer runs that listing itself. A device window asks
//! the device for it, which answers with a [`MentionFilesRead`]; the reasons
//! a listing can't be had travel as values rather than error text, so the
//! window can tell a folder outside Git from one that is gone.

use super::*;
use sha2::Digest as _;

/// The arguments after `git -C CHECKOUT` that list a checkout's files.
pub const MENTION_FILES_ARGUMENTS: [&str; 5] = [
    "ls-files",
    "-z",
    "--cached",
    "--others",
    "--exclude-standard",
];

/// The most listing a device sends: its paths, as JSON, still fit in one
/// message between computers with room to spare.
pub const MAX_MENTION_FILES_BYTES: usize = 6 * 1024 * 1024;

/// SHA-256 of one listing's raw output. Equal digests let a device answer
/// [`MentionFilesRead::Unchanged`] instead of sending the paths again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MentionFilesDigest([u8; 32]);

impl MentionFilesDigest {
    pub fn of(listing: &[u8]) -> Self {
        Self(sha2::Sha256::digest(listing).into())
    }
}

/// Why a checkout's files can't be suggested.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MentionFilesUnavailable {
    /// The folder is not in a Git repository.
    NotRepository,
    /// The folder is gone, or Git can't enter it.
    CheckoutMissing,
    /// The listing is larger than the reader takes.
    TooLarge,
}

/// What one listing found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MentionFilesRead {
    /// The listing is byte for byte the one the caller's digest describes.
    Unchanged,
    Listed {
        /// Sorted, each once, leaving out paths that aren't UTF-8.
        paths: Vec<String>,
        digest: MentionFilesDigest,
    },
    Unavailable(MentionFilesUnavailable),
}

/// Why a listing that exited unsuccessfully failed, when Git said so in a
/// way that has a name. Git also uses exit 128 for errors such as unsafe
/// ownership and broken worktree metadata, and warnings, such as one about
/// the configuration, can precede the fatal line.
pub fn mention_files_failure(
    exit_code: Option<i32>,
    stderr: &[u8],
) -> Option<MentionFilesUnavailable> {
    let stderr = String::from_utf8_lossy(stderr);
    let fatal = stderr.lines().find(|line| line.starts_with("fatal: "))?;
    if exit_code == Some(128)
        && (fatal == "fatal: not a git repository (or any of the parent directories): .git"
            || fatal.starts_with("fatal: not a git repository (or any parent up to mount point "))
    {
        Some(MentionFilesUnavailable::NotRepository)
    } else if fatal.starts_with("fatal: cannot change to ") {
        Some(MentionFilesUnavailable::CheckoutMissing)
    } else {
        None
    }
}

/// The paths in one listing's NUL-separated output. Git can list a tracked
/// path once per index stage, and canonical order lets a file move from
/// untracked to tracked without changing an otherwise identical listing.
pub fn mention_paths(listing: &[u8]) -> Vec<String> {
    let mut paths: Vec<_> = listing
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .filter_map(|path| std::str::from_utf8(path).ok().map(str::to_owned))
        .collect();
    paths.sort_unstable();
    paths.dedup();
    paths
}

impl<E: ProcessExecutor> RepositoryService<E> {
    /// Lists `checkout`'s files for mention suggestions, answering
    /// [`MentionFilesRead::Unchanged`] when the listing hashes to `previous`,
    /// and [`MentionFilesUnavailable::TooLarge`] past `limit` bytes of it.
    pub fn mention_files(
        &self,
        checkout: &Path,
        previous: Option<MentionFilesDigest>,
        limit: usize,
        cancellation: &CancellationToken,
    ) -> Result<MentionFilesRead, RepositoryError> {
        let command = self
            .git_read_anywhere(checkout, MENTION_FILES_ARGUMENTS)
            .env("LC_ALL", "C")
            .output_limits(limit, DEFAULT_STDERR_LIMIT);
        let output = match self.run_checked(&command, cancellation) {
            Ok(output) => output,
            Err(failure) if failure.kind == ProcessFailureKind::OutputLimit => {
                return Ok(MentionFilesRead::Unavailable(
                    MentionFilesUnavailable::TooLarge,
                ));
            }
            Err(failure) => {
                return match (
                    failure.kind,
                    mention_files_failure(failure.exit_code, &failure.stderr),
                ) {
                    (ProcessFailureKind::Exit, Some(reason)) => {
                        Ok(MentionFilesRead::Unavailable(reason))
                    }
                    _ => Err(failure.into()),
                };
            }
        };
        let digest = MentionFilesDigest::of(&output.stdout);
        Ok(if previous == Some(digest) {
            MentionFilesRead::Unchanged
        } else {
            MentionFilesRead::Listed {
                paths: mention_paths(&output.stdout),
                digest,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_s_named_failures_become_reasons_and_others_stay_errors() {
        assert_eq!(
            mention_files_failure(
                Some(128),
                b"warning: unable to access '/x/config'\nfatal: not a git repository (or any of the parent directories): .git\n"
            ),
            Some(MentionFilesUnavailable::NotRepository)
        );
        assert_eq!(
            mention_files_failure(
                Some(128),
                b"fatal: not a git repository (or any parent up to mount point /mnt)\n"
            ),
            Some(MentionFilesUnavailable::NotRepository)
        );
        assert_eq!(
            mention_files_failure(
                Some(128),
                b"fatal: cannot change to '/gone': No such file or directory\n"
            ),
            Some(MentionFilesUnavailable::CheckoutMissing)
        );
        assert_eq!(
            mention_files_failure(
                Some(128),
                b"fatal: detected dubious ownership in repository at '/r'\n"
            ),
            None
        );
        assert_eq!(mention_files_failure(Some(128), b""), None);
    }

    #[test]
    fn a_listing_is_sorted_once_each_without_unreadable_names() {
        assert_eq!(
            mention_paths(b"src/b.rs\0src/a.rs\0src/b.rs\0bad\xff\0\0"),
            ["src/a.rs", "src/b.rs"]
        );
    }

    #[test]
    fn a_read_names_a_missing_checkout_and_reports_an_unchanged_listing() {
        let directory = tempfile::tempdir().unwrap();
        let service = RepositoryService::system("git");
        let cancellation = CancellationToken::new();
        assert_eq!(
            service
                .mention_files(
                    &directory.path().join("gone"),
                    None,
                    MAX_MENTION_FILES_BYTES,
                    &cancellation
                )
                .unwrap(),
            MentionFilesRead::Unavailable(MentionFilesUnavailable::CheckoutMissing)
        );

        let checkout = directory.path().join("checkout");
        std::fs::create_dir_all(checkout.join("src")).unwrap();
        let status = std::process::Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["init", "-q"])
            .arg(&checkout)
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::write(checkout.join("src/b.rs"), "").unwrap();
        std::fs::write(checkout.join(".gitignore"), "target\n").unwrap();
        std::fs::write(checkout.join("target"), "").unwrap();
        let MentionFilesRead::Listed { paths, digest } = service
            .mention_files(&checkout, None, MAX_MENTION_FILES_BYTES, &cancellation)
            .unwrap()
        else {
            panic!("a repository lists its files");
        };
        assert_eq!(paths, [".gitignore", "src/b.rs"]);
        assert_eq!(
            service
                .mention_files(
                    &checkout,
                    Some(digest),
                    MAX_MENTION_FILES_BYTES,
                    &cancellation
                )
                .unwrap(),
            MentionFilesRead::Unchanged
        );
        assert_eq!(
            service
                .mention_files(&checkout, None, 4, &cancellation)
                .unwrap(),
            MentionFilesRead::Unavailable(MentionFilesUnavailable::TooLarge)
        );
    }
}

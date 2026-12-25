//! Pictures an answer names by an address rather than showing them.
//!
//! A pull request's pictures are named by their address on GitHub at a full
//! commit. When the chat's own repository holds that commit, the picture is
//! read from there: nothing is fetched, and the commit's hash proves it is
//! the picture the address names.
use std::path::{Component, Path};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::repository::{
    CancellationToken, ProcessExecutor, ProcessFailureKind, RepositoryService,
};

/// The most a failed read's explanation takes.
const MAX_ERROR_BYTES: usize = 16 * 1024;
/// How long reading one from the local repository may take; it is a moment
/// unless the disk is stuck, and a chat waits for it to open on the phone.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether `path` is named like a picture a chat can draw.
pub fn names_picture(path: &str) -> bool {
    Path::new(path).extension().is_some_and(|extension| {
        ["png", "webp", "jpg", "jpeg", "gif"]
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known))
    })
}

/// A picture as it is at one commit. One a device window sent is checked with
/// [`CommittedPicture::is_valid`] before it is read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommittedPicture {
    /// The commit's full hash.
    commit: String,
    /// The picture's path from the top of the repository.
    path: String,
}

/// The picture the GitHub address `url` names at a full commit. An address
/// at a branch or a shortened commit can come to mean another picture, so it
/// is none.
pub fn committed(url: &str) -> Option<CommittedPicture> {
    let url = Url::parse(url).ok()?;
    if url.scheme() != "https" || url.port().is_some() {
        return None;
    }
    let mut segments = url.path_segments()?;
    let (_owner, _repository) = (segments.next()?, segments.next()?);
    match url.host_str()? {
        "github.com" => {
            if !matches!(segments.next()?, "blob" | "raw") {
                return None;
            }
        }
        "raw.githubusercontent.com" => {}
        _ => return None,
    }
    let commit = segments.next()?;
    // The URL path decoder, as document links use it.
    let mut decoder = Url::parse("file:///").ok()?;
    decoder.set_path(&segments.collect::<Vec<_>>().join("/"));
    let decoded = decoder.to_file_path().ok()?;
    let path = decoded.to_str()?.strip_prefix('/')?;
    let picture = CommittedPicture {
        commit: commit.to_ascii_lowercase(),
        path: path.to_owned(),
    };
    picture.is_valid().then_some(picture)
}

/// Why a [`CommittedPicture`] couldn't be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Unread {
    /// The repository doesn't hold it, or there is no repository.
    Absent,
    TooLarge,
}

impl CommittedPicture {
    /// Whether it names a picture inside the repository at a full commit, as
    /// every one from [`committed`] does.
    pub fn is_valid(&self) -> bool {
        self.commit.len() == 40
            && self.commit.bytes().all(|byte| byte.is_ascii_hexdigit())
            && !self.path.contains('\0')
            && Path::new(&self.path)
                .components()
                .all(|component| matches!(component, Component::Normal(_)))
            && names_picture(&self.path)
    }

    /// The picture's file name.
    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }

    /// The picture's bytes, at most `limit` of them, from the repository
    /// `checkout` is in. Never asks a remote for what the repository lacks.
    pub fn read(&self, checkout: &Path, limit: usize) -> Result<Vec<u8>, Unread> {
        self.read_with(
            &RepositoryService::system("git"),
            checkout,
            limit,
            &CancellationToken::default(),
        )
    }

    /// [`Self::read`] with the Git of `service`.
    pub fn read_with<E: ProcessExecutor>(
        &self,
        service: &RepositoryService<E>,
        checkout: &Path,
        limit: usize,
        cancellation: &CancellationToken,
    ) -> Result<Vec<u8>, Unread> {
        if !checkout.is_absolute() {
            return Err(Unread::Absent);
        }
        let command = service
            .git_read(
                checkout,
                [
                    "cat-file".to_owned(),
                    "blob".to_owned(),
                    format!("{}:{}", self.commit, self.path),
                ],
            )
            .env("GIT_NO_LAZY_FETCH", "1")
            // A replacement would be another picture under this one's name.
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .timeout(READ_TIMEOUT)
            .output_limits(limit, MAX_ERROR_BYTES);
        // Most addresses are of other repositories, so a failure is ordinary.
        match service.run(&command, cancellation) {
            Ok(output) if output.success => Ok(output.stdout),
            Err(failure) if failure.kind == ProcessFailureKind::OutputLimit => {
                Err(Unread::TooLarge)
            }
            Ok(_) | Err(_) => Err(Unread::Absent),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn a_picture_is_known_by_its_extension() {
        for path in ["/a/x.png", "x.WebP", "x.jpg", "x.jpeg", "a b.gif"] {
            assert!(names_picture(path), "{path}");
        }
        for path in ["x.svg", "x.mp4", "png", ".png", "x.png.txt"] {
            assert!(!names_picture(path), "{path}");
        }
    }

    #[test]
    fn only_an_address_at_a_full_commit_names_a_committed_picture() {
        for address in [
            format!("https://github.com/o/r/blob/{COMMIT}/shots/a%20b.webp?raw=true"),
            format!("https://github.com/o/r/raw/{COMMIT}/shots/a%20b.webp"),
            format!("https://raw.githubusercontent.com/o/r/{COMMIT}/shots/a%20b.webp"),
        ] {
            assert_eq!(
                committed(&address),
                Some(CommittedPicture {
                    commit: COMMIT.into(),
                    path: "shots/a b.webp".into(),
                }),
                "{address}"
            );
        }
        for address in [
            "https://github.com/o/r/blob/main/a.png".to_owned(),
            "https://github.com/o/r/blob/0123456/a.png".to_owned(),
            format!("https://github.com/o/r/tree/{COMMIT}/a.png"),
            format!("https://github.com/o/r/blob/{COMMIT}/a.rs"),
            format!("https://github.com/o/r/blob/{COMMIT}/..%2Fa.png"),
            format!("https://github.com/o/r/blob/{COMMIT}"),
            format!("http://github.com/o/r/blob/{COMMIT}/a.png"),
            format!("https://github.com.example.test/o/r/blob/{COMMIT}/a.png"),
            "/tmp/a.png".to_owned(),
        ] {
            assert_eq!(committed(&address), None, "{address}");
        }
    }

    #[test]
    fn a_committed_picture_is_read_as_it_was_and_only_from_this_repository() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let git = |arguments: &[&str]| {
            let output = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
                .args(["-c", "commit.gpgsign=false"])
                .args(arguments)
                .current_dir(root)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .output()
                .unwrap();
            assert!(output.status.success(), "{arguments:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "--quiet"]);
        std::fs::create_dir(root.join("shots")).unwrap();
        std::fs::write(root.join("shots/a.png"), b"first").unwrap();
        git(&["add", "."]);
        git(&["commit", "--quiet", "--message", "first"]);
        let commit = git(&["rev-parse", "HEAD"]);
        std::fs::write(root.join("shots/a.png"), b"second").unwrap();

        let named = |commit: &str, path: &str| {
            committed(&format!("https://github.com/o/r/blob/{commit}/{path}")).unwrap()
        };
        let picture = named(&commit, "shots/a.png");
        assert_eq!(picture.name(), "a.png");
        assert_eq!(picture.read(root, 100), Ok(b"first".to_vec()));
        assert_eq!(
            picture.read(&root.join("shots"), 100),
            Ok(b"first".to_vec()),
            "a folder of the repository finds it too"
        );
        assert_eq!(picture.read(root, 3), Err(Unread::TooLarge));
        assert_eq!(
            named(&commit, "shots/b.png").read(root, 100),
            Err(Unread::Absent)
        );
        assert_eq!(
            named(COMMIT, "shots/a.png").read(root, 100),
            Err(Unread::Absent)
        );
    }
}

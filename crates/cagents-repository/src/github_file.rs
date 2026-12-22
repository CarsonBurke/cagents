//! Files as links on GitHub name them, such as the pictures a pull request's
//! description shows.

use crate::github_identity::{GitHubRepoKey, pull_request_path_segment};

/// Where github.com serves a file's bytes, at `/OWNER/REPOSITORY/REVISION/PATH`.
const RAW_HOST: &str = "raw.githubusercontent.com";
/// The most slashes a link's revision and path may hold.
const MAX_SEGMENTS: usize = 32;

/// A file at a revision of a repository.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GitHubFile {
    pub repository: GitHubRepoKey,
    /// `REVISION/PATH`, as the link has it. A branch's name can hold slashes
    /// of its own, so the link doesn't say where it ends.
    name: String,
}

impl GitHubFile {
    /// The file `url` links to on `host`, if it links to one there.
    pub fn from_url(url: &str, host: &str) -> Option<Self> {
        let url = url::Url::parse(url).ok()?;
        if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
            return None;
        }
        let raw = host.eq_ignore_ascii_case("github.com") && url.host_str() == Some(RAW_HOST);
        if !raw && !url.host_str()?.eq_ignore_ascii_case(host) {
            return None;
        }
        let mut segments = url
            .path_segments()?
            .map(pull_request_path_segment)
            .collect::<Result<Vec<_>, _>>()
            .ok()?
            .into_iter();
        let repository =
            GitHubRepoKey::new(host, url.port(), segments.next()?, segments.next()?).ok()?;
        if !raw && !matches!(segments.next()?.as_str(), "blob" | "raw") {
            return None;
        }
        let mut segments = segments.collect::<Vec<_>>();
        // The long form of a branch or a tag, which says which of them it is
        // but not where its name ends.
        if let [refs, kind, _, _, ..] = segments.as_slice()
            && refs == "refs"
            && matches!(kind.as_str(), "heads" | "tags")
        {
            segments.drain(..2);
        }
        // Git reads `.` and `..` in a path as relative to a folder, and one
        // name to a line.
        let plain = |segment: &String| {
            !matches!(segment.as_str(), "" | "." | "..")
                && !segment.contains(['/', '\\', ':'])
                && !segment.chars().any(char::is_control)
        };
        if !(2..=MAX_SEGMENTS).contains(&segments.len()) || !segments.iter().all(plain) {
            return None;
        }
        Some(Self {
            repository,
            name: segments.join("/"),
        })
    }

    /// The commit and the path, for a link to a file at a full commit id.
    /// What it names never changes, and is the same in every repository that
    /// has the commit.
    pub fn at_commit(&self) -> Option<(&str, &str)> {
        let (revision, path) = self.name.split_once('/')?;
        (matches!(revision.len(), 40 | 64) && revision.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then_some((revision, path))
    }

    /// Every revision and path the link could mean, the shortest revision
    /// first.
    pub fn readings(&self) -> impl Iterator<Item = (&str, &str)> {
        self.name
            .match_indices('/')
            .map(|(slash, _)| (&self.name[..slash], &self.name[slash + 1..]))
    }
}

/// A picture GitHub keeps itself, which can be read as whoever is signed in
/// to it. Any other address is someone else's, who would learn who reads it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GitHubPicture {
    /// A file in a repository.
    File(GitHubFile),
    /// Something dropped into a description or a comment on github.com, at
    /// this address.
    Upload(String),
}

impl GitHubPicture {
    /// The picture `url` links to on `host`, if it is one GitHub keeps.
    pub fn from_url(url: &str, host: &str) -> Option<Self> {
        if let Some(file) = GitHubFile::from_url(url, host) {
            return Some(Self::File(file));
        }
        if !host.eq_ignore_ascii_case("github.com") {
            return None;
        }
        let url = url::Url::parse(url).ok()?;
        if url.scheme() != "https"
            || url.host_str() != Some("github.com")
            || url.port().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return None;
        }
        let segments: Vec<_> = url.path_segments()?.collect();
        let id = match segments.as_slice() {
            ["user-attachments", "assets", id] => id,
            // How they were addressed before.
            [owner, name, "assets", uploader, id]
                if GitHubRepoKey::new(host, None, *owner, *name).is_ok()
                    && uploader.bytes().all(|byte| byte.is_ascii_digit()) =>
            {
                id
            }
            _ => return None,
        };
        uuid::Uuid::try_parse(id)
            .ok()
            .map(|_| Self::Upload(format!("https://github.com{}", url.path())))
    }

    /// Whether it is the same whenever it is read.
    pub fn is_fixed(&self) -> bool {
        match self {
            Self::File(file) => file.at_commit().is_some(),
            Self::Upload(_) => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    fn file(url: &str) -> Option<GitHubFile> {
        GitHubFile::from_url(url, "github.com")
    }

    #[test]
    fn links_to_a_file_name_its_repository_commit_and_path() {
        for url in [
            format!("https://github.com/octo-org/app/blob/{COMMIT}/shots/After%20it.webp?raw=true"),
            format!("https://github.com/octo-org/app/raw/{COMMIT}/shots/After%20it.webp"),
            format!(
                "https://raw.githubusercontent.com/octo-org/app/{COMMIT}/shots/After%20it.webp"
            ),
        ] {
            let file = file(&url).expect(&url);
            assert_eq!(file.repository.owner, "octo-org");
            assert_eq!(file.repository.name, "app");
            assert_eq!(file.repository.host, "github.com");
            assert_eq!(file.at_commit(), Some((COMMIT, "shots/After it.webp")));
        }
    }

    #[test]
    fn a_branch_with_slashes_is_read_every_way_it_could_be_meant() {
        for url in [
            "https://github.com/octo-org/app/blob/fix/cache/shots/after.png?raw=true",
            "https://github.com/octo-org/app/raw/refs/heads/fix/cache/shots/after.png",
            "https://raw.githubusercontent.com/octo-org/app/refs/heads/fix/cache/shots/after.png",
        ] {
            let file = file(url).expect(url);
            assert_eq!(file.at_commit(), None);
            assert_eq!(
                file.readings().collect::<Vec<_>>(),
                [
                    ("fix", "cache/shots/after.png"),
                    ("fix/cache", "shots/after.png"),
                    ("fix/cache/shots", "after.png"),
                ]
            );
        }
    }

    #[test]
    fn only_files_on_the_host_itself_are_named() {
        for url in [
            "http://github.com/octo-org/app/blob/main/a.png",
            "https://someone:secret@github.com/octo-org/app/blob/main/a.png",
            "https://github.com.example/octo-org/app/blob/main/a.png",
            "https://example.com/octo-org/app/blob/main/a.png",
            "https://github.com/octo-org/app/pull/12",
            "https://github.com/octo-org/app/blob/main",
            "https://github.com/octo-org/app/tree/main/shots",
            "https://github.com/user-attachments/assets/8c1e0f0e-0000-4000-8000-000000000000",
            "https://github.com/octo-org/app/blob/main/a%0Ab.png",
            "https://github.com/octo-org/app/blob/main/%2e%2e/a.png",
            "https://github.com/octo-org/app/blob/main/a%2Fb.png",
            "https://github.com/octo-org/app/blob/main:a/b.png",
            "shots/after.png",
            "",
        ] {
            assert_eq!(file(url), None, "{url}");
        }
        // github.com's own raw host says nothing about another GitHub.
        assert_eq!(
            GitHubFile::from_url(
                "https://raw.githubusercontent.com/octo-org/app/main/a.png",
                "github.example"
            ),
            None
        );
        let enterprise = GitHubFile::from_url(
            "https://github.example:8443/octo-org/app/blob/main/a.png",
            "github.example",
        )
        .unwrap();
        assert_eq!(enterprise.repository.port, Some(8443));
    }

    #[test]
    fn a_picture_is_one_github_keeps() {
        let picture = |url: &str| GitHubPicture::from_url(url, "github.com");
        assert!(matches!(
            picture("https://github.com/octo-org/app/blob/main/a.png?raw=true"),
            Some(GitHubPicture::File(_))
        ));
        let id = "8c1e0f0e-0000-4000-8000-000000000000";
        for path in [
            format!("user-attachments/assets/{id}"),
            format!("octo-org/app/assets/12345/{id}"),
        ] {
            let url = format!("https://github.com/{path}");
            assert_eq!(picture(&url), Some(GitHubPicture::Upload(url.clone())));
            assert_eq!(
                picture(&format!("{url}?a=b#c")),
                Some(GitHubPicture::Upload(url)),
                "only the address itself is asked for"
            );
        }
        for url in [
            format!("http://github.com/user-attachments/assets/{id}"),
            format!("https://github.com:8443/user-attachments/assets/{id}"),
            format!("https://someone:secret@github.com/user-attachments/assets/{id}"),
            format!("https://github.com.example/user-attachments/assets/{id}"),
            format!("https://user-images.githubusercontent.com/1/{id}.png"),
            format!("https://github.com/octo-org/app/assets/someone/{id}"),
            "https://github.com/user-attachments/assets/a".to_owned(),
            "https://github.com/user-attachments/files/1/a.png".to_owned(),
            "https://example.com/a.png".to_owned(),
        ] {
            assert_eq!(picture(&url), None, "{url}");
        }
        assert_eq!(
            GitHubPicture::from_url(
                &format!("https://github.com/user-attachments/assets/{id}"),
                "github.example"
            ),
            None,
            "github.com's sign-in is not another GitHub's"
        );
    }
}

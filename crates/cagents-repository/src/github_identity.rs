//! GitHub repository and pull-request identities shared by every wire boundary.

use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GitHubRepoKey {
    pub host: String,
    pub port: Option<u16>,
    pub owner: String,
    pub name: String,
}

impl GitHubRepoKey {
    pub fn same_repository(&self, other: &Self) -> bool {
        self.host.eq_ignore_ascii_case(&other.host)
            && self.port == other.port
            && self.owner.eq_ignore_ascii_case(&other.owner)
            && self.name.eq_ignore_ascii_case(&other.name)
    }

    pub fn new(
        host: impl Into<String>,
        port: Option<u16>,
        owner: impl Into<String>,
        name: impl Into<String>,
    ) -> Result<Self, GitHubValidationError> {
        let host = host.into().to_ascii_lowercase();
        let owner = owner.into();
        let name = name.into().trim_end_matches(".git").to_owned();
        let authority = match port {
            Some(port) => format!("{host}:{port}"),
            None => host.clone(),
        };
        let parsed = Url::parse(&format!("https://{authority}/"))
            .map_err(|_| GitHubValidationError::InvalidHost(host.clone()))?;
        if parsed.host_str() != Some(host.as_str())
            || parsed.username() != ""
            || parsed.password().is_some()
            || !valid_repo_component(&owner)
            || !valid_repo_component(&name)
        {
            return Err(GitHubValidationError::InvalidRepository { owner, name });
        }
        Ok(Self {
            host,
            port,
            owner,
            name,
        })
    }

    pub fn gh_selector(&self) -> String {
        match self.port {
            Some(port) => format!("{}:{port}/{}/{}", self.host, self.owner, self.name),
            None => format!("{}/{}/{}", self.host, self.owner, self.name),
        }
    }

    pub fn authority(&self) -> String {
        match self.port {
            Some(port) => format!("{}:{port}", self.host),
            None => self.host.clone(),
        }
    }

    /// Whether the host, owner and name hold only the characters GitHub allows
    /// in them, and no more of them. A valid key can hold others, such as
    /// spaces and quotes, which text for a shell or an agent must not take
    /// from it.
    pub fn is_plain(&self) -> bool {
        self.validate_plain().is_ok()
    }

    /// Ensures the host, owner and name hold only the characters GitHub allows
    /// in them, so they are safe to interpolate into REST API paths and URLs.
    pub fn validate_plain(&self) -> Result<(), GitHubValidationError> {
        self.validate()?;
        if !plain_component(&self.host) {
            return Err(GitHubValidationError::InvalidHost(self.host.clone()));
        }
        if !plain_component(&self.owner)
            || self.owner.len() > 39
            || !plain_component(&self.name)
            || self.name.len() > 100
        {
            return Err(GitHubValidationError::InvalidRepository {
                owner: self.owner.clone(),
                name: self.name.clone(),
            });
        }
        Ok(())
    }

    /// The address of pull request `number`'s page.
    pub fn pull_request_url(&self, number: u64) -> String {
        format!(
            "https://{}/{}/{}/pull/{number}",
            self.authority(),
            self.owner,
            self.name
        )
    }

    pub fn validate(&self) -> Result<(), GitHubValidationError> {
        let validated = Self::new(
            self.host.clone(),
            self.port,
            self.owner.clone(),
            self.name.clone(),
        )?;
        if validated == *self {
            Ok(())
        } else {
            Err(GitHubValidationError::InvalidRepository {
                owner: self.owner.clone(),
                name: self.name.clone(),
            })
        }
    }
}

fn valid_repo_component(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && !value.contains('/')
        && !value.contains('\\')
        && !value
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte == 0)
}

fn plain_component(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum GitHubValidationError {
    #[error("invalid GitHub host: {0}")]
    InvalidHost(String),
    #[error("invalid GitHub repository {owner}/{name}")]
    InvalidRepository { owner: String, name: String },
    #[error("invalid pull request number")]
    InvalidPullRequestNumber,
    #[error("invalid pull request URL: {0}")]
    InvalidPullRequestUrl(String),
    #[error("invalid pull request field {field}: {reason}")]
    InvalidField { field: &'static str, reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PullRequestKey {
    pub repository: GitHubRepoKey,
    pub number: u64,
}

impl PullRequestKey {
    /// Parse a full HTTPS PR URL without credentials, query, or fragment.
    ///
    /// Repository path components are decoded once; `+` stays literal. This
    /// preserves repository spelling. Domain-specific canonicalization and
    /// bounds still belong to the caller's existing target validation.
    pub fn from_url(value: &str) -> Result<Self, String> {
        Self::from_numbered_url(value, "pull")
    }

    /// An issue's address, `/OWNER/REPOSITORY/issues/NUMBER`, as the
    /// repository and number, which GitHub shares between issues and pull
    /// requests. Parsed as [`Self::from_url`] parses a pull request's.
    pub fn from_issue_url(value: &str) -> Result<Self, String> {
        Self::from_numbered_url(value, "issues")
    }

    /// The address [`Self::from_issue_url`] reads. GitHub sends it on to the
    /// pull request when the number is one.
    pub fn issue_url(&self) -> String {
        format!(
            "https://{}/{}/{}/issues/{}",
            self.repository.authority(),
            self.repository.owner,
            self.repository.name,
            self.number
        )
    }

    fn from_numbered_url(value: &str, kind: &str) -> Result<Self, String> {
        let url =
            url::Url::parse(value).map_err(|_| "Expected an HTTPS pull request URL".to_owned())?;
        if url.scheme() != "https"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err("Use an HTTPS PR URL without credentials, query, or fragment".into());
        }
        let mut segments = url
            .path_segments()
            .ok_or("Expected a pull request path")?
            .collect::<Vec<_>>();
        if segments.last() == Some(&"") {
            segments.pop();
        }
        if segments.len() != 4 || segments[2] != kind {
            return Err(format!("Expected /OWNER/REPOSITORY/{kind}/NUMBER"));
        }
        if !segments[3].bytes().all(|byte| byte.is_ascii_digit()) {
            return Err("Expected a positive decimal PR number".into());
        }
        let number = segments[3]
            .parse::<u64>()
            .map_err(|_| "Expected a positive PR number".to_owned())?;
        let repository = GitHubRepoKey::new(
            url.host_str().ok_or("The PR URL needs a host")?,
            url.port(),
            pull_request_path_segment(segments[0])?,
            pull_request_path_segment(segments[1])?,
        )
        .map_err(|_| "The PR repository identity is invalid".to_owned())?;
        Self::new(repository, number).map_err(|_| "Expected a positive PR number".to_owned())
    }

    pub fn new(repository: GitHubRepoKey, number: u64) -> Result<Self, GitHubValidationError> {
        if number == 0 {
            Err(GitHubValidationError::InvalidPullRequestNumber)
        } else {
            Ok(Self { repository, number })
        }
    }

    /// The same text for every spelling of the same pull request, such as
    /// `github.com/owner/repository#7`: GitHub ignores the case of owner and
    /// repository names.
    pub fn canonical(&self) -> String {
        format!("{}#{}", self.repository.gh_selector(), self.number).to_ascii_lowercase()
    }

    pub fn validate(&self) -> Result<(), GitHubValidationError> {
        self.repository.validate()?;
        if self.number == 0 {
            Err(GitHubValidationError::InvalidPullRequestNumber)
        } else {
            Ok(())
        }
    }

    pub fn validate_plain(&self) -> Result<(), GitHubValidationError> {
        self.repository.validate_plain()?;
        if self.number == 0 {
            Err(GitHubValidationError::InvalidPullRequestNumber)
        } else {
            Ok(())
        }
    }
}

// URL path decoding, without form-query rules (`+` remains a literal plus).
pub fn pull_request_path_segment(value: &str) -> Result<String, String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut offset = 0;
    while offset < bytes.len() {
        if bytes[offset] == b'%' {
            let pair = bytes
                .get(offset + 1..offset + 3)
                .ok_or("Invalid URL path escape")?;
            let hex = |b: u8| match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            };
            decoded.push(
                hex(pair[0])
                    .zip(hex(pair[1]))
                    .map(|(a, b)| a * 16 + b)
                    .ok_or("Invalid URL path escape")?,
            );
            offset += 3;
        } else {
            decoded.push(bytes[offset]);
            offset += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| "The repository URL is not UTF-8".into())
}

/// `gh -R` accepts `OWNER/REPO` or `HOST/OWNER/REPO`.
pub fn repository_selector(value: &str) -> Option<GitHubRepoKey> {
    let parts = value.split('/').collect::<Vec<_>>();
    match parts.as_slice() {
        [owner, name] => GitHubRepoKey::new("github.com", None, *owner, *name).ok(),
        [host, owner, name] => {
            let (host, port) = match host.rsplit_once(':') {
                Some((host, port)) => (host, port.parse().ok()),
                None => (*host, None),
            };
            GitHubRepoKey::new(host, port, *owner, *name).ok()
        }
        _ => None,
    }
}

/// Pull request URLs in free text: `https://HOST/OWNER/REPO/pull/N`, with or
/// without a trailing `/files`, query or fragment, and wrapped in Markdown,
/// quotes or punctuation.
pub fn pull_request_urls(text: &str) -> Vec<PullRequestKey> {
    numbered_urls(text, "/pull/", PullRequestKey::from_url)
}

/// Issue URLs in free text, `https://HOST/OWNER/REPO/issues/N`, read as
/// [`pull_request_urls`] reads a pull request's.
pub fn issue_urls(text: &str) -> Vec<PullRequestKey> {
    numbered_urls(text, "/issues/", PullRequestKey::from_issue_url)
}

/// The addresses in `text` whose path has `segment` before a number, as
/// `parse` reads one.
fn numbered_urls(
    text: &str,
    segment: &str,
    parse: fn(&str) -> Result<PullRequestKey, String>,
) -> Vec<PullRequestKey> {
    let mut keys = Vec::new();
    if !text.contains(segment) {
        return keys;
    }
    let mut rest = text;
    while let Some(start) = rest.find("https://") {
        let candidate = &rest[start..];
        let end = candidate
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`' | ')' | ']' | '|')
            })
            .unwrap_or(candidate.len());
        let url = &candidate[..end];
        rest = &candidate[end..];
        let url = url.split(['?', '#']).next().unwrap_or(url);
        let url = url.trim_end_matches(['.', ',', ';', ':', '!', '*']);
        // An owner or a repository may itself be called `pull` or `issues`.
        let key = url
            .match_indices(segment.trim_end_matches('/'))
            .find_map(|(index, kind)| {
                let tail = url[index + kind.len()..].strip_prefix('/')?;
                let number_len = tail.find('/').unwrap_or(tail.len());
                let end = url.len() - tail.len() + number_len;
                parse(&url[..end]).ok()
            });
        keys.extend(key);
    }
    keys
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;

    #[test]
    fn strict_pr_url_keeps_full_fork_identity_and_decodes_repository_once() {
        let key = PullRequestKey::from_url(
            "https://ENTERPRISE.example:8443/Team+Name/Repo%2523Tag/pull/18446744073709551615/",
        )
        .unwrap();
        assert_eq!(key.repository.host, "enterprise.example");
        assert_eq!(key.repository.port, Some(8443));
        assert_eq!(key.repository.owner, "Team+Name");
        assert_eq!(key.repository.name, "Repo%23Tag");
        assert_eq!(key.number, u64::MAX);
        key.validate().unwrap();
        let fork = PullRequestKey::from_url(
            "https://enterprise.example:8443/Other/Repo%2523Tag/pull/18446744073709551615",
        )
        .unwrap();
        assert_ne!(key, fork);
        assert_ne!(
            key,
            PullRequestKey::from_url(
                "https://another.example:8443/Team+Name/Repo%2523Tag/pull/18446744073709551615",
            )
            .unwrap()
        );
    }

    #[test]
    fn spellings_of_one_pull_request_share_a_canonical_text() {
        let canonical = |url: &str| PullRequestKey::from_url(url).unwrap().canonical();
        let named = canonical("https://github.com/Owner/Repository/pull/7");
        assert_eq!(named, "github.com/owner/repository#7");
        for same in [
            "https://GitHub.com/owner/repository/pull/7/",
            "https://github.com/OWNER/repository.git/pull/07",
        ] {
            assert_eq!(canonical(same), named);
        }
        for other in [
            "https://github.com/owner/repository/pull/77",
            "https://github.com/owner/repository%237/pull/7",
            "https://github.com/other/repository/pull/7",
            "https://github.com:8443/owner/repository/pull/7",
        ] {
            assert_ne!(canonical(other), named);
        }
    }

    #[test]
    fn strict_pr_url_refuses_credentials_ambiguous_paths_and_invalid_numbers() {
        for url in [
            "http://github.com/a/b/pull/1",
            "https://token@github.com/a/b/pull/1",
            "https://user:secret@github.com/a/b/pull/1",
            "https://github.com/a/b/pull/1?tab=files",
            "https://github.com/a/b/pull/1#discussion",
            "https://github.com/a/b/issues/1",
            "https://github.com/a/b/%70ull/1",
            "https://github.com/a/b/pull/1/files",
            "https://github.com/a/b/pull/1//",
            "https://github.com/a%2Fb/c/pull/1",
            "https://github.com/a/b%5Cc/pull/1",
            "https://github.com/a/b%00c/pull/1",
            "https://github.com/a/b%FF/pull/1",
            "https://github.com/a/b%GG/pull/1",
            "https://github.com/a/b/pull/0",
            "https://github.com/a/b/pull/-1",
            "https://github.com/a/b/pull/+1",
            "https://github.com/a/b/pull/1.5",
            "https://github.com/a/b/pull/18446744073709551616",
        ] {
            assert!(PullRequestKey::from_url(url).is_err(), "{url}");
        }
    }

    #[test]
    fn plain_validation_accepts_github_characters_and_rejects_url_metacharacters() {
        for (host, port, owner, name) in [
            ("github.com", None, "Owner", "Repo"),
            ("GHE.EXAMPLE", Some(8443), "Org_1.2-3", "Repo_4.5-6"),
            ("github.com", None, "octo-org", ".github"),
            ("github.com", None, "A0_.-z9", "Z9-._a0.git"),
        ] {
            let key = GitHubRepoKey::new(host, port, owner, name).unwrap();
            assert!(key.is_plain(), "{key:?}");
            assert_eq!(key.validate_plain(), Ok(()));
        }
        for (owner, name) in [
            ("owner", "repo?foo=bar"),
            ("owner?foo=bar", "repo"),
            ("owner", "repo#frag"),
            ("owner#frag", "repo"),
            ("owner", "repo%2f.."),
            ("owner%20name", "repo"),
            ("owner", "repo name"),
            ("owner name", "repo"),
            ("owner", "repo/extra"),
            ("owner/extra", "repo"),
            (".", "repo"),
            ("..", "repo"),
            ("owner", "."),
            ("owner", ".."),
            ("", "repo"),
            ("owner", ""),
        ] {
            let plain = GitHubRepoKey::new("github.com", None, owner, name)
                .and_then(|key| key.validate_plain());
            assert!(plain.is_err(), "{owner}/{name}");
        }
        let long_owner = "a".repeat(40);
        assert!(
            GitHubRepoKey::new("github.com", None, long_owner, "repo")
                .unwrap()
                .validate_plain()
                .is_err()
        );
        let long_name = "a".repeat(101);
        assert!(
            GitHubRepoKey::new("github.com", None, "owner", long_name)
                .unwrap()
                .validate_plain()
                .is_err()
        );
    }
}

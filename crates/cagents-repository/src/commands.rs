//! GitHub subjects and context for saved commands.

use serde::{Deserialize, Serialize};
use url::Url;

use crate::github_identity::{GitHubRepoKey, PullRequestKey, pull_request_path_segment};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubjectKind {
    PullRequest,
    Issue,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Subject {
    pub kind: SubjectKind,
    /// Omitted for a number relative to the selected project.
    pub repository: Option<GitHubRepoKey>,
    pub number: u64,
}

impl SubjectKind {
    fn path_segment(self) -> &'static str {
        match self {
            Self::PullRequest => "pull",
            Self::Issue => "issues",
        }
    }
}

impl Subject {
    /// Reads a number, with or without its `#`, or a link as a person copies
    /// it: from any tab of the item's page, or to a comment on it.
    pub fn parse(kind: SubjectKind, value: &str) -> Result<Self, String> {
        let invalid_number = "Use a positive GitHub item number";
        let value = value.trim();
        let value = value
            .strip_prefix('#')
            .filter(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
            .unwrap_or(value);
        let link = item_link(value);
        let value = link.as_deref().unwrap_or(value);
        let (repository, number) = if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
        {
            (None, value.parse().map_err(|_| invalid_number)?)
        } else if kind == SubjectKind::PullRequest {
            let key = PullRequestKey::from_url(value).map_err(
                |_| "Use a number, or a link such as https://github.com/owner/repository/pull/7",
            )?;
            (Some(key.repository), key.number)
        } else {
            let url = Url::parse(value).map_err(
                |_| "Use a number, or a link such as https://github.com/owner/repository/issues/7",
            )?;
            if url.scheme() != "https"
                || !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err(
                    "Use an HTTPS issue URL without credentials, query, or fragment".into(),
                );
            }
            let mut segments: Vec<_> = url.path_segments().into_iter().flatten().collect();
            if segments.last() == Some(&"") {
                segments.pop();
            }
            let [owner, repo, "issues", number] = segments.as_slice() else {
                return Err("Use an issue URL ending in /OWNER/REPOSITORY/issues/NUMBER".into());
            };
            if !number.bytes().all(|b| b.is_ascii_digit()) {
                return Err(invalid_number.into());
            }
            let repository = GitHubRepoKey::new(
                url.host_str().ok_or("The issue URL needs a host")?,
                url.port(),
                pull_request_path_segment(owner)?,
                pull_request_path_segment(repo)?,
            )
            .map_err(|_| "The issue repository identity is invalid")?;
            (
                Some(repository),
                number.parse().map_err(|_| invalid_number)?,
            )
        };
        let mut subject = Self {
            kind,
            repository,
            number,
        };
        subject.validate()?;
        if let Some(repository) = subject.repository.as_mut() {
            repository.owner.make_ascii_lowercase();
            repository.name.make_ascii_lowercase();
        }
        Ok(subject)
    }

    /// Validate identifiers from callers that did their own wire decoding.
    pub fn validate(&self) -> Result<(), String> {
        if self.number == 0 {
            return Err("Use a positive GitHub item number".into());
        }
        if let Some(repository) = &self.repository {
            validate_repository(repository)?;
        }
        Ok(())
    }

    pub fn url(&self) -> Option<String> {
        self.repository.as_ref().map(|repo| {
            format!(
                "https://{}/{}/{}",
                repo.gh_selector(),
                self.kind.path_segment(),
                self.number
            )
        })
    }
}

/// `value` without what follows the item in its link: a tab of the page, a
/// comment, or how the page was reached. `None` when it is not a link.
fn item_link(value: &str) -> Option<String> {
    let mut url = Url::parse(value).ok()?;
    let item: Vec<_> = url.path_segments()?.take(4).collect();
    let item = item.join("/");
    url.set_path(&item);
    url.set_query(None);
    url.set_fragment(None);
    Some(url.into())
}

/// Commands support the public GitHub host. Restrict names before using them
/// in a URL or an API path, including identifiers decoded directly from IPC.
fn validate_repository(repository: &GitHubRepoKey) -> Result<(), String> {
    if repository.host != "github.com"
        || repository.port.is_some()
        || repository.validate().is_err()
        || [&repository.owner, &repository.name]
            .into_iter()
            .any(|value| {
                !value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            })
    {
        return Err("Use a repository on github.com with a valid owner and repository name".into());
    }
    Ok(())
}

/// What GitHub says about a [`Subject`].
pub struct SubjectContext {
    pub text: UntrustedContext,
    /// Whether the branch is in the pull request's own repository, whose
    /// checkouts can have it. A fork's author names theirs as they like, so
    /// one of the same name here is something else.
    pub own_branch: bool,
}

#[derive(Serialize)]
pub struct UntrustedContext {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;

    #[test]
    fn url_parsing_checks_host_kind_and_number() {
        let issue = Subject::parse(
            SubjectKind::Issue,
            "https://github.com/Octo/Repo/issues/1337/",
        )
        .unwrap();
        assert_eq!(
            issue.url().as_deref(),
            Some("https://github.com/octo/repo/issues/1337")
        );
        let number = Subject::parse(SubjectKind::PullRequest, "0042").unwrap();
        assert_eq!(number.number, 42);
        assert_eq!(number.repository, None);
        for url in [
            "0",
            "-1",
            "https://somewhere.example/owner/repo/issues/2",
            "https://github.com/owner/repo/issues/0",
            "https://token@github.com/owner/repo/issues/1",
            "https://github.com/owner/repo/pull/1",
            "https://github.com/owner/repo/issues",
            "#",
            "#x",
            "https://github.com/x%2Fy/repo/issues/1",
        ] {
            assert!(Subject::parse(SubjectKind::Issue, url).is_err(), "{url}");
        }
        for (kind, copied) in [
            (SubjectKind::Issue, " #7 "),
            (SubjectKind::Issue, "https://github.com/x/y/issues/7?n=1"),
            (
                SubjectKind::Issue,
                "https://github.com/x/y/issues/7#issuecomment-12",
            ),
            (
                SubjectKind::PullRequest,
                "https://github.com/x/y/pull/7/files",
            ),
            (
                SubjectKind::PullRequest,
                "https://github.com/x/y/pull/7/commits/abc?w=1#diff-1",
            ),
        ] {
            assert_eq!(Subject::parse(kind, copied).unwrap().number, 7, "{copied}");
        }
    }
}

//! One pull request or card, and who worked on it, as `cagents work show`
//! asks the daemon.
//!
//! Both sides travel as JSON in a named operation, so a field added here
//! needs a default.
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::{
    CheckOutcome, Column, PullRequestState, Review, Scope,
    holders::{Contributor, Standing},
};
use crate::{
    agent::Provider,
    agent_execution::Lineage,
    github_identity::{GitHubRepoKey, PullRequestKey, pull_request_urls, repository_selector},
    model::TerminalId,
};

/// What to show, and the projects it may be in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asked {
    pub scope: Scope,
    pub subject: Subject,
}

/// A pull request or a card, as someone names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Subject {
    PullRequest {
        /// Without one, the project's.
        repository: Option<GitHubRepoKey>,
        number: u64,
    },
    /// A card by its branch, or by its worktree's path.
    Card(String),
}

impl Subject {
    /// Reads a pull request's URL, `OWNER/REPO#N`, `#N` or `N`. Anything
    /// else names a card.
    pub fn parse(text: &str) -> Self {
        let text = text.trim();
        if let Some(PullRequestKey { repository, number }) =
            pull_request_urls(text).into_iter().next()
        {
            return Self::PullRequest {
                repository: Some(repository),
                number,
            };
        }
        let (repository, number) = match text.rsplit_once('#') {
            None => (None, text),
            Some(("", number)) => (None, number),
            Some((repository, number)) => match repository_selector(repository) {
                Some(repository) => (Some(repository), number),
                None => return Self::Card(text.to_owned()),
            },
        };
        match number.parse() {
            Ok(number) if number > 0 => Self::PullRequest { repository, number },
            _ => Self::Card(text.to_owned()),
        }
    }
}

/// A pull request or card, and everyone known to have worked on it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shown {
    /// The open project it is in.
    #[serde(default)]
    pub project: Option<Place>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub worktree: Option<PathBuf>,
    /// The column of its card, while the board has one.
    #[serde(default)]
    pub column: Option<Column>,
    #[serde(default)]
    pub pull_request: Option<PullRequest>,
    /// What of its branch no open pull request has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unopened: Option<Unopened>,
    /// The session that last opened the pull request, pushed to its branch
    /// or edited files there.
    #[serde(default)]
    pub holder: Option<Contributor>,
    /// Everyone else who worked on it: who made some of it first, and then
    /// by how recently they did.
    #[serde(default)]
    pub others: Vec<Contributor>,
    /// Agents in its worktree that aren't known to have worked on it, such as
    /// one in its first turn.
    #[serde(default)]
    pub present: Vec<Occupant>,
    /// The daemon is still reading what sessions did before it started, so
    /// someone may be missing.
    #[serde(default)]
    pub reading: bool,
    /// Why GitHub could not say how the pull request stands now.
    #[serde(default)]
    pub forge_error: Option<String>,
    /// The session that asks.
    #[serde(default)]
    pub asker: Option<Lineage>,
}

/// The commits of a branch that would need a pull request to land.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unopened {
    /// The full ID of its last commit.
    pub head: String,
    /// The branch it would go into.
    pub into: String,
    /// The repository that is in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<GitHubRepoKey>,
    /// The one the branch would be pushed to, which may be a fork. Absent when
    /// it has no remote on GitHub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pushed_to: Option<GitHubRepoKey>,
    /// How many commits `into` lacks, as far as this computer knows.
    pub commits: u32,
    /// Changed paths that are in no commit, which a pull request would lack.
    #[serde(default)]
    pub uncommitted: u32,
}

/// An agent in a card's worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Occupant {
    pub session: TerminalId,
    pub lineage: Lineage,
    #[serde(default, serialize_with = "crate::agent::absent_where_unknown")]
    pub provider: Option<Provider>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub state: Standing,
}

/// An open project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    /// Its key: its common Git directory.
    pub repository: PathBuf,
    pub name: String,
    /// Its primary checkout.
    #[serde(default)]
    pub root: Option<PathBuf>,
}

/// A pull request as GitHub last described it: only its number, until it has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequest {
    pub number: u64,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    /// The full ID of its last commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// The branch it goes into.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub into: Option<String>,
    #[serde(default)]
    pub state: Option<PullRequestState>,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub checks: Option<CheckOutcome>,
    #[serde(default)]
    pub review: Option<Review>,
}

impl PullRequest {
    /// One that GitHub has not described.
    pub fn numbered(number: u64) -> Self {
        Self {
            number,
            title: None,
            url: None,
            head: None,
            into: None,
            state: None,
            draft: false,
            checks: None,
            review: None,
        }
    }
}

impl From<&super::PullRequest> for PullRequest {
    fn from(known: &super::PullRequest) -> Self {
        Self {
            number: known.number,
            title: Some(known.title.clone()),
            url: Some(known.url.clone()),
            head: Some(known.head_oid.clone()),
            into: None,
            state: Some(known.state),
            draft: known.draft,
            checks: known.checks.and_then(|checks| checks.outcome()),
            review: known.review,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pull_request_is_named_as_people_and_gh_name_it() {
        let app = |host: &str, port| {
            Some(GitHubRepoKey::new(host, port, "acme", "app").expect("a repository"))
        };
        for (text, repository) in [
            ("7", None),
            ("#7", None),
            (" #7\n", None),
            ("acme/app#7", app("github.com", None)),
            (
                "ghe.example:8443/acme/app#7",
                app("ghe.example", Some(8443)),
            ),
            (
                "https://github.com/acme/app/pull/7",
                app("github.com", None),
            ),
            (
                "https://github.com/acme/app/pull/7/files?w=1#diff-1",
                app("github.com", None),
            ),
        ] {
            assert_eq!(
                Subject::parse(text),
                Subject::PullRequest {
                    repository,
                    number: 7
                },
                "{text}"
            );
        }
        for text in [
            "fix/login",
            "0",
            "#0",
            "#",
            "#later",
            "release#7",
            "/work/app/.worktrees/login",
            "https://github.com/acme/app/issues/7",
        ] {
            assert_eq!(Subject::parse(text), Subject::Card(text.into()), "{text}");
        }
    }

    #[test]
    fn an_answer_from_an_older_or_newer_daemon_is_read() {
        let read = serde_json::from_value::<Shown>(serde_json::json!({
            "pull_request": {"number": 7, "mood": "calm"},
            "weather": "fair",
        }))
        .unwrap();
        assert_eq!(
            read,
            Shown {
                pull_request: Some(PullRequest::numbered(7)),
                ..Shown::default()
            }
        );
    }
}

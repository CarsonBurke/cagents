//! What an automation started by
//! [`When::PullRequestMerged`](super::When::PullRequestMerged) is told about
//! the merge that started it.
//!
//! The daemon's Work board sees a merge: the pull request of a branch checked
//! out in one of a project's worktrees, other than its main checkout, reads
//! as merged on GitHub at the very commit the worktree is at, so the merge
//! carries every commit the worktree has. Each
//! automation that covers the project runs once for it, with the facts below
//! after its own prompt, so a run can decide what to do with the worktree
//! without asking GitHub again.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::Trigger;
use crate::prompt_data::Prompt;

/// Text from GitHub, such as a title, is clipped to this many characters in
/// a run's input.
const MAX_TITLE_CHARS: usize = 200;

/// What a run is told of the merge that started it, before its values.
const MERGED: &str = "A pull request merged. Its worktree is at the commit that merged, so the merge has every commit the worktree has. `uncommitted_changes` says whether the worktree had any when it was last read, and is null when that wasn't read.";

/// One merged pull request and the worktree its branch is checked out in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Merge {
    /// The open project the worktree belongs to.
    pub project: PathBuf,
    /// The GitHub repository the pull request is in, as `owner/name`, or
    /// `host/owner/name` off github.com.
    pub repository: String,
    pub number: u64,
    pub title: String,
    pub url: String,
    /// When GitHub says it merged, as RFC 3339.
    pub merged_at: String,
    /// Its merge time, in milliseconds since the Unix epoch.
    pub merged_ms: u64,
    pub worktree: PathBuf,
    /// The checked-out branch, without `refs/heads/`.
    pub branch: String,
    /// Whether the worktree had uncommitted changes when it was last read;
    /// `None` when that is unknown.
    pub uncommitted: Option<bool>,
}

impl Merge {
    /// What tells one automation's runs this merge apart from every other: a
    /// merge starts each automation once, whatever its worktree or edits.
    pub fn occurrence(&self) -> String {
        occurrence(&self.repository, self.number)
    }

    pub fn trigger(&self, request: Uuid) -> Trigger {
        Trigger::PullRequestMerged {
            request,
            repository: self.repository.clone(),
            number: self.number,
        }
    }

    /// What a run is told, after the automation's own prompt.
    pub fn input(&self) -> String {
        let title: String = self.title.chars().take(MAX_TITLE_CHARS).collect();
        let mut prompt = Prompt::for_trigger(MERGED);
        prompt.data([
            ("pull_request", self.number.into()),
            ("repository", self.repository.as_str().into()),
            ("title", title.into()),
            ("url", self.url.as_str().into()),
            ("merged_at", self.merged_at.as_str().into()),
            ("project", self.project.to_string_lossy().into()),
            ("worktree", self.worktree.to_string_lossy().into()),
            ("branch", self.branch.as_str().into()),
            ("uncommitted_changes", self.uncommitted.into()),
        ]);
        prompt.finish()
    }
}

/// The occurrence key of pull request `number` of `repository` merging.
pub fn occurrence(repository: &str, number: u64) -> String {
    format!("merged:{}#{number}", repository.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt_data::{HOSTILE, split};

    fn merge() -> Merge {
        Merge {
            project: "/repo".into(),
            repository: "Owner/Code".into(),
            number: 42,
            title: "Fix\nthe thing".into(),
            url: "https://github.com/Owner/Code/pull/42".into(),
            merged_at: "2026-12-01T10:00:00Z".into(),
            merged_ms: 1,
            worktree: "/repo/.worktrees/fix".into(),
            branch: "fix".into(),
            uncommitted: Some(false),
        }
    }

    #[test]
    fn a_merge_is_one_occurrence_whatever_its_worktree_or_letter_case() {
        let first = merge();
        let other_worktree = Merge {
            worktree: "/elsewhere".into(),
            repository: "owner/code".into(),
            ..merge()
        };
        assert_eq!(first.occurrence(), other_worktree.occurrence());
        assert_ne!(
            first.occurrence(),
            Merge {
                number: 43,
                ..merge()
            }
            .occurrence()
        );
    }

    #[test]
    fn a_run_is_given_the_merge_as_data() {
        let (_, values) = split(&merge().input());
        assert_eq!(
            values,
            [serde_json::json!({
                "pull_request": 42,
                "repository": "Owner/Code",
                "title": "Fix\nthe thing",
                "url": "https://github.com/Owner/Code/pull/42",
                "merged_at": "2026-12-01T10:00:00Z",
                "project": "/repo",
                "worktree": "/repo/.worktrees/fix",
                "branch": "fix",
                "uncommitted_changes": false,
            })]
        );
        let long = Merge {
            title: "x".repeat(1_000),
            uncommitted: None,
            ..merge()
        }
        .input();
        assert!(!long.contains(&"x".repeat(MAX_TITLE_CHARS + 1)));
        assert_eq!(
            split(&long).1[0]["uncommitted_changes"],
            serde_json::Value::Null
        );
    }

    #[test]
    fn nothing_a_merge_says_changes_what_the_run_is_told_to_do() {
        let (words, _) = split(&merge().input());
        for hostile in HOSTILE {
            let text = || (*hostile).to_owned();
            let (told, values) = split(
                &Merge {
                    project: text().into(),
                    repository: text(),
                    number: 42,
                    title: text(),
                    url: text(),
                    merged_at: text(),
                    merged_ms: 1,
                    worktree: text().into(),
                    branch: text(),
                    uncommitted: Some(true),
                }
                .input(),
            );
            assert_eq!(told, words, "{hostile:?}");
            for name in [
                "project",
                "repository",
                "title",
                "url",
                "merged_at",
                "worktree",
                "branch",
            ] {
                assert_eq!(values[0][name], **hostile, "{name}");
            }
        }
    }
}

//! What a run started by [`When::NewCandidates`](super::When::NewCandidates)
//! is told of the candidates that are new.
//!
//! A branch or pull request is new once it enters the Candidates list after
//! the trigger was added or turned on. One that only changed since isn't new
//! again. The daemon remembers which of them it gave to a run of each trigger,
//! so those that appear during a run go to the next one together, and those of
//! a run that never started stay new.

use std::path::PathBuf;

use serde_json::{Value, json};

use crate::prompt_data::Prompt;

/// How many candidates one run is told of. More go to the runs after it.
pub const MAX_AT_ONCE: usize = 50;

/// Text such as a title is clipped to this many characters in a run's input.
const MAX_TITLE_CHARS: usize = 200;

/// What a run is told before the candidates.
const NEW: &str = "New candidates, oldest first. `worktree`, `pull_request` and `filed_by` are null for one that has none.";

/// A branch or pull request that is new among the candidates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCandidate {
    /// The open project it belongs to.
    pub project: PathBuf,
    pub title: String,
    /// Its branch, or `None` for a worktree that has none checked out.
    pub branch: Option<String>,
    pub worktree: Option<PathBuf>,
    /// The address of its open pull request.
    pub pull_request: Option<String>,
    /// The agent that filed it, by its title or its provider.
    pub filed_by: Option<String>,
}

impl NewCandidate {
    fn value(&self) -> Value {
        let clipped = |text: &str| text.chars().take(MAX_TITLE_CHARS).collect::<String>();
        json!({
            "title": clipped(&self.title),
            "project": self.project.to_string_lossy(),
            "branch": self.branch,
            "worktree": self.worktree.as_ref().map(|path| path.to_string_lossy()),
            "pull_request": self.pull_request,
            "filed_by": self.filed_by.as_deref().map(clipped),
        })
    }
}

/// What a run is told of `candidates`, after the automation's own prompt.
pub fn input(candidates: &[NewCandidate]) -> String {
    let mut prompt = Prompt::for_trigger(NEW);
    prompt.data([(
        "candidates",
        candidates.iter().map(NewCandidate::value).collect(),
    )]);
    prompt.finish()
}

/// What started a run given `count` of them, as its history names it.
pub fn source(count: usize) -> String {
    match count {
        1 => "1 new candidate".into(),
        _ => format!("{count} new candidates"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt_data::{HOSTILE, split};

    fn candidate(text: &str) -> NewCandidate {
        NewCandidate {
            project: text.into(),
            title: text.into(),
            branch: Some(text.into()),
            worktree: Some(text.into()),
            pull_request: Some(text.into()),
            filed_by: Some(text.into()),
        }
    }

    #[test]
    fn a_run_is_given_every_new_candidate_as_data() {
        let bare = NewCandidate {
            project: "/repo/.git".into(),
            title: "fix/login".into(),
            branch: Some("fix/login".into()),
            worktree: None,
            pull_request: None,
            filed_by: None,
        };
        let long = NewCandidate {
            title: "x".repeat(1_000),
            ..bare.clone()
        };
        let (_, values) = split(&input(&[bare, long]));
        let candidates = values[0]["candidates"].as_array().unwrap();
        assert_eq!(
            candidates[0],
            json!({
                "title": "fix/login",
                "project": "/repo/.git",
                "branch": "fix/login",
                "worktree": null,
                "pull_request": null,
                "filed_by": null,
            })
        );
        assert_eq!(candidates[1]["title"], "x".repeat(MAX_TITLE_CHARS));
    }

    #[test]
    fn nothing_a_candidate_says_changes_what_the_run_is_told_to_do() {
        let (words, _) = split(&input(&[candidate("plain")]));
        for hostile in HOSTILE {
            let (told, values) = split(&input(&[candidate(hostile)]));
            assert_eq!(told, words, "{hostile:?}");
            let said = values[0]["candidates"][0].as_object().unwrap();
            assert!(said.values().all(|value| value == hostile), "{hostile:?}");
        }
    }
}

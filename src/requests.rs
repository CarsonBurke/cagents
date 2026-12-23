//! What a person asked an agent for, from asking to its end.
//!
//! One request is one row in Work, titled with the person's words: a pull
//! request its agent opens joins that row. A thing the person noticed is a
//! request of its own, and a batch is an ordered list of them. The daemon
//! keeps requests and starts their agents. How an agent is launched and any
//! pictures are kept beside the request, by its ID.
//!
//! Requests travel as JSON in named operations, so a field added here needs a
//! default, and a word added later reads as `Unknown`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{github_identity::PullRequestKey, model::AgentId};

/// Made by whoever asks, before they send it. At most one agent ever starts
/// for an ID, so a request whose answer was lost can be sent again, and one
/// that a restart cut short can be taken up again.
pub type RequestId = Uuid;

/// What a person asked for, and what became of asking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub id: RequestId,
    /// The project's repository key, as the Work board has it.
    pub project: PathBuf,
    /// Only what the person wrote.
    pub words: String,
    /// The sentence the goal adds to their words, which they were shown
    /// before they sent it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<String>,
    pub goal: Goal,
    /// The issue or pull request it is about, where it is about one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<Subject>,
    /// The agent that works on it. Written down before that agent is started,
    /// so having one doesn't mean that it ever ran: `start` says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentId>,
    pub start: Start,
    pub asked_at_unix_ms: u64,
    /// When the person last looked at its result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen_at_unix_ms: Option<u64>,
}

/// How far an agent may go without the person, from the least to the most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Goal {
    /// It answers, and changes nothing.
    Answer,
    /// It shows how something would look.
    Mockup,
    DraftPullRequest,
    /// Its pull request is ready to merge, which the person does. Only a
    /// batch offers this.
    Ready,
    /// Its pull request is merged. The agent merges it; cagents never does.
    Landed,
    /// This version does not know the word, so it starts nothing for it.
    #[serde(other)]
    Unknown,
}

/// An issue or a pull request, as the person named it. GitHub numbers both
/// together, so what it says decides which of the two this is.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Subject {
    Issue(PullRequestKey),
    PullRequest(PullRequestKey),
}

/// What became of starting a request's agent, as the daemon knows it for a
/// fact. What the agent did since is not said here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "is", rename_all = "snake_case")]
pub enum Start {
    /// Not started yet: its turn hasn't come, or no account has usage left.
    Waiting {
        /// When usage is expected to be back, in Unix milliseconds, where that
        /// is what it waits for and the provider says.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<u64>,
    },
    /// Its agent's ID is written down, and whether that agent runs isn't.
    Starting,
    Started,
    /// No agent runs for it, and none will by itself.
    Failed {
        reason: String,
    },
    /// The person stopped it.
    Stopped,
    /// This version does not know the word.
    #[serde(other)]
    Unknown,
}

impl Request {
    /// What its agent is told: the person's words first and unchanged, then
    /// what the goal adds and what it is about. A follow-up repeats it.
    pub fn told(&self) -> String {
        let subject = self.subject.as_ref().map(Subject::named);
        let parts = [
            Some(self.words.as_str()),
            self.added.as_deref(),
            subject.as_deref(),
        ];
        parts
            .into_iter()
            .flatten()
            .filter(|part| !part.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// Whether the person has yet to look at a result that came at
    /// `result_at_unix_ms`. A later result asks for another look.
    pub fn awaits_look(&self, result_at_unix_ms: u64) -> bool {
        self.goal.ends_with_a_look()
            && self
                .seen_at_unix_ms
                .is_none_or(|seen| seen < result_at_unix_ms)
    }
}

impl Goal {
    /// Whether what the agent leaves when it rests is the result, which waits
    /// for the person to look at it.
    pub const fn ends_with_a_look(self) -> bool {
        matches!(self, Self::Answer | Self::Mockup | Self::DraftPullRequest)
    }
}

impl Subject {
    /// The repository and number, which name one thing only.
    pub const fn key(&self) -> &PullRequestKey {
        match self {
            Self::Issue(key) | Self::PullRequest(key) => key,
        }
    }

    /// The address of its page.
    pub fn url(&self) -> String {
        match self {
            Self::Issue(key) => key.issue_url(),
            Self::PullRequest(key) => key.repository.pull_request_url(key.number),
        }
    }

    /// It in a line, for the agent. Nothing in it is anyone else's text.
    fn named(&self) -> String {
        let kind = match self {
            Self::Issue(_) => "Issue",
            Self::PullRequest(_) => "Pull request",
        };
        format!("{kind} #{}: {}", self.key().number, self.url())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github_identity::GitHubRepoKey;

    fn key(number: u64) -> PullRequestKey {
        let repository = GitHubRepoKey::new("github.com", None, "acme", "app").unwrap();
        PullRequestKey::new(repository, number).unwrap()
    }

    fn request() -> Request {
        Request {
            id: Uuid::from_u128(1),
            project: "/app/.git".into(),
            words: "Fix this".into(),
            added: None,
            goal: Goal::Ready,
            subject: Some(Subject::Issue(key(812))),
            agent: None,
            start: Start::Waiting { until: None },
            asked_at_unix_ms: 4,
            seen_at_unix_ms: None,
        }
    }

    /// Daemons and clients of other versions exchange these: a field can be
    /// added, but what is here keeps its name and meaning.
    #[test]
    fn a_request_keeps_its_json() {
        let json = serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000001",
            "project": "/app/.git",
            "words": "Fix this",
            "goal": "ready",
            "subject": {"issue": {
                "repository": {
                    "host": "github.com", "port": null, "owner": "acme", "name": "app"
                },
                "number": 812
            }},
            "start": {"is": "waiting"},
            "asked_at_unix_ms": 4
        });
        assert_eq!(serde_json::to_value(request()).unwrap(), json);
        assert_eq!(serde_json::from_value::<Request>(json).unwrap(), request());
    }

    #[test]
    fn words_keep_their_json_and_one_added_later_is_unknown() {
        for (goal, json) in [
            (Goal::Answer, "answer"),
            (Goal::Mockup, "mockup"),
            (Goal::DraftPullRequest, "draft_pull_request"),
            (Goal::Ready, "ready"),
            (Goal::Landed, "landed"),
        ] {
            assert_eq!(serde_json::to_value(goal).unwrap(), json);
            assert_eq!(serde_json::from_value::<Goal>(json.into()).unwrap(), goal);
        }
        assert_eq!(
            serde_json::from_value::<Goal>("deployed".into()).unwrap(),
            Goal::Unknown
        );
        for (start, json) in [
            (
                Start::Waiting { until: Some(9) },
                serde_json::json!({"is": "waiting", "until": 9}),
            ),
            (Start::Starting, serde_json::json!({"is": "starting"})),
            (Start::Started, serde_json::json!({"is": "started"})),
            (
                Start::Failed {
                    reason: "Signed out".into(),
                },
                serde_json::json!({"is": "failed", "reason": "Signed out"}),
            ),
            (Start::Stopped, serde_json::json!({"is": "stopped"})),
        ] {
            assert_eq!(serde_json::to_value(&start).unwrap(), json);
            assert_eq!(serde_json::from_value::<Start>(json).unwrap(), start);
        }
        let later = serde_json::json!({"is": "added_later", "why": {"any": 1}});
        assert_eq!(
            serde_json::from_value::<Start>(later).unwrap(),
            Start::Unknown
        );
    }

    #[test]
    fn an_agent_gets_the_persons_words_first_and_then_what_was_added() {
        let mut request = request();
        assert_eq!(
            request.told(),
            "Fix this\n\nIssue #812: https://github.com/acme/app/issues/812"
        );
        request.added = Some("Open a draft pull request.".into());
        request.subject = Some(Subject::PullRequest(key(840)));
        assert_eq!(
            request.told(),
            "Fix this\n\nOpen a draft pull request.\n\n\
             Pull request #840: https://github.com/acme/app/pull/840"
        );
        request.added = None;
        request.subject = None;
        assert_eq!(request.told(), "Fix this");
    }

    #[test]
    fn a_result_waits_until_the_person_looked_at_the_latest() {
        let mut request = request();
        // Whether a pull request is ready is for GitHub to say, not a look.
        assert!(!request.awaits_look(10));
        request.goal = Goal::Answer;
        assert!(request.awaits_look(10));
        request.seen_at_unix_ms = Some(10);
        assert!(!request.awaits_look(10));
        assert!(request.awaits_look(11));
    }
}

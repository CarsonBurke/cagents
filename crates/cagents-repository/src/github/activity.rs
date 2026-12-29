//! What happened on a pull request and where it stands, beside its diff: its
//! conversation, every check, and who and what it is linked to.
use super::{authored::context, *};
use crate::work::IssueState;
use std::{collections::HashSet, sync::PoisonError};

/// How much of the timeline one read brings, newest last.
const ENTRIES: usize = 60;

const REVIEWER: &str =
    "requestedReviewer{... on User{login} ... on Bot{login} ... on Mannequin{login}TEAM}";
/// Needs the `read:org` scope, which gh asks for and a token may lack.
const TEAM: &str = " ... on Team{name}";

/// The hosts that refused to name teams, each as the account that asked, which
/// are asked without them since.
static WITHOUT_TEAMS: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

const QUERY: &str = concat!(
    "query CagentsPullRequestActivity($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){number url headRefOid ",
    "labels(first:20){nodes{name color description}} assignees(first:10){nodes{login}} milestone{title} ",
    "reviewRequests(first:20){nodes{REVIEWER}} latestOpinionatedReviews(first:20){nodes{state author{login}}} ",
    "closingIssuesReferences(first:10){nodes{number title url state stateReason updatedAt author{login}}} ",
    "commits(last:1){nodes{commit{statusCheckRollup{contexts(first:100){totalCount pageInfo{hasNextPage endCursor} nodes{",
    context!(),
    "}}}}}} ",
    "timelineItems(last:COUNT,itemTypes:[ISSUE_COMMENT,PULL_REQUEST_REVIEW,PULL_REQUEST_COMMIT,HEAD_REF_FORCE_PUSHED_EVENT,MERGED_EVENT,CLOSED_EVENT,REOPENED_EVENT,READY_FOR_REVIEW_EVENT,CONVERT_TO_DRAFT_EVENT,REVIEW_REQUESTED_EVENT,RENAMED_TITLE_EVENT]){pageInfo{hasPreviousPage} nodes{__typename ",
    "... on IssueComment{id author{login} body createdAt url isMinimized} ",
    "... on PullRequestReview{id author{login} body state submittedAt url isMinimized comments{totalCount}} ",
    "... on PullRequestCommit{commit{oid messageHeadline committedDate author{name user{login}}}} ",
    "... on HeadRefForcePushedEvent{actor{login} createdAt} ",
    "... on MergedEvent{actor{login} createdAt mergeRefName} ",
    "... on ClosedEvent{actor{login} createdAt} ",
    "... on ReopenedEvent{actor{login} createdAt} ",
    "... on ReadyForReviewEvent{actor{login} createdAt} ",
    "... on ConvertToDraftEvent{actor{login} createdAt} ",
    "... on ReviewRequestedEvent{actor{login} createdAt REVIEWER} ",
    "... on RenamedTitleEvent{actor{login} createdAt currentTitle}",
    "}}}}}"
);

/// Read apart from the review itself, which doesn't wait for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestActivity {
    /// The commit the checks are of.
    pub head_oid: String,
    pub labels: Vec<GitHubLabel>,
    pub assignees: Vec<String>,
    pub milestone: Option<String>,
    /// Who was asked or answered, each once.
    pub reviewers: Vec<Reviewer>,
    /// The issues that merging it closes.
    pub closes: Vec<Issue>,
    /// Every check of its head, less each a later run replaced.
    pub checks: Vec<PullRequestCheck>,
    /// How many more checks there are than were listed.
    pub unlisted_checks: usize,
    /// Oldest first.
    pub entries: Vec<ActivityEntry>,
    /// Whether more happened before the first entry.
    pub earlier: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reviewer {
    /// `None` for a team whose name the account may not read.
    pub name: Option<String>,
    pub answer: ReviewerAnswer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewerAnswer {
    /// Asked, and yet to answer.
    Waiting,
    Approved,
    ChangesRequested,
    /// Another answer, such as one dismissed since.
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityEntry {
    /// Whose doing it was. `None` for an account since deleted.
    pub by: Option<String>,
    /// When, as GitHub writes it.
    pub at: String,
    pub what: Happened,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum Happened {
    Commented {
        id: String,
        body: String,
        url: String,
        /// Someone hid it on GitHub, as spam or as out of date.
        hidden: bool,
    },
    Reviewed {
        id: String,
        /// `APPROVED`, `CHANGES_REQUESTED`, `COMMENTED` or `DISMISSED`.
        state: RemoteValue,
        body: String,
        url: String,
        /// How many comments on the changes came with it.
        comments: usize,
        hidden: bool,
    },
    Committed {
        oid: String,
        headline: String,
    },
    ForcePushed,
    Merged {
        into: String,
    },
    Closed {
        /// What an issue was closed as, if GitHub says.
        #[serde(default)]
        state: Option<IssueState>,
    },
    Reopened,
    Readied,
    Drafted,
    /// Asked `reviewer` for a review; `None` for a team that can't be named.
    Requested {
        reviewer: Option<String>,
    },
    Renamed {
        to: String,
    },
    /// Something a newer version on another computer knows of.
    #[serde(other)]
    Unknown,
}

pub(super) fn text(node: &serde_json::Value, pointer: &str) -> Option<String> {
    node.pointer(pointer)?.as_str().map(str::to_owned)
}

pub(super) fn nodes<'a>(
    of: &'a serde_json::Value,
    pointer: &str,
) -> impl Iterator<Item = &'a serde_json::Value> {
    of.pointer(pointer)
        .and_then(|connection| connection.get("nodes"))
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter(|node| !node.is_null())
}

fn reviewer(node: &serde_json::Value) -> Option<String> {
    text(node, "/requestedReviewer/login").or_else(|| text(node, "/requestedReviewer/name"))
}

impl ActivityEntry {
    /// `None` for what isn't to be shown: a review still being written, or
    /// something that wasn't asked for.
    pub(super) fn decode(node: &serde_json::Value) -> Option<Self> {
        let hidden = node["isMinimized"].as_bool().unwrap_or_default();
        let (mut by, mut at) = ("/actor/login", "/createdAt");
        let what = match node["__typename"].as_str()? {
            "IssueComment" => {
                by = "/author/login";
                Happened::Commented {
                    id: text(node, "/id")?,
                    body: text(node, "/body")?,
                    url: text(node, "/url")?,
                    hidden,
                }
            }
            "PullRequestReview" => {
                (by, at) = ("/author/login", "/submittedAt");
                let state = text(node, "/state").filter(|state| state != "PENDING")?;
                Happened::Reviewed {
                    id: text(node, "/id")?,
                    state: RemoteValue(state),
                    body: text(node, "/body")?,
                    url: text(node, "/url")?,
                    comments: node
                        .pointer("/comments/totalCount")
                        .and_then(serde_json::Value::as_u64)
                        .and_then(|count| usize::try_from(count).ok())
                        .unwrap_or_default(),
                    hidden,
                }
            }
            "PullRequestCommit" => {
                by = "/commit/author/user/login";
                if node.pointer("/commit/author/user/login").is_none() {
                    by = "/commit/author/name";
                }
                at = "/commit/committedDate";
                Happened::Committed {
                    oid: text(node, "/commit/oid")?,
                    headline: text(node, "/commit/messageHeadline")?,
                }
            }
            "HeadRefForcePushedEvent" => Happened::ForcePushed,
            "MergedEvent" => Happened::Merged {
                into: text(node, "/mergeRefName")?,
            },
            "ClosedEvent" => Happened::Closed {
                state: node["stateReason"]
                    .as_str()
                    .and_then(|reason| IssueState::of_github("CLOSED", Some(reason))),
            },
            "ReopenedEvent" => Happened::Reopened,
            "ReadyForReviewEvent" => Happened::Readied,
            "ConvertToDraftEvent" => Happened::Drafted,
            "ReviewRequestedEvent" => Happened::Requested {
                reviewer: reviewer(node),
            },
            "RenamedTitleEvent" => Happened::Renamed {
                to: text(node, "/currentTitle")?,
            },
            _ => return None,
        };
        Some(Self {
            by: text(node, by),
            at: text(node, at)?,
            what,
        })
    }
}

impl PullRequestActivity {
    fn decode(pr: &serde_json::Value) -> Result<Self, GitHubError> {
        let unreadable =
            || GitHubError::Inspection("GitHub returned no pull request activity.".into());
        let link = text(pr, "/url")
            .and_then(|url| Url::parse(&url).ok())
            .ok_or_else(unreadable)?;
        let contexts = pr.pointer("/commits/nodes/0/commit/statusCheckRollup/contexts");
        let mut listed = 0;
        let checks = contexts
            .into_iter()
            .flat_map(|contexts| nodes(contexts, ""))
            .filter_map(|context| {
                listed += 1;
                let mut context = context.clone();
                authored::name_workflow(&mut context);
                let check: PullRequestCheckRollup = serde_json::from_value(context).ok()?;
                Some(check.summary(&link))
            })
            .collect::<Vec<_>>();
        let total = contexts
            .and_then(|contexts| contexts["totalCount"].as_u64())
            .and_then(|total| usize::try_from(total).ok())
            .unwrap_or_default();

        let mut reviewers = nodes(pr, "/reviewRequests")
            .map(|request| Reviewer {
                name: reviewer(request),
                answer: ReviewerAnswer::Waiting,
            })
            .collect::<Vec<_>>();
        for review in nodes(pr, "/latestOpinionatedReviews") {
            let Some(name) = text(review, "/author/login") else {
                continue;
            };
            // One asked again has yet to answer what is there now.
            if reviewers
                .iter()
                .any(|known| known.name.as_ref() == Some(&name))
            {
                continue;
            }
            let answer = match review["state"].as_str() {
                Some("APPROVED") => ReviewerAnswer::Approved,
                Some("CHANGES_REQUESTED") => ReviewerAnswer::ChangesRequested,
                _ => continue,
            };
            reviewers.push(Reviewer {
                name: Some(name),
                answer,
            });
        }

        Ok(Self {
            head_oid: text(pr, "/headRefOid").ok_or_else(unreadable)?,
            labels: nodes(pr, "/labels")
                .filter_map(|label| GitHubLabel::deserialize(label).ok())
                .collect(),
            assignees: nodes(pr, "/assignees")
                .filter_map(|assignee| text(assignee, "/login"))
                .collect(),
            milestone: text(pr, "/milestone/title"),
            reviewers,
            closes: nodes(pr, "/closingIssuesReferences")
                .filter_map(Issue::decode)
                .collect(),
            checks: without_replaced(checks),
            unlisted_checks: total.saturating_sub(listed),
            entries: nodes(pr, "/timelineItems")
                .filter_map(ActivityEntry::decode)
                .collect(),
            earlier: pr
                .pointer("/timelineItems/pageInfo/hasPreviousPage")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or_default(),
        })
    }
}

impl<E: ProcessExecutor> GitHubService<E> {
    pub(super) fn pull_request_activity(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestActivity, GitHubError> {
        key.validate()?;
        let read = |team: &str| {
            let query = QUERY
                .replace("REVIEWER", REVIEWER)
                .replace("TEAM", team)
                .replace("COUNT", &ENTRIES.to_string());
            self.graphql(
                &key.repository,
                &query,
                Self::pull_request_variables(key),
                cancellation,
            )
        };
        let without_teams = || WITHOUT_TEAMS.lock().unwrap_or_else(PoisonError::into_inner);
        let host = polling::budget_key(&key.repository.authority());
        let names_teams = !without_teams().contains(&host);
        let mut data = match read(if names_teams { TEAM } else { "" }) {
            Err(error) if names_teams && error.reported_detail().contains("read:org") => {
                without_teams().insert(host);
                read("")
            }
            read => read,
        }?;
        let mut pull_request = data
            .pointer_mut("/repository/pullRequest")
            .map(serde_json::Value::take)
            .unwrap_or_default();
        // Those that can't be read are counted as unlisted.
        let _ = self.read_more_checks(&key.repository, &mut pull_request, None, cancellation);
        PullRequestActivity::decode(&pull_request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn actor(login: &str) -> serde_json::Value {
        serde_json::json!({"login": login})
    }

    fn pull_request() -> serde_json::Value {
        let run = |conclusion: &str, run: u64| {
            serde_json::json!({"__typename":"CheckRun","name":"build","status":"COMPLETED","conclusion":conclusion,
                "detailsUrl":format!("https://github.com/o/r/actions/runs/{run}/job/1"),
                "startedAt":"2026-10-14T00:00:00Z","completedAt":"2026-10-14T00:02:05Z",
                "checkSuite":{"workflowRun":{"event":"pull_request","workflow":{"databaseId":7,"name":"CI"}}}})
        };
        serde_json::json!({
            "url":"https://github.com/o/r/pull/1","headRefOid":"a".repeat(40),
            "labels":{"nodes":[{"name":"bug","color":"d73a4a","description":null}]},
            "assignees":{"nodes":[actor("ann")]},"milestone":null,
            "reviewRequests":{"nodes":[{"requestedReviewer":actor("ben")},{"requestedReviewer":null}]},
            "latestOpinionatedReviews":{"nodes":[
                {"state":"APPROVED","author":actor("cat")},{"state":"CHANGES_REQUESTED","author":actor("ben")},
                {"state":"DISMISSED","author":actor("dan")}]},
            "closingIssuesReferences":{"nodes":[{"number":9,"title":"It breaks","url":"https://github.com/o/r/issues/9","state":"OPEN","stateReason":null}]},
            "commits":{"nodes":[{"commit":{"statusCheckRollup":{"contexts":{"totalCount":5,"nodes":[
                run("CANCELLED", 1), run("SUCCESS", 2),
                {"__typename":"StatusContext","context":"deploy","state":"PENDING","targetUrl":null,"createdAt":"2026-10-14T00:00:00Z"}]}}}}]},
            "timelineItems":{"pageInfo":{"hasPreviousPage":true},"nodes":[
                {"__typename":"PullRequestCommit","commit":{"oid":"b".repeat(40),"messageHeadline":"fix it","committedDate":"2026-10-13T00:00:00Z","author":{"name":"Ann","user":null}}},
                {"__typename":"PullRequestCommit","commit":{"oid":"c".repeat(40),"messageHeadline":"again","committedDate":"2026-10-13T00:00:00Z","author":{"name":"Ann","user":actor("ann")}}},
                {"__typename":"IssueComment","id":"IC_1","author":null,"body":"Why?","createdAt":"2026-10-13T01:00:00Z","url":"https://github.com/o/r/pull/1#issuecomment-1","isMinimized":false},
                {"__typename":"PullRequestReview","id":"PRR_1","author":actor("me"),"body":"","state":"PENDING","submittedAt":null,"url":"https://github.com/o/r/pull/1","isMinimized":false,"comments":{"totalCount":1}},
                {"__typename":"PullRequestReview","id":"PRR_2","author":actor("cat"),"body":"Good","state":"APPROVED","submittedAt":"2026-10-13T02:00:00Z","url":"https://github.com/o/r/pull/1","isMinimized":false,"comments":{"totalCount":2}},
                {"__typename":"ReviewRequestedEvent","actor":actor("ann"),"createdAt":"2026-10-13T03:00:00Z","requestedReviewer":null},
                {"__typename":"SomethingNew"}]}
        })
    }

    #[test]
    fn activity_reads_the_conversation_the_checks_and_what_it_is_linked_to() {
        let read = PullRequestActivity::decode(&pull_request()).unwrap();
        assert_eq!(
            read.reviewers
                .iter()
                .map(|reviewer| (reviewer.name.as_deref(), reviewer.answer))
                .collect::<Vec<_>>(),
            [
                // Asked again since asking for changes.
                (Some("ben"), ReviewerAnswer::Waiting),
                (None, ReviewerAnswer::Waiting),
                (Some("cat"), ReviewerAnswer::Approved),
            ]
        );
        assert_eq!(read.closes[0].number, 9);
        assert_eq!(read.labels[0].name, "bug");
        // The cancelled run was replaced, and is neither shown nor unlisted.
        assert_eq!(
            read.checks
                .iter()
                .map(|check| (check.name.as_str(), check.state.0.as_str()))
                .collect::<Vec<_>>(),
            [("build", "SUCCESS"), ("deploy", "PENDING")]
        );
        assert_eq!(read.unlisted_checks, 2);
        assert!(read.earlier);
        assert_eq!(
            read.entries
                .iter()
                .map(|entry| entry.by.as_deref())
                .collect::<Vec<_>>(),
            [Some("Ann"), Some("ann"), None, Some("cat"), Some("ann")],
            "the review still being written is left out"
        );
        assert!(matches!(
            &read.entries[3].what,
            Happened::Reviewed { comments: 2, body, .. } if body == "Good"
        ));
    }

    #[test]
    fn activity_a_newer_version_added_to_is_still_read() {
        let entry: ActivityEntry = serde_json::from_value(serde_json::json!({
            "by":"ann","at":"2026-10-13T00:00:00Z","what":{"kind":"Transferred","to":"elsewhere"}
        }))
        .unwrap();
        assert_eq!(entry.what, Happened::Unknown);
    }

    #[test]
    fn activity_of_no_pull_request_is_an_error_rather_than_an_empty_one() {
        assert!(PullRequestActivity::decode(&serde_json::Value::Null).is_err());
    }
}

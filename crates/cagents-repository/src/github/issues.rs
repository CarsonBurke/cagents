//! A repository's issues: a page of them, a search among them, one with its
//! conversation, and closing or reopening it. A comment on one goes through
//! [`GitHubReviewApi::add_comment`], which takes an issue's ID as it does a
//! pull request's.
use super::activity::{nodes, text};
use super::*;
use crate::work::IssueState;

/// How many issues one page lists, as many as a page of pull requests.
const PAGE: usize = 50;
/// How much of an issue's timeline one read brings, newest last.
const ENTRIES: usize = 60;

const ROW: &str =
    "number title url state stateReason createdAt updatedAt author{login} comments{totalCount}";

const TIMELINE: &str = concat!(
    "timelineItems(last:COUNT,itemTypes:[ISSUE_COMMENT,CLOSED_EVENT,REOPENED_EVENT,RENAMED_TITLE_EVENT]){pageInfo{hasPreviousPage} nodes{__typename ",
    "... on IssueComment{id author{login} body createdAt url isMinimized} ",
    "... on ClosedEvent{actor{login} createdAt stateReason} ",
    "... on ReopenedEvent{actor{login} createdAt} ",
    "... on RenamedTitleEvent{actor{login} createdAt currentTitle}",
    "}}"
);

/// An issue as a list shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListedIssue {
    pub issue: Issue,
    /// When it was opened, as GitHub writes it.
    pub opened_at: String,
    pub comments: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssuePage {
    pub issues: Vec<ListedIssue>,
    pub next_cursor: Option<String>,
}

/// An issue with what was said on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueDetail {
    /// What a change to it names.
    pub id: String,
    pub issue: Issue,
    pub body: String,
    /// When it was opened, as GitHub writes it.
    pub opened_at: String,
    pub labels: Vec<GitHubLabel>,
    pub assignees: Vec<String>,
    pub milestone: Option<String>,
    /// The account that read it, which a comment is posted as.
    pub viewer: String,
    /// Whether that account may close and reopen it.
    pub can_change_state: bool,
    /// Whether it is locked to that account, which then can't comment.
    pub locked: bool,
    /// How many there are in all.
    pub comments: usize,
    /// Oldest first.
    pub entries: Vec<ActivityEntry>,
    /// Whether more happened before the first entry.
    pub earlier: bool,
}

fn labels(node: &serde_json::Value) -> Vec<GitHubLabel> {
    nodes(node, "/labels")
        .filter_map(|label| GitHubLabel::deserialize(label).ok())
        .collect()
}

fn comments(node: &serde_json::Value) -> usize {
    node.pointer("/comments/totalCount")
        .and_then(serde_json::Value::as_u64)
        .and_then(|count| usize::try_from(count).ok())
        .unwrap_or_default()
}

impl ListedIssue {
    /// `None` for one in a state this build doesn't know.
    fn decode(node: &serde_json::Value) -> Option<Self> {
        Some(Self {
            issue: Issue::decode(node)?,
            opened_at: text(node, "/createdAt")?,
            comments: comments(node),
        })
    }
}

impl IssuePage {
    fn decode(
        connection: Option<&serde_json::Value>,
        cursor: Option<&str>,
    ) -> Result<Self, GitHubError> {
        let connection: Connection<serde_json::Value> = decode_value(
            connection
                .filter(|connection| !connection.is_null())
                .ok_or_else(|| {
                    GitHubError::Inspection("GitHub returned no page of issues.".into())
                })?,
        )?;
        Ok(Self {
            next_cursor: connection
                .page_info
                .has_next_page
                .then(|| next_cursor(&connection.page_info, cursor))
                .transpose()?,
            issues: connection
                .nodes
                .iter()
                .filter_map(ListedIssue::decode)
                .collect(),
        })
    }
}

impl IssueDetail {
    fn decode(data: &serde_json::Value) -> Option<Self> {
        let node = data.pointer("/repository/issueOrPullRequest")?;
        let is = |field: &str| node[field].as_bool().unwrap_or_default();
        let issue = Issue::decode(node)?;
        // Who opened an issue may close it, and not reopen it once a
        // maintainer closed it.
        let changes_with = match issue.state {
            IssueState::Open => "viewerCanClose",
            _ => "viewerCanReopen",
        };
        Some(Self {
            id: text(node, "/id")?,
            body: text(node, "/body")?,
            opened_at: text(node, "/createdAt")?,
            labels: labels(node),
            assignees: nodes(node, "/assignees")
                .filter_map(|assignee| text(assignee, "/login"))
                .collect(),
            milestone: text(node, "/milestone/title"),
            viewer: text(data, "/viewer/login")?,
            can_change_state: is(changes_with),
            comments: comments(node),
            issue,
            // Who may write to the repository may still comment.
            locked: is("locked")
                && !matches!(
                    data.pointer("/repository/viewerPermission")
                        .and_then(serde_json::Value::as_str),
                    Some("ADMIN" | "MAINTAIN" | "WRITE" | "TRIAGE")
                ),
            entries: nodes(node, "/timelineItems")
                .filter_map(ActivityEntry::decode)
                .collect(),
            earlier: node
                .pointer("/timelineItems/pageInfo/hasPreviousPage")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or_default(),
        })
    }
}

impl<E: ProcessExecutor> GitHubService<E> {
    /// The issues of `repository` that are open, or those that are closed, the
    /// newest first. With words in `search`, those that match them.
    pub(super) fn issues_page(
        &self,
        repository: &GitHubRepoKey,
        open: bool,
        search: &str,
        cursor: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<IssuePage, GitHubError> {
        repository.validate()?;
        let mut variables: Vec<(&str, GraphQlValue)> = Vec::new();
        if let Some(cursor) = cursor {
            variables.push(("cursor", cursor.into()));
        }
        let (query, connection) = if search.trim().is_empty() {
            variables.push(("owner", repository.owner.as_str().into()));
            variables.push(("name", repository.name.as_str().into()));
            let state = if open { "OPEN" } else { "CLOSED" };
            // Nothing is ever taken out of creation order, so a page can't
            // skip an issue that is touched while the list is read.
            (
                format!(
                    "query CagentsIssues($owner:String!,$name:String!,$cursor:String){{repository(owner:$owner,name:$name){{issues(first:{PAGE},after:$cursor,states:{state},orderBy:{{field:CREATED_AT,direction:DESC}}){{nodes{{{ROW}}} pageInfo{{hasNextPage endCursor}}}}}}}}"
                ),
                "/repository/issues",
            )
        } else {
            let is = if open {
                "is:issue is:open"
            } else {
                "is:issue is:closed"
            };
            let Some(search) = review_actions::search_among(repository, search, is) else {
                return Ok(IssuePage {
                    issues: Vec::new(),
                    next_cursor: None,
                });
            };
            variables.push(("searchText", search.into()));
            (
                format!(
                    "query CagentsIssueSearch($searchText:String!,$cursor:String){{search(type:ISSUE,query:$searchText,first:{PAGE},after:$cursor){{nodes{{... on Issue{{{ROW}}}}} pageInfo{{hasNextPage endCursor}}}}}}"
                ),
                "/search",
            )
        };
        let data = self.graphql(repository, &query, variables, cancellation)?;
        IssuePage::decode(data.pointer(connection), cursor)
    }

    /// The issue `number`, or `None` where that is a pull request's number:
    /// GitHub numbers both together, and a link to either may say `issues`.
    pub(super) fn issue_detail(
        &self,
        repository: &GitHubRepoKey,
        number: u64,
        cancellation: &CancellationToken,
    ) -> Result<Option<IssueDetail>, GitHubError> {
        repository.validate()?;
        let query = format!(
            "query CagentsIssue($owner:String!,$name:String!,$number:Int!){{viewer{{login}} repository(owner:$owner,name:$name){{viewerPermission issueOrPullRequest(number:$number){{__typename ... on Issue{{id body locked viewerCanClose viewerCanReopen {ROW} labels(first:20){{nodes{{name color description}}}} assignees(first:10){{nodes{{login}}}} milestone{{title}} {TIMELINE}}}}}}}}}"
        )
        .replace("COUNT", &ENTRIES.to_string());
        let data = self.graphql(
            repository,
            &query,
            vec![
                ("owner", repository.owner.as_str().into()),
                ("name", repository.name.as_str().into()),
                ("number", number.into()),
            ],
            cancellation,
        )?;
        if data
            .pointer("/repository/issueOrPullRequest/__typename")
            .and_then(serde_json::Value::as_str)
            == Some("PullRequest")
        {
            return Ok(None);
        }
        IssueDetail::decode(&data)
            .map(Some)
            .ok_or_else(|| GitHubError::Inspection(format!("GitHub returned no issue #{number}.")))
    }

    /// Closes the issue `id` as completed or as not planned, or reopens it.
    pub(super) fn change_issue_state(
        &self,
        repository: &GitHubRepoKey,
        id: &str,
        state: IssueState,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError> {
        validate_node_id("issue_id", id)?;
        let (mutation, payload) = match state {
            IssueState::Open => (
                "mutation($issue:ID!){reopenIssue(input:{issueId:$issue}){issue{state}}}",
                "/reopenIssue/issue",
            ),
            IssueState::Completed => (
                "mutation($issue:ID!){closeIssue(input:{issueId:$issue,stateReason:COMPLETED}){issue{state}}}",
                "/closeIssue/issue",
            ),
            IssueState::NotPlanned => (
                "mutation($issue:ID!){closeIssue(input:{issueId:$issue,stateReason:NOT_PLANNED}){issue{state}}}",
                "/closeIssue/issue",
            ),
            IssueState::Duplicate => {
                return Err(GitHubError::Inspection(
                    "Closing an issue as a duplicate has to name the other issue.".into(),
                ));
            }
        };
        let outcome = self.mutate(
            repository,
            mutation,
            vec![("issue", id.into())],
            payload,
            cancellation,
        )?;
        Ok(outcome.map(drop))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(number: u64, state: &str) -> serde_json::Value {
        serde_json::json!({"number":number,"title":"It breaks","url":format!("https://github.com/o/r/issues/{number}"),
            "state":state,"stateReason":null,"createdAt":"2026-10-13T00:00:00Z","updatedAt":"2026-10-14T00:00:00Z","author":null,
            "labels":{"nodes":[{"name":"bug","color":"d73a4a","description":null}]},"comments":{"totalCount":2}})
    }

    #[test]
    fn a_page_of_issues_says_where_the_next_one_starts() {
        let page = serde_json::json!({"nodes":[row(9, "OPEN"), {}, row(8, "SOMETHING_NEW")],
            "pageInfo":{"hasNextPage":true,"endCursor":"c2"}});
        let read = IssuePage::decode(Some(&page), Some("c1")).unwrap();
        // A pull request that a search brought, or an unknown state, is skipped.
        assert_eq!(read.issues.len(), 1);
        assert_eq!(read.issues[0].issue.number, 9);
        assert_eq!(read.issues[0].comments, 2);
        assert_eq!(read.issues[0].opened_at, "2026-10-13T00:00:00Z");
        assert_eq!(read.next_cursor.as_deref(), Some("c2"));
        assert!(IssuePage::decode(Some(&page), Some("c2")).is_err());
        assert!(IssuePage::decode(Some(&serde_json::Value::Null), None).is_err());
    }

    #[test]
    fn an_issue_is_read_with_its_conversation() {
        let mut issue = row(9, "OPEN");
        issue.as_object_mut().unwrap().extend(
            serde_json::json!({"id":"I_9","body":"Steps","createdAt":"2026-10-13T00:00:00Z","locked":true,
                "viewerCanClose":true,"viewerCanReopen":true,"assignees":{"nodes":[{"login":"ann"}]},"milestone":{"title":"1.0"},
                "timelineItems":{"pageInfo":{"hasPreviousPage":false},"nodes":[
                    {"__typename":"IssueComment","id":"IC_1","author":{"login":"ben"},"body":"Same here","createdAt":"2026-10-13T01:00:00Z","url":"https://github.com/o/r/issues/9#issuecomment-1","isMinimized":false},
                    {"__typename":"ClosedEvent","actor":{"login":"ann"},"createdAt":"2026-10-13T02:00:00Z","stateReason":"NOT_PLANNED"}]}})
            .as_object()
            .unwrap()
            .clone(),
        );
        let mut data = serde_json::json!({"viewer":{"login":"ann"},"repository":{"viewerPermission":"READ","issueOrPullRequest":issue}});
        let read = IssueDetail::decode(&data).unwrap();
        assert_eq!((read.id.as_str(), read.viewer.as_str()), ("I_9", "ann"));
        assert_eq!(read.assignees, ["ann"]);
        assert_eq!(read.entries.len(), 2);
        assert_eq!(
            read.entries[1].what,
            Happened::Closed {
                state: Some(IssueState::NotPlanned)
            }
        );
        assert_eq!(read.labels[0].name, "bug");
        assert!(read.can_change_state && read.locked);
        assert_eq!(read.comments, 2);
        data["repository"]["issueOrPullRequest"]["viewerCanReopen"] = false.into();
        assert!(IssueDetail::decode(&data).unwrap().can_change_state);
        data["repository"]["issueOrPullRequest"]["state"] = "CLOSED".into();
        assert!(!IssueDetail::decode(&data).unwrap().can_change_state);
        data["repository"]["viewerPermission"] = "WRITE".into();
        assert!(!IssueDetail::decode(&data).unwrap().locked);
        data["repository"]["issueOrPullRequest"] = serde_json::Value::Null;
        assert!(IssueDetail::decode(&data).is_none());
    }
}

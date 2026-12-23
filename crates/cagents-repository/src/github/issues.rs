//! A repository's open issues, for choosing some of them.
//!
//! Each comes with the open pull request that would close it, if one does:
//! somebody already works on it. Pages are read one at a time, newest issue
//! first, so a list can be shown while the rest of it is still being read.
use super::*;

/// The labels read of each issue, enough to find it by one.
const LABELS: usize = 10;
/// The pull requests read of each issue that would close it. One that is open
/// is all that is looked for, and GitHub lists merged ones among them.
const LINKED: usize = 10;

/// An open issue, as a list to choose from shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenIssue {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub labels: Vec<String>,
    /// The open pull request that would close it.
    pub taken_by: Option<LinkedPullRequest>,
}

/// An open pull request that would close an issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedPullRequest {
    pub number: u64,
    pub url: String,
    /// Whose it is, unless that account is gone.
    pub author: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenIssuePage {
    pub issues: Vec<OpenIssue>,
    /// What to ask for the next page with, when there is one.
    pub next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct Nodes<T> {
    nodes: Vec<T>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueConnection {
    nodes: Vec<IssueNode>,
    page_info: PageInfo,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueNode {
    number: u64,
    title: String,
    url: String,
    labels: Option<Nodes<LabelNode>>,
    closed_by_pull_requests_references: Option<Nodes<LinkedNode>>,
}

#[derive(Deserialize)]
struct LabelNode {
    name: String,
}

#[derive(Deserialize)]
struct LinkedNode {
    number: u64,
    url: String,
    state: String,
    author: Option<AuthorNode>,
}

#[derive(Deserialize)]
struct AuthorNode {
    login: String,
}

impl From<IssueNode> for OpenIssue {
    fn from(node: IssueNode) -> Self {
        Self {
            number: node.number,
            title: node.title,
            url: node.url,
            labels: node
                .labels
                .map(|labels| labels.nodes.into_iter().map(|label| label.name).collect())
                .unwrap_or_default(),
            taken_by: node
                .closed_by_pull_requests_references
                .and_then(|linked| {
                    linked
                        .nodes
                        .into_iter()
                        .find(|linked| linked.state == "OPEN")
                })
                .map(|linked| LinkedPullRequest {
                    number: linked.number,
                    url: linked.url,
                    author: linked.author.map(|author| author.login),
                }),
        }
    }
}

impl<E: ProcessExecutor> GitHubService<E> {
    /// Reads a hundred of `repository`'s open issues, newest first, from
    /// `cursor` on.
    pub fn open_issue_page(
        &self,
        repository: &GitHubRepoKey,
        cursor: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<OpenIssuePage, GitHubError> {
        // Ordered by creation, which activity while the pages are read
        // doesn't change, so no issue is skipped or read twice.
        let query = format!(
            "query CagentsOpenIssues($owner:String!,$name:String!,$cursor:String){{repository(owner:$owner,name:$name){{issues(first:100,after:$cursor,states:OPEN,orderBy:{{field:CREATED_AT,direction:DESC}}){{nodes{{number title url labels(first:{LABELS}){{nodes{{name}}}} closedByPullRequestsReferences(first:{LINKED},includeClosedPrs:false){{nodes{{number url state author{{login}}}}}}}} pageInfo{{hasNextPage endCursor}}}}}}}}"
        );
        let mut variables: Vec<(&str, GraphQlValue)> = vec![
            ("owner", repository.owner.as_str().into()),
            ("name", repository.name.as_str().into()),
        ];
        if let Some(cursor) = cursor {
            variables.push(("cursor", cursor.into()));
        }
        let data = self.graphql(repository, &query, variables, cancellation)?;
        let connection: IssueConnection = decode_value(&data["repository"]["issues"])?;
        let next = if connection.page_info.has_next_page {
            Some(next_cursor(&connection.page_info, cursor)?)
        } else {
            None
        };
        Ok(OpenIssuePage {
            issues: connection.nodes.into_iter().map(Into::into).collect(),
            next_cursor: next,
        })
    }
}

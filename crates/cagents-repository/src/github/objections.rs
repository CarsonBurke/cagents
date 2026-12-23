//! Reviews that ask for changes and still stand. GitHub's own verdict on a
//! pull request says nothing of them where no rule asks for a review.
//!
//! One is GitHub's "changes requested", or a comment in the form [`RECORD`]
//! reads, for reviewers who share an account with the author, whom GitHub
//! lets do no more than comment. Either counts only from someone who can push
//! to the repository, since anyone can comment on a public pull request.

use std::sync::LazyLock;

use regex::Regex;

use super::*;

/// What [`GitHubService::standing_objections`] reads of a `pullRequest`, for a
/// query that spreads `...Reviewed` in it.
pub(super) const FRAGMENT: &str = "fragment Reviewed on PullRequest{latestOpinionatedReviews(first:100,writersOnly:true){nodes{id url state author{login} commit{oid}} pageInfo{hasNextPage endCursor}} recorded:reviews(last:100,states:[COMMENTED]){nodes{id url body authorCanPushToRepository viewerDidAuthor commit{oid}} pageInfo{hasPreviousPage startCursor}} history:commits(last:100){nodes{commit{oid}}}}";
const ONLY_REVIEWED: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){...Reviewed}}}";
const OLDER: &str = "query($owner:String!,$name:String!,$number:Int!,$before:String!){repository(owner:$owner,name:$name){pullRequest(number:$number){recorded:reviews(last:100,before:$before,states:[COMMENTED]){nodes{id url body authorCanPushToRepository viewerDidAuthor commit{oid}} pageInfo{hasPreviousPage startCursor}}}}}";

/// A review written down by a reviewer who may only comment: the commit it
/// read, its verdict, and who it is by. One of only the change since another
/// commit names that, and an approval can set another reviewer's aside.
static RECORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^\*\*Review of (?:the change from `(?P<since>[0-9a-f]{40})` to )?`(?P<head>[0-9a-f]{40})`: ",
        r"(?P<verdict>approved|changes needed)\*\*\s+By (?P<by>\S[^\r\n]*)\.\s",
        r"(?:\s*Overrules (?P<overrules>\S[^\r\n]*)\.\s)?",
    ))
    .expect("a regular expression")
});

/// A review that asks for changes, which nothing settled since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Objection {
    /// GitHub's ID of the review.
    pub review: String,
    /// The number of the review, which its address on the pull request's page
    /// ends in: `None` where GitHub gave another kind of address.
    pub number: Option<u64>,
    /// The reviewer, by the name the review gives or else their login.
    pub by: String,
    /// The commit it was made at, unless GitHub no longer knows.
    pub head: Option<String>,
    /// How many commits the pull request has had since. `None` when that one
    /// isn't among its last hundred, as after a rebase.
    pub commits_since: Option<usize>,
}

/// Who asks for changes, at which commit and how long ago that was.
pub fn asked_for_changes(objections: &[Objection]) -> String {
    let said: Vec<String> = objections
        .iter()
        .map(|objection| {
            let by = &objection.by;
            let Some(head) = &objection.head else {
                return format!("{by} asked for changes");
            };
            let since = match objection.commits_since {
                Some(0) => String::new(),
                Some(1) => " (1 commit since)".to_owned(),
                Some(commits) => format!(" ({commits} commits since)"),
                None => " (before the branch was rewritten)".to_owned(),
            };
            format!(
                "{by} asked for changes at {}{since}",
                head.get(..12).unwrap_or(head)
            )
        })
        .collect();
    said.join("; ")
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Reviewed {
    latest_opinionated_reviews: Connection<Verdict>,
    recorded: Comments,
    history: History,
}

#[derive(Debug, Deserialize)]
struct Verdict {
    id: String,
    url: Option<String>,
    state: String,
    author: Option<GitHubActor>,
    commit: Option<Commit>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Comments {
    nodes: Vec<Comment>,
    page_info: PageBefore,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageBefore {
    has_previous_page: bool,
    start_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Comment {
    id: String,
    url: Option<String>,
    body: String,
    author_can_push_to_repository: bool,
    viewer_did_author: bool,
    commit: Option<Commit>,
}

#[derive(Debug, Deserialize)]
struct History {
    nodes: Vec<InHistory>,
}

#[derive(Debug, Deserialize)]
struct InHistory {
    commit: Commit,
}

#[derive(Debug, Deserialize)]
struct Commit {
    oid: String,
}

impl<E: ProcessExecutor> GitHubService<E> {
    /// The reviews of `key` that ask for changes and still stand, for a caller
    /// that wants nothing else of the pull request.
    pub fn objections(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<Vec<Objection>, GitHubError> {
        key.validate()?;
        let query = format!("{ONLY_REVIEWED} {FRAGMENT}");
        let data = self.graphql(
            &key.repository,
            &query,
            Self::pull_request_variables(key),
            cancellation,
        )?;
        let pull_request = data.pointer("/repository/pullRequest").ok_or_else(|| {
            GitHubError::Inspection("GitHub returned no reviews of the pull request".into())
        })?;
        self.standing_objections(key, pull_request, cancellation)
    }

    /// The reviews of `key` that ask for changes and still stand, from a
    /// `pullRequest` read with [`FRAGMENT`]. Every review is read, or it fails:
    /// one that is missing could be what holds it back.
    pub(super) fn standing_objections(
        &self,
        key: &PullRequestKey,
        pull_request: &serde_json::Value,
        cancellation: &CancellationToken,
    ) -> Result<Vec<Objection>, GitHubError> {
        let reviewed: Reviewed = decode_value(pull_request)?;
        if reviewed.latest_opinionated_reviews.page_info.has_next_page {
            return Err(GitHubError::Inspection(
                "It has too many reviewers to tell who asked for changes".into(),
            ));
        }
        let mut before = reviewed.recorded.page_info;
        let mut pages = vec![reviewed.recorded.nodes];
        while before.has_previous_page {
            let Some(cursor) = before.start_cursor else {
                return Err(GitHubError::Inspection(
                    "GitHub didn't say where its older reviews are".into(),
                ));
            };
            let mut variables = Self::pull_request_variables(key);
            variables.push(("before", cursor.as_str().into()));
            let data = self.graphql(&key.repository, OLDER, variables, cancellation)?;
            let older: Comments = decode_value(
                data.pointer("/repository/pullRequest/recorded")
                    .unwrap_or(&serde_json::Value::Null),
            )?;
            before = older.page_info;
            pages.push(older.nodes);
        }
        let comments: Vec<_> = pages.into_iter().rev().flatten().collect();
        let history: Vec<_> = (reviewed.history.nodes.into_iter())
            .map(|it| it.commit.oid)
            .collect();
        Ok(standing(
            reviewed.latest_opinionated_reviews.nodes,
            &comments,
            &history,
        ))
    }
}

/// The number of the review at `url`. Only digits are ever taken from it.
/// GitHub's own field for it, `databaseId`, is too small for newer reviews.
fn review_number(url: Option<&str>) -> Option<u64> {
    let (_, number) = url?.rsplit_once("#pullrequestreview-")?;
    let is_number = !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit());
    is_number.then(|| number.parse().ok())?
}

/// A comment in the form [`RECORD`] reads.
#[derive(Debug)]
struct Record<'a> {
    review: &'a str,
    number: Option<u64>,
    head: &'a str,
    since: Option<&'a str>,
    is_approval: bool,
    by: &'a str,
    overrules: Option<&'a str>,
}

impl<'a> Record<'a> {
    fn read(comment: &'a Comment) -> Option<Self> {
        if !comment.author_can_push_to_repository && !comment.viewer_did_author {
            return None;
        }
        let said = RECORD.captures(&comment.body)?;
        let part = |name| said.name(name).map(|it| it.as_str());
        let head = part("head")?;
        // Its text can name any commit, but GitHub keeps the one it was made at.
        if comment.commit.as_ref()?.oid != head {
            return None;
        }
        Some(Self {
            review: &comment.id,
            number: review_number(comment.url.as_deref()),
            head,
            since: part("since"),
            is_approval: part("verdict")? == "approved",
            by: part("by")?,
            overrules: part("overrules"),
        })
    }

    /// Whether this one, which is later, settles `earlier`: by the same
    /// reviewer, by reading the change since, or by overruling them.
    fn settles(&self, earlier: &Record<'_>) -> bool {
        let is_earlier = |name: &str| name.to_lowercase() == earlier.by.to_lowercase();
        is_earlier(self.by)
            || self.is_approval
                && (self.since == Some(earlier.head)
                    || self.head == earlier.head && self.overrules.is_some_and(is_earlier))
    }
}

/// Which of each writer's latest `verdicts`, and of `comments`, oldest first,
/// ask for changes and still stand. `history` is the pull request's commits,
/// newest last.
fn standing(verdicts: Vec<Verdict>, comments: &[Comment], history: &[String]) -> Vec<Objection> {
    let commits_since = |head: &str| history.iter().rev().position(|commit| commit == head);
    let requested = verdicts
        .into_iter()
        .filter(|verdict| verdict.state == "CHANGES_REQUESTED")
        .map(|verdict| {
            let head = verdict.commit.map(|commit| commit.oid);
            Objection {
                review: verdict.id,
                number: review_number(verdict.url.as_deref()),
                by: verdict
                    .author
                    .map_or_else(|| "Someone".to_owned(), |author| author.login),
                commits_since: head.as_deref().and_then(commits_since),
                head,
            }
        });
    let records: Vec<_> = comments.iter().filter_map(Record::read).collect();
    let recorded = records.iter().enumerate().filter_map(|(place, record)| {
        let is_settled = records[place + 1..]
            .iter()
            .any(|later| later.settles(record));
        (!record.is_approval && !is_settled).then(|| Objection {
            review: record.review.to_owned(),
            number: record.number,
            by: record.by.to_owned(),
            head: Some(record.head.to_owned()),
            commits_since: commits_since(record.head),
        })
    });
    requested.chain(recorded).collect()
}

#[cfg(test)]
mod tests;

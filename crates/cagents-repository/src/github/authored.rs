//! The Work board's listing of the user's own pull requests. The initial
//! request reads the viewer and both searches, then the open search pages
//! through the remaining review and check state. A listing read not long after
//! another compares with it instead: one request says what each open pull
//! request's checks come to, and only those that moved are listed again.
use std::collections::{BTreeMap, HashSet};

use super::*;

const IDENTITY: &str = "number title state isDraft headRefName headRefOid headRepository{name} headRepositoryOwner{login} baseRefName createdAt updatedAt mergedAt closedAt url additions deletions changedFiles baseRepository{isFork defaultBranchRef{name}}";
/// A check run or status context, in the shape gh's rollup gives it.
macro_rules! context {
    () => {
        "__typename ...on CheckRun{name status conclusion detailsUrl startedAt completedAt checkSuite{workflowRun{event workflow{databaseId name}}}} ...on StatusContext{context state targetUrl createdAt}"
    };
}
pub(super) use context;
/// The checks of a pull request's head, as [`list_checks`] reads them. A
/// rollup lists a hundred at a time; its own state and count say what all of
/// them come to.
macro_rules! checks {
    () => {
        concat!(
            "commits(last:1){nodes{commit{statusCheckRollup{state contexts(first:100){totalCount pageInfo{hasNextPage endCursor} nodes{",
            context!(),
            "}}}}}}"
        )
    };
}
pub(super) const CHECKS: &str = checks!();
/// Review and check state, which GitHub computes per pull request (a hundred
/// rollups can time out a query), so it is asked for open ones alone, as is
/// the description, of which only its first sentence is kept.
pub(super) const REVIEW: &str =
    concat!("body mergeable mergeStateStatus reviewDecision ", checks!());
/// Further pages of one pull request's checks, at the commit they belong to.
const MORE_CHECKS: &str = concat!(
    "query CagentsPullRequestChecks($owner:String!,$name:String!,$number:Int!,$cursor:String!){repository(owner:$owner,name:$name){pullRequest(number:$number){commits(last:1){nodes{commit{oid statusCheckRollup{contexts(first:100,after:$cursor){pageInfo{hasNextPage endCursor} nodes{",
    context!(),
    "}}}}}}}}}"
);
/// Open pull requests read per request. Each brings its review and check
/// state, so a page at a time bounds what one query asks GitHub to compute.
const OPEN_PAGE: usize = 10;
/// Those summarized at a time. A page is one request of one point either way,
/// and one of fifty has taken GitHub half the ten seconds it allows.
const SUMMARY_PAGE: usize = 25;

/// How the viewer's open pull requests are read: the operation that asks for
/// the first page of them, the one for each further page, what both select of
/// each beside its identity, and how many a page holds.
struct OpenRead {
    first: &'static str,
    further: &'static str,
    state: &'static str,
    page: usize,
}

const LISTED: OpenRead = OpenRead {
    first: "CagentsAuthoredPullRequests",
    further: "CagentsAuthoredOpenPullRequests",
    state: REVIEW,
    page: OPEN_PAGE,
};
const SUMMARIZED: OpenRead = OpenRead {
    first: "CagentsAuthoredSummaries",
    further: "CagentsAuthoredSummariesPage",
    state: SUMMARY,
    page: SUMMARY_PAGE,
};

/// The search of the viewer's open pull requests, one page of them from
/// `$openCursor`, with `state` of each beside its identity.
fn open_search(state: &str) -> String {
    format!(
        "open:search(query:$open,type:ISSUE,first:$openLimit,after:$openCursor){{pageInfo{{hasNextPage endCursor}} nodes{{...on PullRequest{{{IDENTITY} {state}}}}}}}"
    )
}
/// Review state and what the checks come to, without naming them: how many
/// there are of each kind in each state. GitHub counts them far faster than it
/// lists them, so one request asks about many pull requests.
const SUMMARY: &str = "mergeable mergeStateStatus reviewDecision commits(last:1){nodes{commit{statusCheckRollup{state contexts(first:1){totalCount checkRunCountsByState{state count} statusContextCountsByState{state count}}}}}}";
/// Pages of checks read for one pull request, the first included: a
/// thousand checks. GitHub's state of the rollup covers any beyond.
const CHECK_PAGES: usize = 10;

/// The user's pull requests in one repository, newest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthoredPullRequests {
    /// Who `@me` is, for asking about the same pull requests over REST.
    pub viewer: String,
    /// Open ones, with review and check state.
    pub open: Vec<PullRequest>,
    /// The most recently updated in any state, identity and state only.
    pub all: Vec<PullRequest>,
    /// Open pull requests whose follow-up check page request failed.
    pub failed_check_pages: HashSet<u64>,
}

impl<E: ProcessExecutor> GitHubService<E> {
    pub fn authored_pull_requests(
        &self,
        repository: &GitHubRepoKey,
        open: u16,
        all: u16,
        cancellation: &CancellationToken,
    ) -> Result<AuthoredPullRequests, GitHubError> {
        self.read_authored(repository, open, all, None, cancellation)
    }

    /// As [`Self::authored_pull_requests`], reading again only the checks that
    /// moved since `known` was listed. An open pull request keeps those it had
    /// while GitHub dates it the same, at the same commit, and counts as many
    /// checks in each state. Runs only finish within a commit, so the same
    /// counts are the same checks, but for two run again that trade places
    /// between reads: a caller lists every check now and then.
    pub fn authored_pull_requests_since(
        &self,
        repository: &GitHubRepoKey,
        open: u16,
        all: u16,
        known: &[PullRequest],
        cancellation: &CancellationToken,
    ) -> Result<AuthoredPullRequests, GitHubError> {
        self.read_authored(repository, open, all, Some(known), cancellation)
    }

    fn read_authored(
        &self,
        repository: &GitHubRepoKey,
        open: u16,
        all: u16,
        known: Option<&[PullRequest]>,
        cancellation: &CancellationToken,
    ) -> Result<AuthoredPullRequests, GitHubError> {
        repository.validate()?;
        let open = usize::from(open.clamp(1, 100));
        let reading = if known.is_some() {
            &SUMMARIZED
        } else {
            &LISTED
        };
        let query = format!(
            "query {}($owner:String!,$name:String!,$open:String!,$all:String!,$openLimit:Int!,$allLimit:Int!,$openCursor:String){{viewer{{login}} repository(owner:$owner,name:$name){{nameWithOwner}} {} all:search(query:$all,type:ISSUE,first:$allLimit){{nodes{{...on PullRequest{{{IDENTITY}}}}}}}}}",
            reading.first,
            open_search(reading.state)
        );
        let search = format!(
            "repo:{}/{} is:pr author:@me sort:updated-desc",
            repository.owner, repository.name
        );
        let open_query = format!("{search} is:open");
        let started_at = polling::now();
        let mut data = self.graphql(
            repository,
            &query,
            vec![
                ("owner", repository.owner.as_str().into()),
                ("name", repository.name.as_str().into()),
                ("open", open_query.as_str().into()),
                ("all", search.into()),
                (
                    "openLimit",
                    GraphQlValue::Int(open.min(reading.page) as i64),
                ),
                ("allLimit", GraphQlValue::Int(all.clamp(1, 100).into())),
            ],
            cancellation,
        )?;
        // A search may find nothing under a renamed repository's old name,
        // which would read as having no pull requests.
        if let Some(current) = data
            .pointer("/repository/nameWithOwner")
            .and_then(serde_json::Value::as_str)
            && !current.eq_ignore_ascii_case(&format!("{}/{}", repository.owner, repository.name))
        {
            return Err(GitHubError::Renamed(current.to_owned()));
        }
        let viewer = viewer_login(&data)?.to_owned();
        let all = data
            .pointer_mut("/all/nodes")
            .and_then(serde_json::Value::as_array_mut)
            .map(std::mem::take)
            .ok_or_else(|| {
                GitHubError::Inspection("GitHub returned no all-state pull request search".into())
            })?;
        let mut open = self.read_open_pages(
            repository,
            reading,
            &open_query,
            open,
            &viewer,
            data,
            cancellation,
        )?;
        let kept = match known {
            Some(known) => self.read_moved_checks(repository, known, &mut open, cancellation)?,
            None => BTreeMap::new(),
        };
        let mut failed_check_pages = HashSet::new();
        for node in &mut open {
            if let Err(error) = self.read_more_checks(repository, node, None, cancellation) {
                let number = node["number"].as_u64();
                tracing::debug!(target: "cagents::github::authored", %error, ?number, "further checks could not be read");
                failed_check_pages.extend(number);
            }
        }
        let mut open = decode_authored(open, true, repository)?;
        for pull_request in &mut open {
            if let Some(known) = kept.get(&pull_request.number) {
                pull_request.summary.clone_from(&known.summary);
                pull_request
                    .status_check_rollup
                    .clone_from(&known.status_check_rollup);
            }
        }
        let all = decode_authored(all, false, repository)?;
        super::record_discovered_pull_requests(
            repository,
            open.iter().chain(all.iter()),
            started_at,
            cancellation,
        );
        Ok(AuthoredPullRequests {
            viewer,
            open,
            all,
            failed_check_pages,
        })
    }

    /// Lists and describes again those of the summarized pull requests in
    /// `nodes` whose checks moved since `known`, and returns of `known` the
    /// ones the others keep theirs from.
    fn read_moved_checks<'a>(
        &self,
        repository: &GitHubRepoKey,
        known: &'a [PullRequest],
        nodes: &mut [serde_json::Value],
        cancellation: &CancellationToken,
    ) -> Result<BTreeMap<u64, &'a PullRequest>, GitHubError> {
        let known = known
            .iter()
            .map(|known| (known.number, known))
            .collect::<BTreeMap<_, _>>();
        let mut kept = BTreeMap::new();
        let mut moved = Vec::new();
        for node in nodes {
            let number = listed_number(node)?;
            match known.get(&number) {
                Some(known) if keeps_checks(node, known) => {
                    kept.insert(number, *known);
                }
                _ => moved.push((number, node)),
            }
        }
        for batch in moved.chunks_mut(OPEN_PAGE) {
            let names = (0..batch.len())
                .map(|index| format!("p{index}"))
                .collect::<Vec<_>>();
            let mut variables = vec![
                ("owner", repository.owner.as_str().into()),
                ("name", repository.name.as_str().into()),
            ];
            let mut parameters = String::new();
            let mut objects = String::new();
            for (name, (number, _)) in names.iter().zip(&*batch) {
                let number = i32::try_from(*number)
                    .map_err(|_| GitHubError::Inspection(INVALID_NUMBER.into()))?;
                variables.push((name.as_str(), GraphQlValue::Int(number.into())));
                parameters.push_str(&format!(",${name}:Int!"));
                objects.push_str(&format!(
                    " {name}:pullRequest(number:${name}){{{IDENTITY} {REVIEW}}}"
                ));
            }
            let mut data = self.graphql(
                repository,
                &format!(
                    "query CagentsAuthoredChecks($owner:String!,$name:String!{parameters}){{repository(owner:$owner,name:$name){{{}}}}}",
                    objects.trim_start()
                ),
                variables,
                cancellation,
            )?;
            for (name, (number, node)) in names.iter().zip(batch) {
                let listed = data
                    .pointer_mut(&format!("/repository/{name}"))
                    .map(serde_json::Value::take)
                    .unwrap_or_default();
                if listed_number(&listed)? != *number {
                    return Err(GitHubError::Inspection(INVALID_NUMBER.into()));
                }
                **node = listed;
            }
        }
        Ok(kept)
    }

    fn read_open_pages(
        &self,
        repository: &GitHubRepoKey,
        reading: &OpenRead,
        search: &str,
        limit: usize,
        viewer: &str,
        mut data: serde_json::Value,
        cancellation: &CancellationToken,
    ) -> Result<Vec<serde_json::Value>, GitHubError> {
        let query = format!(
            "query {}($open:String!,$openLimit:Int!,$openCursor:String){{viewer{{login}} {}}}",
            reading.further,
            open_search(reading.state)
        );
        let mut nodes = Vec::with_capacity(limit);
        let mut numbers = HashSet::new();
        let mut cursors = HashSet::new();
        // The search can move while paging. Allow one extra page for overlap
        // while bounding the requests even if subsequent pages add no rows.
        for pages_left in (1..=limit.div_ceil(reading.page) + 1).rev() {
            let page: Connection<serde_json::Value> = serde_json::from_value(
                data.get_mut("open")
                    .map(serde_json::Value::take)
                    .unwrap_or_default(),
            )
            .map_err(|error| {
                GitHubError::Inspection(format!(
                    "GitHub returned an invalid open pull request page: {error}"
                ))
            })?;
            for node in page.nodes {
                // A search result that is not a pull request selects no fields.
                if node.get("number").is_none() {
                    continue;
                }
                if numbers.insert(listed_number(&node)?) {
                    nodes.push(node);
                    if nodes.len() == limit {
                        return Ok(nodes);
                    }
                }
            }
            if !page.page_info.has_next_page {
                return Ok(nodes);
            }
            let cursor = next_cursor(&page.page_info, None)?;
            if !cursors.insert(cursor.clone()) {
                return Err(GitHubError::Inspection(
                    "GitHub pagination did not advance.".into(),
                ));
            }
            if pages_left == 1 {
                break;
            }
            data = self.graphql(
                repository,
                &query,
                vec![
                    ("open", search.into()),
                    (
                        "openLimit",
                        GraphQlValue::Int((limit - nodes.len()).min(reading.page) as i64),
                    ),
                    ("openCursor", cursor.into()),
                ],
                cancellation,
            )?;
            // Each request runs its own gh process. Reject a page fetched
            // after the signed-in account changed.
            if viewer_login(&data)? != viewer {
                return Err(GitHubError::Inspection(
                    "GitHub changed the signed-in account during the pull request search".into(),
                ));
            }
        }
        Err(GitHubError::Inspection(
            "GitHub did not complete the open pull request search within its page limit".into(),
        ))
    }
}

impl<E: ProcessExecutor> GitHubService<E> {
    /// Appends the checks past a rollup's first page to `node`, while they
    /// belong to its head commit. A page that can't be read, or not by
    /// `deadline`, leaves the rest unlisted, which the rollup's own state
    /// still accounts for.
    pub(super) fn read_more_checks(
        &self,
        repository: &GitHubRepoKey,
        node: &mut serde_json::Value,
        deadline: Option<Instant>,
        cancellation: &CancellationToken,
    ) -> Result<(), GitHubError> {
        const ROLLUP: &str = "/commits/nodes/0/commit/statusCheckRollup/contexts";
        let (Some(number), Some(head)) = (
            node.get("number").and_then(serde_json::Value::as_i64),
            node.get("headRefOid")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
        ) else {
            return Ok(());
        };
        let mut page_info = node.pointer(&format!("{ROLLUP}/pageInfo")).cloned();
        for _ in 1..CHECK_PAGES {
            if cancellation.is_cancelled() {
                return Ok(());
            }
            let Some(cursor) = page_info
                .as_ref()
                .filter(|info| info["hasNextPage"] == true)
                .and_then(|info| info["endCursor"].as_str())
                .filter(|cursor| !cursor.is_empty())
                .map(str::to_owned)
            else {
                return Ok(());
            };
            let left = deadline.map(|at| at.saturating_duration_since(Instant::now()));
            if left.is_some_and(|left| left.is_zero()) {
                return Ok(());
            }
            let page = self.graphql_within(
                repository,
                MORE_CHECKS,
                vec![
                    ("owner", repository.owner.as_str().into()),
                    ("name", repository.name.as_str().into()),
                    ("number", GraphQlValue::Int(number)),
                    ("cursor", cursor.into()),
                ],
                left,
                cancellation,
            )?;
            let Some(commit) = page.pointer("/repository/pullRequest/commits/nodes/0/commit")
            else {
                return Ok(());
            };
            // A push since the first page: its checks are another commit's.
            if commit["oid"].as_str() != Some(head.as_str()) {
                return Ok(());
            }
            let contexts = &commit["statusCheckRollup"]["contexts"];
            let (Some(more), Some(listed)) = (
                contexts["nodes"].as_array(),
                node.pointer_mut(&format!("{ROLLUP}/nodes"))
                    .and_then(serde_json::Value::as_array_mut),
            ) else {
                return Ok(());
            };
            listed.extend(more.iter().cloned());
            page_info = Some(contexts["pageInfo"].clone());
        }
        Ok(())
    }
}

const INVALID_NUMBER: &str = "GitHub returned an invalid pull request number";

fn listed_number(node: &serde_json::Value) -> Result<u64, GitHubError> {
    node["number"]
        .as_u64()
        .ok_or_else(|| GitHubError::Inspection(INVALID_NUMBER.into()))
}

/// Whether `known` lists every check of an open pull request that `node`, a
/// row read with [`SUMMARY`], only counts, and describes it as it still is.
fn keeps_checks(node: &serde_json::Value, known: &PullRequest) -> bool {
    let Some(listed) = known.status_check_rollup.as_deref() else {
        return false;
    };
    let rollup = node.pointer("/commits/nodes/0/commit/statusCheckRollup");
    let verdict = rollup.and_then(|rollup| rollup["state"].as_str());
    known.state.0 == "OPEN"
        && !known.head_ref_oid.is_empty()
        && node["headRefOid"].as_str() == Some(known.head_ref_oid.as_str())
        && node["updatedAt"].as_str() == Some(known.updated_at.as_str())
        && verdict
            == known
                .status_check_state
                .as_ref()
                .map(|state| state.0.as_str())
        && !known.has_unlisted_checks()
        && rollup.map(counted_checks).unwrap_or_default() == listed_checks(listed)
}

/// How many check runs and how many commit statuses are in each state, as
/// GitHub counts them.
type CheckCounts<'a> = [BTreeMap<&'a str, u64>; 2];

fn counted_checks(rollup: &serde_json::Value) -> CheckCounts<'_> {
    ["checkRunCountsByState", "statusContextCountsByState"].map(|field| {
        rollup["contexts"][field]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|counted| Some((counted["state"].as_str()?, counted["count"].as_u64()?)))
            .filter(|(_, count)| *count > 0)
            .collect()
    })
}

/// The same of a list of them.
fn listed_checks(listed: &[PullRequestCheckRollup]) -> CheckCounts<'_> {
    let mut counts = CheckCounts::default();
    for check in listed {
        let kind = match check {
            PullRequestCheckRollup::CheckRun { .. } => 0,
            PullRequestCheckRollup::StatusContext { .. } => 1,
        };
        *counts[kind].entry(check.state().0.as_str()).or_default() += 1;
    }
    counts
}

fn viewer_login(data: &serde_json::Value) -> Result<&str, GitHubError> {
    data.pointer("/viewer/login")
        .and_then(serde_json::Value::as_str)
        .filter(|login| !login.is_empty())
        .ok_or_else(|| GitHubError::Inspection("GitHub did not say who is signed in".into()))
}

/// Gives a row read with [`REVIEW`] its checks in gh's shape. One with no
/// checks has an empty rollup, which the board reads as known, not unknown.
pub(super) fn list_checks(node: &mut serde_json::Value) {
    let mut rollup = node
        .pointer_mut("/commits/nodes/0/commit/statusCheckRollup")
        .map(serde_json::Value::take)
        .unwrap_or_default();
    let mut contexts = rollup
        .pointer_mut("/contexts/nodes")
        .map(serde_json::Value::take)
        .unwrap_or_else(|| serde_json::json!([]));
    if let Some(state) = rollup.get("state").filter(|state| state.is_string()) {
        node["statusCheckState"] = state.clone();
    }
    if let Some(count) = rollup
        .pointer("/contexts/totalCount")
        .filter(|count| count.is_u64())
    {
        node["statusCheckCount"] = count.clone();
    }
    for context in contexts.as_array_mut().into_iter().flatten() {
        name_workflow(context);
    }
    node["statusCheckRollup"] = contexts;
    if let Some(object) = node.as_object_mut() {
        object.remove("commits");
    }
}

/// Names a check run's workflow beside it, as gh's shape does, with its number
/// and what started it.
pub(super) fn name_workflow(context: &mut serde_json::Value) {
    let Some(suite) = context
        .as_object_mut()
        .and_then(|context| context.remove("checkSuite"))
    else {
        return;
    };
    for (field, pointer) in [
        ("workflowName", "/workflowRun/workflow/name"),
        ("event", "/workflowRun/event"),
    ] {
        if let Some(value) = suite.pointer(pointer).filter(|value| value.is_string()) {
            context[field] = value.clone();
        }
    }
    if let Some(id) = suite
        .pointer("/workflowRun/workflow/databaseId")
        .filter(|id| id.is_u64())
    {
        context["workflowId"] = id.clone();
    }
}

fn decode_authored(
    nodes: Vec<serde_json::Value>,
    review: bool,
    repository: &GitHubRepoKey,
) -> Result<Vec<PullRequest>, GitHubError> {
    nodes
        .into_iter()
        // A search result that is not a pull request selects no fields.
        .filter(|node| node.get("number").is_some())
        .map(|mut node| {
            if review {
                list_checks(&mut node);
            }
            let mut pull_request: PullRequest = decode_value(&node)?;
            pull_request.summarize();
            validate_pull_request(&pull_request, repository)?;
            Ok(pull_request)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Answer(Mutex<Vec<CommandSpec>>, String);

    impl ProcessExecutor for Answer {
        fn execute(
            &self,
            command: &CommandSpec,
            _: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            self.0.lock().unwrap().push(command.clone());
            Ok(ProcessOutput {
                success: true,
                exit_code: Some(0),
                signal: None,
                stdout: format!(
                    "HTTP/2.0 200 OK\r\nX-Ratelimit-Remaining: 4000\r\n\r\n{}",
                    self.1
                )
                .into_bytes(),
                stderr: vec![],
            })
        }
    }

    fn node(number: u64, state: &str) -> serde_json::Value {
        serde_json::json!({
            "number": number,
            "title": format!("PR {number}"),
            "state": state,
            "isDraft": false,
            "headRefName": format!("branch-{number}"),
            "headRefOid": "a".repeat(40),
            "headRepository": {"name": "repo"},
            "headRepositoryOwner": {"login": "owner"},
            "baseRefName": "main",
            "updatedAt": "2026-11-12T00:00:00Z",
            "url": format!("https://github.com/owner/repo/pull/{number}"),
        })
    }

    /// Its searches can be empty either way, so the name tells a renamed
    /// repository from one without pull requests.
    #[test]
    fn a_listing_under_a_repositorys_old_name_says_it_was_renamed() {
        let list = |name: &str| {
            let response = serde_json::json!({"data": {
                "viewer": {"login": "me"},
                "repository": {"nameWithOwner": name},
                "open": open_page_with_nodes(vec![], None),
                "all": {"nodes": []},
            }});
            let executor = Arc::new(Answer(Mutex::default(), response.to_string()));
            let listing = GitHubService::new("gh", executor.clone()).authored_pull_requests(
                &GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap(),
                50,
                100,
                &CancellationToken::new(),
            );
            assert_eq!(executor.0.lock().unwrap().len(), 1);
            listing
        };
        let error = list("new-owner/repo").unwrap_err();
        assert!(error.answers_another_repository(), "{error:?}");
        assert!(list("owner/rate_limit").unwrap_err().rate_limit().is_none());
        assert!(list("Owner/Repo").unwrap().open.is_empty());
    }

    #[test]
    fn one_document_reads_both_searches_and_the_viewer() {
        let mut checked = node(2, "OPEN");
        checked["reviewDecision"] = "APPROVED".into();
        checked["additions"] = 7.into();
        checked["deletions"] = 2.into();
        checked["changedFiles"] = 3.into();
        checked["createdAt"] = "2026-11-10T00:00:00Z".into();
        checked["mergeable"] = "CONFLICTING".into();
        checked["body"] = "## Summary\n\nSays what broke. And why.\n\nMore.".into();
        checked["commits"] = serde_json::json!({"nodes": [{"commit": {"statusCheckRollup": {"contexts": {"nodes": [
            {"__typename": "CheckRun", "name": "ci", "status": "COMPLETED", "conclusion": "FAILURE",
             "checkSuite": {"workflowRun": {"event": "push", "workflow": {"databaseId": 468557071, "name": "Build"}}}},
            {"__typename": "StatusContext", "context": "lint", "state": "PENDING"}
        ]}}}}]});
        let mut unchecked = node(3, "OPEN");
        unchecked["commits"] =
            serde_json::json!({"nodes": [{"commit": {"statusCheckRollup": null}}]});
        // A finished pull request says when it finished, which tells work
        // left in its worktree from work begun there after.
        let mut merged = node(1, "MERGED");
        merged["mergedAt"] = "2026-11-12T00:00:00Z".into();
        merged["closedAt"] = "2026-11-12T00:00:00Z".into();
        merged["additions"] = 14.into();
        merged["deletions"] = 5.into();
        merged["changedFiles"] = 4.into();
        // Whether it merged into a fork, which is not the project.
        merged["baseRepository"] =
            serde_json::json!({"isFork": true, "defaultBranchRef": {"name": "trunk"}});
        let response = serde_json::json!({"data": {
            "viewer": {"login": "me"},
            "open": open_page_with_nodes(vec![checked, unchecked], None),
            "all": {"nodes": [node(2, "OPEN"), merged, {}]},
        }});
        let executor = Arc::new(Answer(Mutex::default(), response.to_string()));
        let service = GitHubService::new("gh", executor.clone());
        let repository = GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap();
        let listing = service
            .authored_pull_requests(&repository, 50, 100, &CancellationToken::new())
            .unwrap();

        assert_eq!(listing.viewer, "me");
        assert_eq!(
            listing.open.iter().map(|pr| pr.number).collect::<Vec<_>>(),
            [2, 3]
        );
        let buckets = listing.open[0]
            .check_summaries()
            .into_iter()
            .map(|check| check.bucket.0)
            .collect::<Vec<_>>();
        assert_eq!(buckets, ["fail", "pending"]);
        assert!(matches!(
            &listing.open[0].status_check_rollup.as_deref().unwrap()[0],
            PullRequestCheckRollup::CheckRun { workflow_name, workflow_id, event, .. }
                if workflow_name == "Build" && *workflow_id == Some(468557071) && event == "push"
        ));
        assert_eq!(
            listing.open[0].review_decision,
            Some(RemoteValue("APPROVED".into()))
        );
        assert_eq!(listing.open[0].additions, Some(7));
        assert_eq!(listing.open[0].changed_files, Some(3));
        // Of its description, only what that says first is kept.
        assert_eq!(listing.open[0].summary.as_deref(), Some("Says what broke."));
        assert_eq!(listing.open[0].body, None);
        assert_eq!(listing.open[1].summary, None);
        let carded = listing.open[0].to_work(true);
        assert_eq!(
            carded.size,
            Some(crate::work::Size {
                additions: 7,
                deletions: 2,
                files: 3,
            })
        );
        assert_eq!(carded.created_at.as_deref(), Some("2026-11-10T00:00:00Z"));
        assert_eq!(carded.mergeable, Some(false));
        let carded = listing.open[1].to_work(true);
        assert_eq!((carded.size, carded.mergeable), (None, None));
        assert_eq!(listing.open[1].status_check_rollup, Some(vec![]));
        assert_eq!(
            listing.all.iter().map(|pr| pr.number).collect::<Vec<_>>(),
            [2, 1]
        );
        assert_eq!(listing.all[0].status_check_rollup, None);
        assert_eq!(
            (
                listing.all[1].additions,
                listing.all[1].deletions,
                listing.all[1].changed_files,
            ),
            (Some(14), Some(5), Some(4))
        );
        assert_eq!(listing.all[0].base_repository, None);
        let base = listing.all[1].base_repository.as_ref().unwrap();
        assert!(base.is_fork);
        assert_eq!(base.default_branch_ref.as_ref().unwrap().name, "trunk");
        assert_eq!(
            (
                listing.all[0].merged_at.as_deref(),
                listing.all[1].merged_at.as_deref()
            ),
            (None, Some("2026-11-12T00:00:00Z"))
        );

        let commands = executor.0.lock().unwrap();
        assert_eq!(commands.len(), 1, "both searches share one request");
        let arguments = commands[0]
            .arguments
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(arguments.contains(
            &"open=repo:owner/repo is:pr author:@me sort:updated-desc is:open".to_owned()
        ));
        assert!(
            arguments
                .contains(&"all=repo:owner/repo is:pr author:@me sort:updated-desc".to_owned())
        );
        assert!(arguments.contains(&format!("openLimit={OPEN_PAGE}")));
        assert!(arguments.contains(&"allLimit=100".to_owned()));
        assert!(arguments.iter().any(
            |argument| argument.contains("updatedAt mergedAt closedAt url")
                && argument.contains("baseRepository{isFork defaultBranchRef{name}}")
        ));
    }

    /// Answers each request with the next response, recording the requests,
    /// and cancels the read once the first is answered when
    /// `cancel_after_first` is set.
    struct Pages {
        commands: Mutex<Vec<CommandSpec>>,
        responses: Mutex<Vec<serde_json::Value>>,
        cancel_after_first: bool,
    }

    impl ProcessExecutor for Pages {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            self.commands.lock().unwrap().push(command.clone());
            let response = self.responses.lock().unwrap().remove(0);
            if self.cancel_after_first {
                cancellation.cancel();
            }
            Answer(Mutex::default(), response.to_string()).execute(command, cancellation)
        }
    }

    fn checks(conclusion: &str, count: usize) -> Vec<serde_json::Value> {
        vec![
            serde_json::json!({"__typename": "CheckRun", "name": "matrix",
                "status": "COMPLETED", "conclusion": conclusion});
            count
        ]
    }

    fn more_checks(
        oid: &str,
        nodes: Vec<serde_json::Value>,
        next: Option<&str>,
    ) -> serde_json::Value {
        serde_json::json!({"data": {"repository": {"pullRequest": {"commits": {"nodes": [{"commit": {
            "oid": oid,
            "statusCheckRollup": {"contexts": {
                "pageInfo": {"hasNextPage": next.is_some(), "endCursor": next},
                "nodes": nodes,
            }},
        }}]}}}}})
    }

    fn listing_of(total: u64, state: &str) -> serde_json::Value {
        let mut long = node(5, "OPEN");
        long["commits"] = serde_json::json!({"nodes": [{"commit": {"statusCheckRollup": {
            "state": state,
            "contexts": {
                "totalCount": total,
                "pageInfo": {"hasNextPage": true, "endCursor": "page-1"},
                "nodes": checks("SUCCESS", 100),
            },
        }}}]});
        serde_json::json!({"data": {
            "viewer": {"login": "me"},
            "open": open_page_with_nodes(vec![long], None),
            "all": {"nodes": [node(5, "OPEN")]},
        }})
    }

    fn read(responses: Vec<serde_json::Value>) -> (AuthoredPullRequests, Vec<CommandSpec>) {
        read_with(responses, false)
    }

    fn read_with(
        responses: Vec<serde_json::Value>,
        cancel_after_first: bool,
    ) -> (AuthoredPullRequests, Vec<CommandSpec>) {
        let (listing, commands) = read_result(responses, cancel_after_first);
        (listing.unwrap(), commands)
    }

    fn read_result(
        responses: Vec<serde_json::Value>,
        cancel_after_first: bool,
    ) -> (Result<AuthoredPullRequests, GitHubError>, Vec<CommandSpec>) {
        let executor = Arc::new(Pages {
            commands: Mutex::default(),
            responses: Mutex::new(responses),
            cancel_after_first,
        });
        let service = GitHubService::new("gh", executor.clone());
        let repository = GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap();
        let listing =
            service.authored_pull_requests(&repository, 50, 100, &CancellationToken::new());
        let commands = executor.commands.lock().unwrap().clone();
        (listing, commands)
    }

    #[test]
    fn checks_past_the_first_hundred_are_read_at_the_same_commit() {
        let head = "a".repeat(40);
        let mut second = checks("SUCCESS", 99);
        second.extend(checks("FAILURE", 1));
        let (listing, commands) = read(vec![
            listing_of(230, "FAILURE"),
            more_checks(&head, second, Some("page-2")),
            more_checks(&head, checks("SUCCESS", 30), None),
        ]);
        let open = &listing.open[0];
        let buckets = open
            .check_summaries()
            .into_iter()
            .map(|check| check.bucket.0)
            .collect::<Vec<_>>();
        assert_eq!(buckets.len(), 230);
        assert_eq!(buckets.iter().filter(|bucket| *bucket == "fail").count(), 1);
        assert_eq!(open.status_check_count, Some(230));
        assert_eq!(open.status_check_state, Some(RemoteValue("FAILURE".into())));
        assert_eq!(listing.all[0].status_check_count, None);
        let arguments = |command: &CommandSpec| {
            command
                .arguments
                .iter()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert!(arguments(&commands[0]).iter().any(|argument| {
            argument.contains("statusCheckRollup{state contexts(first:100){totalCount pageInfo{")
        }));
        for (command, cursor) in commands[1..].iter().zip(["page-1", "page-2"]) {
            let arguments = arguments(command);
            assert!(arguments.contains(&format!("query={MORE_CHECKS}")));
            assert!(arguments.contains(&format!("cursor={cursor}")));
            assert!(arguments.contains(&"number=5".to_owned()));
        }
    }

    #[test]
    fn a_push_between_pages_leaves_the_rest_to_githubs_verdict() {
        let (listing, commands) = read(vec![
            listing_of(130, "FAILURE"),
            more_checks(&"b".repeat(40), checks("FAILURE", 30), None),
        ]);
        assert_eq!(commands.len(), 2);
        assert!(listing.failed_check_pages.is_empty());
        let open = &listing.open[0];
        assert_eq!(open.status_check_rollup.as_ref().unwrap().len(), 100);
        assert_eq!(open.status_check_count, Some(130));
        assert_eq!(open.status_check_state, Some(RemoteValue("FAILURE".into())));
    }

    #[test]
    fn a_read_cancelled_after_the_listing_asks_for_no_further_pages() {
        let (listing, commands) = read_with(vec![listing_of(230, "FAILURE")], true);
        assert_eq!(commands.len(), 1);
        assert_eq!(
            listing.open[0].status_check_rollup.as_ref().unwrap().len(),
            100
        );
    }

    #[test]
    fn checks_stop_at_the_page_limit() {
        let head = "a".repeat(40);
        let mut responses = vec![listing_of(5_000, "PENDING")];
        responses.extend(
            (2..=CHECK_PAGES).map(|page| {
                more_checks(&head, checks("SUCCESS", 100), Some(&format!("page-{page}")))
            }),
        );
        let (listing, commands) = read(responses);
        assert_eq!(commands.len(), CHECK_PAGES);
        assert!(listing.failed_check_pages.is_empty());
        assert_eq!(
            listing.open[0].status_check_rollup.as_ref().unwrap().len(),
            100 * CHECK_PAGES
        );
    }

    fn open_page(numbers: std::ops::Range<u64>, next: Option<&str>) -> serde_json::Value {
        open_page_with_nodes(numbers.map(|number| node(number, "OPEN")).collect(), next)
    }

    fn open_page_with_nodes(
        nodes: Vec<serde_json::Value>,
        next: Option<&str>,
    ) -> serde_json::Value {
        serde_json::json!({
            "pageInfo": {"hasNextPage": next.is_some(), "endCursor": next},
            "nodes": nodes,
        })
    }

    fn first_open_page() -> serde_json::Value {
        serde_json::json!({"data": {
            "viewer": {"login": "me"},
            "open": open_page(1..11, Some("open-1")),
            "all": {"nodes": []},
        }})
    }

    fn following_open_page(page: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"data": {"viewer": {"login": "me"}, "open": page}})
    }

    #[test]
    fn a_second_page_from_a_different_viewer_is_refused() {
        let mut last = following_open_page(open_page(11..14, None));
        last["data"]["viewer"]["login"] = "another-viewer".into();
        let (read, commands) = read_result(vec![first_open_page(), last], false);
        assert!(matches!(
            read,
            Err(GitHubError::Inspection(message)) if message.contains("changed the signed-in account")
        ));
        assert_eq!(commands.len(), 2);
    }

    #[test]
    fn invalid_open_pages_cannot_replace_a_complete_listing() {
        for page in [
            serde_json::json!({"nodes": []}),
            serde_json::json!({"pageInfo": {"hasNextPage": false}}),
            open_page_with_nodes(vec![serde_json::json!({"number": "invalid"})], None),
            serde_json::json!({"pageInfo": {"hasNextPage": true}, "nodes": []}),
            open_page(1..11, Some("open-1")),
        ] {
            let (read, commands) =
                read_result(vec![first_open_page(), following_open_page(page)], false);
            assert!(matches!(read, Err(GitHubError::Inspection(_))));
            assert_eq!(commands.len(), 2);
        }
    }

    #[test]
    fn distinct_cursors_do_not_extend_the_request_budget() {
        let mut responses = vec![first_open_page()];
        responses.extend(
            (2..=6).map(|number| {
                following_open_page(open_page(1..11, Some(&format!("open-{number}"))))
            }),
        );
        let (read, commands) = read_result(responses, false);
        assert!(
            matches!(read, Err(GitHubError::Inspection(message)) if message.contains("page limit"))
        );
        assert_eq!(commands.len(), 6);
    }

    #[test]
    fn open_pull_requests_are_read_a_page_at_a_time_up_to_the_limit() {
        let first = serde_json::json!({"data": {
            "viewer": {"login": "me"},
            "open": open_page(1..11, Some("open-1")),
            "all": {"nodes": [node(1, "OPEN")]},
        }});
        let mut responses = vec![first];
        // An update between pages moves 10 onto the next page; it is kept once.
        responses.push(following_open_page(open_page(10..20, Some("open-2"))));
        for (page, start) in (3..).zip([20, 30, 40, 50]) {
            responses.push(following_open_page(open_page(
                start..start + 10,
                Some(&format!("open-{page}")),
            )));
        }
        let (listing, commands) = read(responses);
        let numbers = listing.open.iter().map(|pr| pr.number).collect::<Vec<_>>();
        assert_eq!(numbers, (1..51).collect::<Vec<_>>());
        assert_eq!(
            commands.len(),
            6,
            "fifty open pull requests take six pages here"
        );
        let arguments = |command: &CommandSpec| {
            command
                .arguments
                .iter()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert!(
            !arguments(&commands[0])
                .iter()
                .any(|argument| argument.starts_with("openCursor="))
        );
        for (command, cursor) in commands[1..].iter().zip(["open-1", "open-2", "open-3"]) {
            let arguments = arguments(command);
            assert!(arguments.contains(&format!("openCursor={cursor}")));
            assert!(arguments.contains(&format!("openLimit={OPEN_PAGE}")));
            assert!(
                !arguments
                    .iter()
                    .any(|argument| argument.starts_with("all="))
            );
        }
        // The last page asks only for what the limit leaves.
        assert!(arguments(&commands[5]).contains(&"openLimit=1".to_owned()));
    }

    #[test]
    fn the_last_open_page_ends_the_listing() {
        let first = serde_json::json!({"data": {
            "viewer": {"login": "me"},
            "open": open_page(1..11, Some("open-1")),
            "all": {"nodes": []},
        }});
        let last = following_open_page(open_page(11..14, None));
        let (listing, commands) = read(vec![first, last]);
        assert_eq!(listing.open.len(), 13);
        assert_eq!(commands.len(), 2);
    }

    /// A forge with `rows`, each its number, commit, date and checks, that
    /// answers a full listing, a comparison or one of moved checks, noting
    /// which and, of the last, the numbers asked about.
    struct Counting {
        rows: Vec<(u64, char, &'static str, Vec<serde_json::Value>)>,
        asked: Mutex<Vec<String>>,
    }

    impl ProcessExecutor for Counting {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let arguments = command
                .arguments
                .iter()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            let query = arguments
                .iter()
                .find_map(|argument| argument.strip_prefix("query=query "))
                .unwrap();
            let operation = query.split('(').next().unwrap();
            let further = operation == "CagentsAuthoredSummariesPage";
            let compares = further || operation == "CagentsAuthoredSummaries";
            let row =
                |(number, commit, updated, checks): &(u64, char, &str, Vec<serde_json::Value>)| {
                    let mut row = node(*number, "OPEN");
                    row["headRefOid"] = commit.to_string().repeat(40).into();
                    row["updatedAt"] = (*updated).into();
                    let mut contexts = serde_json::json!({"totalCount": checks.len()});
                    if compares {
                        let count = |kind: &str| {
                            let mut counts = serde_json::Map::new();
                            counts.insert("STALE".into(), 0.into());
                            for check in checks.iter().filter(|check| check["__typename"] == kind) {
                                let state = ["conclusion", "state", "status"]
                                    .iter()
                                    .find_map(|field| check[*field].as_str())
                                    .unwrap();
                                let before = counts.get(state).and_then(|count| count.as_u64());
                                counts.insert(state.into(), (before.unwrap_or(0) + 1).into());
                            }
                            counts
                            .into_iter()
                            .map(|(state, count)| {
                                serde_json::json!({"state": state, "count": count})
                            })
                            .collect::<Vec<_>>()
                        };
                        contexts["checkRunCountsByState"] = count("CheckRun").into();
                        contexts["statusContextCountsByState"] = count("StatusContext").into();
                    } else {
                        row["body"] = format!("What {number} does.").into();
                        contexts["nodes"] = checks.clone().into();
                    }
                    row["commits"] = serde_json::json!({"nodes": [{"commit": {"statusCheckRollup":
                        if checks.is_empty() {
                            serde_json::Value::Null
                        } else {
                            serde_json::json!({"state": "PENDING", "contexts": contexts})
                        }
                    }}]});
                    row
                };
            let (asked, data) = if operation == "CagentsAuthoredChecks" {
                let numbers = arguments
                    .iter()
                    .filter_map(|argument| argument.split_once('='))
                    .filter(|(name, _)| name[1..].parse::<usize>().is_ok())
                    .collect::<Vec<_>>();
                let found = numbers
                    .iter()
                    .map(|(name, number)| {
                        let found = self.rows.iter().find(|row| row.0.to_string() == *number);
                        ((*name).to_owned(), row(found.unwrap()))
                    })
                    .collect::<serde_json::Map<_, _>>();
                let numbers = numbers.iter().map(|(_, number)| *number);
                (
                    format!("checks {}", numbers.collect::<Vec<_>>().join(" ")),
                    serde_json::json!({"repository": found}),
                )
            } else {
                let given = |name: &str| {
                    arguments
                        .iter()
                        .find_map(|argument| argument.strip_prefix(name)?.parse::<usize>().ok())
                };
                let from = given("openCursor=").unwrap_or(0);
                let to = from + given("openLimit=").unwrap();
                let rows = self.rows.iter().skip(from).take(to - from).map(row);
                let next = (to < self.rows.len()).then(|| to.to_string());
                (
                    match (compares, further) {
                        (true, true) => "comparison page",
                        (true, false) => "comparison",
                        _ => "listing",
                    }
                    .to_owned(),
                    serde_json::json!({
                        "viewer": {"login": "me"},
                        "open": open_page_with_nodes(rows.collect(), next.as_deref()),
                        "all": {"nodes": []},
                    }),
                )
            };
            self.asked.lock().unwrap().push(asked);
            Answer(
                Mutex::default(),
                serde_json::json!({"data": data}).to_string(),
            )
            .execute(command, cancellation)
        }
    }

    #[test]
    fn a_comparison_lists_only_the_checks_that_moved() {
        const THEN: &str = "2026-11-12T00:00:00Z";
        const NOW: &str = "2026-11-12T01:00:00Z";
        let run = |name: &str, status: &str, conclusion: Option<&str>| {
            serde_json::json!({"__typename": "CheckRun", "name": name,
                "status": status, "conclusion": conclusion})
        };
        let gate = || {
            serde_json::json!({"__typename": "StatusContext", "context": "gate",
                "state": "PENDING"})
        };
        let passed = || run("ci", "COMPLETED", Some("SUCCESS"));
        let running = || run("ci", "IN_PROGRESS", None);
        let repository = GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap();
        let read = |rows, known: Option<&[PullRequest]>| {
            let forge = Arc::new(Counting {
                rows,
                asked: Mutex::default(),
            });
            let service = GitHubService::new("gh", forge.clone());
            let token = CancellationToken::new();
            let listing = match known {
                Some(known) => {
                    service.authored_pull_requests_since(&repository, 50, 100, known, &token)
                }
                None => service.authored_pull_requests(&repository, 50, 100, &token),
            }
            .unwrap();
            let asked = std::mem::take(&mut *forge.asked.lock().unwrap());
            (listing.open, asked)
        };

        let before = vec![
            (1, 'a', THEN, vec![passed(), gate()]),
            (2, 'a', THEN, vec![running(), gate()]),
            (3, 'a', THEN, vec![passed()]),
            (4, 'a', THEN, vec![passed()]),
            (5, 'a', THEN, vec![]),
        ];
        let (known, asked) = read(before.clone(), None);
        assert_eq!(asked, ["listing"]);

        // Nothing moved, though a gate pends: all there is to know still is.
        let (same, asked) = read(before, Some(&known));
        assert_eq!(asked, ["comparison"]);
        assert_eq!(same, known);

        // A check finished, a push, a comment and a new pull request.
        let after = vec![
            (1, 'a', THEN, vec![passed(), gate()]),
            (2, 'a', THEN, vec![passed(), gate()]),
            (3, 'b', NOW, vec![running()]),
            (4, 'a', NOW, vec![passed()]),
            (5, 'a', THEN, vec![]),
            (6, 'a', NOW, vec![running()]),
        ];
        let (compared, asked) = read(after.clone(), Some(&known));
        assert_eq!(asked, ["comparison", "checks 2 3 4 6"]);
        assert_eq!(compared, read(after.clone(), None).0);

        // A list that lacks a check, or none at all, is read again.
        let mut partial = compared;
        partial[0].status_check_rollup.as_mut().unwrap().pop();
        partial[1].status_check_rollup = None;
        let (whole, asked) = read(after.clone(), Some(&partial));
        assert_eq!(asked, ["comparison", "checks 1 2"]);
        assert_eq!(whole, read(after, None).0);
    }

    #[test]
    fn moved_checks_are_listed_a_page_at_a_time() {
        let forge = Arc::new(Counting {
            rows: (1..=23).map(|number| (number, 'a', "", vec![])).collect(),
            asked: Mutex::default(),
        });
        let repository = GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap();
        let listing = GitHubService::new("gh", forge.clone())
            .authored_pull_requests_since(&repository, 50, 100, &[], &CancellationToken::new())
            .unwrap();
        assert_eq!(listing.open.len(), 23);
        let asked = forge.asked.lock().unwrap();
        assert_eq!(asked[0], "comparison");
        let batches = asked[1..]
            .iter()
            .map(|asked| asked.split(' ').count() - 1)
            .collect::<Vec<_>>();
        assert_eq!(batches, [10, 10, 3]);
    }

    #[test]
    fn a_comparison_reads_every_page_of_open_pull_requests() {
        let running = serde_json::json!({"__typename": "CheckRun", "name": "ci",
            "status": "IN_PROGRESS", "conclusion": null});
        let forge = Arc::new(Counting {
            rows: (1..=60)
                .map(|number| (number, 'a', "", vec![running.clone()]))
                .collect(),
            asked: Mutex::default(),
        });
        let repository = GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap();
        let service = GitHubService::new("gh", forge.clone());
        let token = CancellationToken::new();
        let known = service
            .authored_pull_requests_since(&repository, 50, 100, &[], &token)
            .unwrap();
        forge.asked.lock().unwrap().clear();
        let again = service
            .authored_pull_requests_since(&repository, 50, 100, &known.open, &token)
            .unwrap();
        assert_eq!(
            *forge.asked.lock().unwrap(),
            ["comparison", "comparison page"]
        );
        assert_eq!(again.open.len(), 50);
        assert_eq!(again, known);
    }

    #[test]
    fn a_pull_request_from_another_repository_is_refused() {
        let mut stray = node(4, "OPEN");
        stray["url"] = "https://github.com/someone/else/pull/4".into();
        let response = serde_json::json!({"data": {
            "viewer": {"login": "me"},
            "open": open_page(0..0, None),
            "all": {"nodes": [stray]},
        }});
        let service = GitHubService::new(
            "gh",
            Arc::new(Answer(Mutex::default(), response.to_string())),
        );
        let repository = GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap();
        assert!(
            service
                .authored_pull_requests(&repository, 50, 100, &CancellationToken::new())
                .is_err()
        );
    }
}

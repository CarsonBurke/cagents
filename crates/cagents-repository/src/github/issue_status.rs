//! What finished each of many issues and pull requests, read by number.
//!
//! An issue's state alone doesn't say that its work landed: people also close
//! issues by hand, and reopen them. GitHub records what closed one on each
//! `ClosedEvent`, whose `closer` is the pull request or the commit that did,
//! or nothing. The last such event is the one that counts. Nothing doesn't mean
//! that no work landed: whoever closed the issue may have seen that it did.
//!
//! [`read`] is shared by every process of this user through a private file per
//! repository, as [`pr_status`](crate::github_status) shares pull requests: one
//! caller asks GitHub at a time, each number at most every
//! [`MAX_AGE`](pr_status::MAX_AGE) seconds, [`BATCH`] numbers a request.
//!
//! Callers act on the answers, so only a whole answer counts. Anything less is
//! [`Status::Unknown`], with what was last read kept apart from it.
use super::{numbered::askable, review_requests::shared::FlightExecutor, *};
use crate::work::IssueState;
use std::{collections::HashSet, fs::File};

/// Numbers asked about in one request. Two connections each cost one point
/// together, and GitHub answers in about a second.
pub const BATCH: usize = 50;
/// Numbers one read may name: ten requests.
pub const MAX_NUMBERS: usize = 500;
/// Linked pull requests read of each issue. GitHub lists merged ones among
/// them, so the open ones may not all be here:
/// [`Answer::open_pull_requests_complete`] says.
const LINKED: usize = 20;
/// Answers kept for a repository, the most recently asked for.
const MAX_ENTRIES: usize = 1000;
const TIMEOUT: Duration = Duration::from_secs(30);
const VERSION: u32 = 1;
const CANCELLED: &str = "GitHub issue status read cancelled";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Issue,
    PullRequest,
}

/// Where an issue or pull request stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Status {
    Open,
    /// A merged pull request, or an issue whose last closing was by one or by
    /// a commit on the default branch. A pull request counts whatever branch it
    /// was merged into: [`PullRequestReference::base`].
    Finished {
        finished_by: FinishedBy,
    },
    /// Closed, and GitHub names no merged change that did it. The work may have
    /// landed all the same: [`Answer::linked_merged_pull_requests`] can hint at
    /// it. `closed_as` is the reason given for an issue.
    Closed {
        closed_as: Option<IssueState>,
    },
    /// GitHub shows this account nothing by that number.
    NotFound,
    /// GitHub gave no whole answer, so nothing may be concluded.
    Unknown {
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FinishedBy {
    PullRequest(PullRequestReference),
    Commit {
        /// Its `OWNER/NAME`.
        repository: String,
        sha: String,
        url: Url,
    },
}

/// A pull request, which may be in another repository than the issue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestReference {
    /// Its `OWNER/NAME`.
    pub repository: String,
    pub number: u64,
    pub url: Url,
    /// The branch it is, or was, to be merged into.
    pub base: String,
    /// Whether that is its repository's default branch. False also when GitHub
    /// doesn't say which branch is.
    pub base_is_default: bool,
}

/// What GitHub said of one number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    #[serde(flatten)]
    pub status: Status,
    /// None, as `title` and `url` are, when nothing was found or read.
    pub kind: Option<Kind>,
    pub title: Option<String>,
    pub url: Option<Url>,
    /// For an issue, the open pull requests linked to it. Merging one closes it
    /// only where [`PullRequestReference::base_is_default`]: a merge into another
    /// branch closes nothing.
    pub open_pull_requests: Vec<PullRequestReference>,
    /// For an issue, the merged pull requests linked to it. GitHub doesn't say
    /// that they closed it; only [`Status::Finished`] does.
    pub linked_merged_pull_requests: Vec<PullRequestReference>,
    /// Whether these two list all of them; false when more pages exist or
    /// GitHub omitted an unreadable pull request.
    pub open_pull_requests_complete: bool,
}

impl Answer {
    fn without_subject(status: Status) -> Self {
        Self {
            open_pull_requests_complete: status == Status::NotFound,
            status,
            kind: None,
            title: None,
            url: None,
            open_pull_requests: Vec::new(),
            linked_merged_pull_requests: Vec::new(),
        }
    }
}

/// An answer and when GitHub gave it, as a Unix timestamp.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Read {
    #[serde(flatten)]
    pub answer: Answer,
    pub fetched_at: u64,
}

#[derive(Debug, Serialize)]
pub struct Item {
    pub number: u64,
    #[serde(flatten)]
    pub answer: Answer,
    /// None when the status is unknown.
    pub fetched_at: Option<u64>,
    pub age_seconds: Option<u64>,
    /// What was known before a read failed. It is out of date, so it can
    /// inform a person but decides nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_read: Option<Read>,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub repository: GitHubRepoKey,
    /// One for each number asked about, in that order, repeats left out.
    pub items: Vec<Item>,
    /// `network` when this read asked GitHub, `cache` when it needed nothing.
    pub source: &'static str,
    /// `failed` when any item is unknown.
    pub outcome: &'static str,
    /// Why GitHub was not read for the items this leaves unknown. An item that
    /// failed by itself has only its own error.
    pub error: Option<String>,
    /// When every unknown item may be asked about again.
    pub retry_at: Option<u64>,
}

/// Reads where each of `repository`'s `numbers` stands. An error means nothing
/// could be read or cached at all; a failure of GitHub's is in the report.
/// It waits for GitHub and for other processes' reads: call it from a worker.
pub fn read(
    repository: &GitHubRepoKey,
    numbers: &[u64],
    cancellation: &CancellationToken,
) -> Result<Report, String> {
    let credentials = pr_status::credential_fingerprint()?;
    polling::bind_scope(&repository.authority(), &credentials);
    read_with(
        &pr_status::state_root()?,
        &credentials,
        repository,
        numbers,
        cancellation,
        polling::now,
        |numbers, lease| {
            GitHubService::new("gh", Arc::new(FlightExecutor(lease))).issue_answers(
                repository,
                numbers,
                cancellation,
            )
        },
        || {
            if pr_status::credential_fingerprint()? == credentials {
                Ok(())
            } else {
                Err("The GitHub account changed while reading issues; retry later".into())
            }
        },
    )
}

/// A repository's answers, as its processes share them.
#[derive(Default, Serialize, Deserialize)]
struct Stored {
    version: u32,
    /// When everything here is out of date, for the cache's retention.
    due: u64,
    entries: BTreeMap<u64, Entry>,
    /// A request that failed whole, which would fail for any number.
    failure: Option<Failure>,
}

#[derive(Default, Serialize, Deserialize)]
struct Entry {
    read: Option<Read>,
    /// Why the last answer for this number alone was not whole.
    error: Option<String>,
    next_attempt: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct Failure {
    error: String,
    retry_at: u64,
}

impl Stored {
    fn load(path: &Path) -> Result<Self, String> {
        Ok(pr_status::load::<Self>(path)
            .map_err(|error| error.to_string())?
            .filter(|stored| stored.version == VERSION)
            .unwrap_or_default())
    }

    fn save(&mut self, path: &Path) -> Result<(), String> {
        while self.entries.len() > MAX_ENTRIES {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.next_attempt)
                .map(|(&number, _)| number);
            let Some(oldest) = oldest else { break };
            self.entries.remove(&oldest);
        }
        self.version = VERSION;
        self.due = self
            .entries
            .values()
            .map(|entry| entry.next_attempt)
            .chain(self.failure.as_ref().map(|failure| failure.retry_at))
            .max()
            .unwrap_or_default();
        pr_status::store(path, self).map_err(|error| error.to_string())
    }

    fn is_due(&self, number: u64, at: u64) -> bool {
        self.entries
            .get(&number)
            .is_none_or(|entry| entry.next_attempt <= at)
    }

    fn record(&mut self, number: u64, answer: Result<Answer, String>, at: u64) {
        let entry = self.entries.entry(number).or_default();
        entry.next_attempt = at.saturating_add(pr_status::MAX_AGE);
        match answer {
            Ok(answer) => {
                entry.read = Some(Read {
                    answer,
                    fetched_at: at,
                });
                entry.error = None;
            }
            Err(error) => entry.error = Some(pr_status::reported(&error)),
        }
    }

    /// `failure` is why numbers still due at `started` went unread.
    fn report(
        &self,
        repository: &GitHubRepoKey,
        numbers: &[u64],
        failure: Option<&Failure>,
        started: u64,
        now: u64,
    ) -> Report {
        let mut report = Report {
            repository: repository.clone(),
            items: Vec::with_capacity(numbers.len()),
            source: "cache",
            outcome: "succeeded",
            error: None,
            retry_at: None,
        };
        for &number in numbers {
            let entry = self.entries.get(&number);
            let current = entry.filter(|entry| entry.next_attempt > started);
            let (error, retry_at) = match current {
                Some(Entry {
                    read: Some(read),
                    error: None,
                    ..
                }) => {
                    report.items.push(Item {
                        number,
                        answer: read.answer.clone(),
                        fetched_at: Some(read.fetched_at),
                        age_seconds: Some(now.saturating_sub(read.fetched_at)),
                        last_read: None,
                    });
                    continue;
                }
                Some(Entry {
                    error: Some(error),
                    next_attempt,
                    ..
                }) => (error.clone(), *next_attempt),
                _ => {
                    let failure = failure.cloned().unwrap_or_else(|| Failure {
                        error: "GitHub was not asked about this number".into(),
                        retry_at: started,
                    });
                    report.error = Some(failure.error.clone());
                    (failure.error, failure.retry_at)
                }
            };
            report.outcome = "failed";
            report.retry_at = report.retry_at.max(Some(retry_at));
            report.items.push(Item {
                number,
                answer: Answer::without_subject(Status::Unknown { error }),
                fetched_at: None,
                age_seconds: None,
                last_read: entry.and_then(|entry| entry.read.clone()),
            });
        }
        report.retry_at = report.retry_at.filter(|&due| due > now);
        report
    }
}

/// `numbers` in order without repeats, or why they can't be asked about.
fn distinct(numbers: &[u64]) -> Result<Vec<u64>, String> {
    let mut seen = HashSet::new();
    let mut distinct = Vec::new();
    for &number in numbers {
        if !askable(number) {
            return Err(format!("{number} is not an issue or pull request number"));
        }
        if seen.insert(number) {
            distinct.push(number);
        }
    }
    if distinct.len() > MAX_NUMBERS {
        return Err(format!(
            "Ask about at most {MAX_NUMBERS} issues at a time, not {}",
            distinct.len()
        ));
    }
    Ok(distinct)
}

fn read_with(
    root: &Path,
    credentials: &str,
    repository: &GitHubRepoKey,
    numbers: &[u64],
    cancellation: &CancellationToken,
    clock: impl Fn() -> u64,
    ask: impl Fn(&[u64], Arc<File>) -> Result<Vec<Result<Answer, String>>, GitHubError>,
    same_account: impl Fn() -> Result<(), String>,
) -> Result<Report, String> {
    repository
        .validate_plain()
        .map_err(|error| error.to_string())?;
    let numbers = distinct(numbers)?;
    pr_status::private_directory(root).map_err(|error| error.to_string())?;
    let host = repository.authority();
    let name = pr_status::digest(&[
        "issue-status-v1",
        credentials,
        &host.to_ascii_lowercase(),
        &repository.owner.to_ascii_lowercase(),
        &repository.name.to_ascii_lowercase(),
    ]);
    pr_status::prune_cache(root, &name);
    let flight = pr_status::lock(&root.join(format!("{name}.lock")), cancellation)?;
    // Another account may have signed in while this waited.
    same_account()?;
    let path = root.join(format!("{name}.json"));
    let mut stored = Stored::load(&path)?;
    let started = clock();
    let due = numbers
        .iter()
        .copied()
        .filter(|&number| stored.is_due(number, started))
        .collect::<Vec<_>>();
    let mut failure = stored
        .failure
        .take()
        .filter(|failure| failure.retry_at > started);
    let mut asked = false;
    for batch in due.chunks(BATCH) {
        if failure.is_some() {
            break;
        }
        if cancellation.is_cancelled() {
            return Err(CANCELLED.into());
        }
        if let Some(limit) =
            pr_status::shared_cooldown(root, credentials, &host, "graphql", cancellation)?
        {
            failure = Some(Failure {
                error: limit.to_string(),
                retry_at: limit.retry_at,
            });
            break;
        }
        // gh keeps the lock if this process dies while it runs.
        let lease = flight
            .try_clone()
            .map(Arc::new)
            .map_err(|error| format!("Cannot inherit the GitHub status flight: {error}"))?;
        let (reply, limit) = polling::with_scope(credentials, || {
            let reply = ask(batch, lease);
            let limit = match &reply {
                Ok(_) => None,
                Err(error) => error.rate_limit(),
            };
            (reply, limit.or_else(|| polling::rate_limit(&host)))
        });
        asked = true;
        let completed = clock();
        if let Some(limit) = &limit {
            // Also when cancelled: the limit holds for everyone.
            pr_status::record_cooldown(root, credentials, &host, limit, &CancellationToken::new())?;
        }
        if cancellation.is_cancelled() {
            return Err(CANCELLED.into());
        }
        same_account()?;
        match reply {
            Ok(answers) => {
                for (&number, answer) in batch.iter().zip(answers) {
                    stored.record(number, answer, completed);
                }
            }
            Err(error) => {
                let again = completed.saturating_add(pr_status::MAX_AGE);
                failure = Some(Failure {
                    error: pr_status::reported(&error.reported_detail()),
                    retry_at: limit.map_or(again, |limit| limit.retry_at.max(again)),
                });
            }
        }
        stored.failure.clone_from(&failure);
        stored.save(&path)?;
    }
    let mut report = stored.report(repository, &numbers, failure.as_ref(), started, clock());
    if asked {
        report.source = "network";
    }
    Ok(report)
}

impl<E: ProcessExecutor> GitHubService<E> {
    /// Asks about up to [`BATCH`] `numbers` in one request. Each answers for
    /// itself: one that GitHub couldn't answer whole is an error that leaves
    /// the others standing.
    pub(super) fn issue_answers(
        &self,
        repository: &GitHubRepoKey,
        numbers: &[u64],
        cancellation: &CancellationToken,
    ) -> Result<Vec<Result<Answer, String>>, GitHubError> {
        let names = (0..numbers.len())
            .map(|index| format!("p{index}"))
            .collect::<Vec<_>>();
        let mut variables: Vec<(&str, GraphQlValue)> = vec![
            ("owner", repository.owner.as_str().into()),
            ("name", repository.name.as_str().into()),
        ];
        variables.extend(
            names
                .iter()
                .zip(numbers)
                .map(|(name, &number)| (name.as_str(), number.into())),
        );
        let (data, errors) = self.graphql_with_errors(
            repository,
            &query(numbers.len()),
            variables,
            TIMEOUT,
            cancellation,
        )?;
        let found = &data["repository"];
        // The name GitHub knows it by, which a renamed one's old name finds.
        let Some(identity) = found["nameWithOwner"].as_str() else {
            return Err(GitHubError::Inspection(errors.first().map_or_else(
                || "GitHub returned no repository".into(),
                error_message,
            )));
        };
        // An error that names none of the numbers may be about any of them.
        let unplaced = errors
            .iter()
            .find(|error| !names.iter().any(|name| concerns(error, name)));
        Ok(names
            .iter()
            .zip(numbers)
            .map(|(name, &number)| {
                if let Some(error) = unplaced {
                    return Err(error_message(error));
                }
                let node = &found[name.as_str()];
                let mut errors = errors.iter().filter(|error| {
                    concerns(error, name) && !is_omitted_linked_pull_request(error, node)
                });
                match errors.next() {
                    Some(error)
                        if node.is_null() && is_absence(error) && errors.all(is_absence) =>
                    {
                        Ok(Answer::without_subject(Status::NotFound))
                    }
                    Some(error) => Err(error_message(error)),
                    None => decode(node, identity, number)
                        .ok_or_else(|| "GitHub's answer for this number was incomplete".into()),
                }
            })
            .collect())
    }
}

fn error_message(error: &serde_json::Value) -> String {
    error["message"]
        .as_str()
        .unwrap_or("GitHub could not answer")
        .to_owned()
}

/// Whether `error` is about the number asked as `name`, or a part of it.
fn concerns(error: &serde_json::Value, name: &str) -> bool {
    error["path"][0] == "repository" && error["path"][1] == name
}

/// Whether `error`, about some number, says that nothing has it, rather than
/// that a part of what does is out of sight.
fn is_absence(error: &serde_json::Value) -> bool {
    error["type"] == "NOT_FOUND" && error["path"].as_array().is_some_and(|path| path.len() == 2)
}

/// Whether `error`, about `node`, only reports a linked pull request that
/// GitHub omitted as `null` in `closedByPullRequestsReferences.nodes`.
fn is_omitted_linked_pull_request(error: &serde_json::Value, node: &serde_json::Value) -> bool {
    let Some(path) = error["path"].as_array() else {
        return false;
    };
    let Some(index) = path
        .get(4)
        .and_then(serde_json::Value::as_u64)
        .and_then(|index| usize::try_from(index).ok())
    else {
        return false;
    };
    error["type"] != "UNAUTHORIZED"
        && path[2] == "closedByPullRequestsReferences"
        && path[3] == "nodes"
        && node["__typename"] == "Issue"
        && node["closedByPullRequestsReferences"]["nodes"]
            .as_array()
            .and_then(|nodes| nodes.get(index))
            .is_some_and(serde_json::Value::is_null)
}

/// `node` as the answer for `number` of the repository named `identity`, or
/// None when any part that it needs is missing or not as expected.
fn decode(node: &serde_json::Value, identity: &str, number: u64) -> Option<Answer> {
    if node["number"].as_u64()? != number
        || !node["repository"]["nameWithOwner"]
            .as_str()?
            .eq_ignore_ascii_case(identity)
    {
        return None;
    }
    let mut answer = Answer {
        status: Status::Open,
        kind: None,
        title: Some(node["title"].as_str()?.to_owned()),
        url: Some(node["url"].as_str()?.parse().ok()?),
        open_pull_requests: Vec::new(),
        linked_merged_pull_requests: Vec::new(),
        open_pull_requests_complete: true,
    };
    match node["__typename"].as_str()? {
        "PullRequest" => {
            answer.kind = Some(Kind::PullRequest);
            answer.status = match node["state"].as_str()? {
                "OPEN" => Status::Open,
                "MERGED" => Status::Finished {
                    finished_by: FinishedBy::PullRequest(reference(node)?),
                },
                "CLOSED" => Status::Closed { closed_as: None },
                _ => return None,
            };
        }
        "Issue" => {
            answer.kind = Some(Kind::Issue);
            answer.status = issue_status(node)?;
            let linked = &node["closedByPullRequestsReferences"];
            let mut omitted_linked = false;
            for pull_request in linked["nodes"].as_array()? {
                // GitHub returns null for linked pull requests this account
                // cannot read (such as in an inaccessible repository or
                // deleted); skip them and mark the linked list incomplete.
                if pull_request.is_null() {
                    omitted_linked = true;
                    continue;
                }
                // GitHub lists merged ones too, though asked for no closed ones.
                let list = match pull_request["state"].as_str()? {
                    "OPEN" => &mut answer.open_pull_requests,
                    "MERGED" => &mut answer.linked_merged_pull_requests,
                    _ => continue,
                };
                list.push(reference(pull_request)?);
            }
            let has_next_page = linked["pageInfo"]["hasNextPage"].as_bool()?;
            answer.open_pull_requests_complete = !has_next_page && !omitted_linked;
        }
        _ => return None,
    }
    Some(answer)
}

fn issue_status(node: &serde_json::Value) -> Option<Status> {
    let state = IssueState::of_github(node["state"].as_str()?, node["stateReason"].as_str())?;
    if state == IssueState::Open {
        return Some(Status::Open);
    }
    // A closed issue whose last event is a reopening, or that has none, is
    // one GitHub hasn't caught up on.
    let last = node["timelineItems"]["nodes"].as_array()?.last()?;
    if last["__typename"] != "ClosedEvent" {
        return None;
    }
    let closed = Status::Closed {
        closed_as: Some(state),
    };
    // Someone then said that it isn't done, whatever closed it.
    if state != IssueState::Completed {
        return Some(closed);
    }
    let closer = last.get("closer")?;
    if closer.is_null() {
        return Some(closed);
    }
    let finished_by = match closer["__typename"].as_str()? {
        "PullRequest" => match closer["state"].as_str()? {
            "MERGED" => FinishedBy::PullRequest(reference(closer)?),
            "OPEN" | "CLOSED" => return Some(closed),
            _ => return None,
        },
        "Commit" => FinishedBy::Commit {
            repository: closer["repository"]["nameWithOwner"].as_str()?.to_owned(),
            sha: closer["oid"].as_str()?.to_owned(),
            url: closer["url"].as_str()?.parse().ok()?,
        },
        // A project board's automation, which knows of no change.
        "ProjectV2" => return Some(closed),
        _ => return None,
    };
    Some(Status::Finished { finished_by })
}

fn reference(node: &serde_json::Value) -> Option<PullRequestReference> {
    let base = node["baseRefName"].as_str()?;
    Some(PullRequestReference {
        base: base.to_owned(),
        base_is_default: node["repository"]["defaultBranchRef"]["name"] == base,
        repository: node["repository"]["nameWithOwner"].as_str()?.to_owned(),
        number: node["number"].as_u64()?,
        url: node["url"].as_str()?.parse().ok()?,
    })
}

/// One aliased `issueOrPullRequest` per number, each named by a variable.
fn query(numbers: usize) -> String {
    const LINK: &str =
        "number url state baseRefName repository{nameWithOwner defaultBranchRef{name}}";
    let mut parameters = String::new();
    let mut objects = String::new();
    for index in 0..numbers {
        parameters.push_str(&format!(",$p{index}:Int!"));
        objects.push_str(&format!(
            " p{index}:issueOrPullRequest(number:$p{index}){{__typename ...IssueStanding ...PullRequestStanding}}"
        ));
    }
    format!(
        "query CagentsIssueStatus($owner:String!,$name:String!{parameters}){{repository(owner:$owner,name:$name){{nameWithOwner{objects}}}}} \
         fragment PullRequestStanding on PullRequest{{title {LINK}}} \
         fragment IssueStanding on Issue{{title stateReason number url state repository{{nameWithOwner}} \
         timelineItems(last:1,itemTypes:[CLOSED_EVENT,REOPENED_EVENT]){{nodes{{__typename ...on ClosedEvent{{closer{{__typename ...on PullRequest{{{LINK}}} ...on Commit{{oid url repository{{nameWithOwner}}}}}}}}}}}} \
         closedByPullRequestsReferences(first:{LINKED},includeClosedPrs:false){{nodes{{{LINK}}} pageInfo{{hasNextPage}}}}}}"
    )
}

#[cfg(test)]
mod tests;
